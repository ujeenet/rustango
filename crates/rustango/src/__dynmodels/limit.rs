//! A time limit the server keeps. A dropped client leaves its statement
//! running there, with the connection and every lock.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use crate::sql::{atomic_with, AtomicOptions, DialectKind, ExecError, Isolation, Pool};

/// What a block [`within`] a limit does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    Reads,
    Writes,
}

/// Why a block [`within`] a limit gave nothing. It is rolled back.
pub enum Stopped<E> {
    TooSlow,
    Failed(E),
}

/// What the client waits longer than the server, which should end it first.
const GRACE: Duration = Duration::from_secs(5);

/// `work` in a transaction of `pool` that the server stops after `limit`:
/// PostgreSQL and SQLite by themselves, MySQL's write by a second connection,
/// as it has a limit only for `SELECT` (see [`Pinned::answer`](super::Pinned)).
///
/// # Errors
/// [`Stopped`]; an open block on the pool refuses it.
pub async fn within<T, E, F, W>(
    pool: &Pool,
    limit: Duration,
    asks: Asks,
    work: F,
) -> Result<T, Stopped<E>>
where
    T: Send + 'static,
    E: From<ExecError> + Send + 'static,
    F: FnOnce() -> W + Send + 'static,
    W: Future<Output = Result<T, E>> + Send + 'static,
{
    let start = Instant::now();
    let opts = AtomicOptions::new();
    let opts = match (pool.dialect().kind(), asks) {
        (DialectKind::Postgres, Asks::Reads) => opts.read_only_within(limit),
        (DialectKind::Postgres, Asks::Writes) => {
            opts.isolation(Isolation::ReadCommitted).each_within(limit)
        }
        (DialectKind::Mysql, _) => opts.isolation(Isolation::ReadCommitted),
        (DialectKind::Sqlite, Asks::Reads) => opts.deferred().interrupt_at(start + limit),
        (DialectKind::Sqlite, Asks::Writes) => opts.interrupt_at(start + limit),
    };
    let run: Pin<Box<dyn Future<Output = Result<T, E>> + Send + '_>> = match pool {
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) if asks == Asks::Writes => {
            Box::pin(stopped_by_another(my.clone(), limit, opts, work))
        }
        _ => Box::pin(atomic_with(pool, opts, move |_tx| Box::pin(work()))),
    };
    match tokio::time::timeout(limit + GRACE, run).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(e)) if start.elapsed() < limit => Err(Stopped::Failed(e)),
        Ok(Err(_)) | Err(_) => Err(Stopped::TooSlow),
    }
}

/// On a task of its own, so it is stopped too when the caller is gone.
#[cfg(feature = "mysql")]
async fn stopped_by_another<T, E, F, W>(
    my: crate::sql::MySqlPool,
    limit: Duration,
    opts: AtomicOptions,
    work: F,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<ExecError> + Send + 'static,
    F: FnOnce() -> W + Send + 'static,
    W: Future<Output = Result<T, E>> + Send + 'static,
{
    use crate::sql::mysql::{connection_id, stop_statement};
    use futures_util::future::{select, Either};
    use tracing::Instrument as _;

    let end = tokio::time::Instant::now() + limit;
    let run = async move {
        let pool = Pool::Mysql(my.clone());
        let (tell, told) = tokio::sync::watch::channel(None);
        let mine = my.clone();
        let block = atomic_with(&pool, opts, move |_tx| {
            Box::pin(async move {
                tell.send_replace(Some(connection_id(&Pool::Mysql(mine)).await?));
                work().await
            })
        });
        let mut block = std::pin::pin!(block);
        let mut next = end;
        loop {
            let alarm = std::pin::pin!(tokio::time::sleep_until(next));
            if let Either::Left((done, _)) = select(&mut block, alarm).await {
                return done;
            }
            // The block is not polled now, so the connection is still its own.
            let id = *told.borrow();
            if let Some(id) = id {
                stop_statement(&my, id).await;
            }
            next = tokio::time::Instant::now() + Duration::from_secs(1);
        }
    };
    match tokio::spawn(run.in_current_span()).await {
        Ok(done) => done,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

/// `e` says that the table or a column of it is not there, or has another type
/// than the statement was made for.
#[must_use]
pub fn is_stale_table(e: &ExecError) -> bool {
    e.is_other_type() || (e.is_stale_schema() && !e.is_row_decode())
}

/// Another transaction has the lock this statement wanted.
#[must_use]
pub fn is_lock_wait(e: &ExecError) -> bool {
    e.is_lock_wait() || e.is_transient()
}
