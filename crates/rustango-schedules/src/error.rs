//! What can go wrong, and an `atomic` block that can fail with it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use rustango::jobs::JobError;
use rustango::sql::{atomic, sqlx, ExecError, Pool};

use crate::schedule::ScheduleError;

/// Why a schedule was not read, changed or run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The in-memory job queue.
    #[error("schedules need a job queue in a database")]
    NoDatabase,
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
    /// Not one of [`Schedules::task`](crate::Schedules::task)'s jobs.
    #[error("`{0}` is not a job a schedule may start")]
    UnknownTask(String),
    #[error("the payload does not fit `{task}`: {reason}")]
    Payload { task: String, reason: String },
    /// A key outside `[a-z0-9._-]`, or longer than 100.
    #[error("`{0}` is not a schedule key: use 1 to 100 of a-z, 0-9, `.`, `_` and `-`")]
    Key(String),
    #[error("a schedule with the key `{0}` exists")]
    Taken(String),
    #[error("there is no such schedule")]
    NotFound,
    /// Declared in the code: it can be switched off, not deleted.
    #[error("this schedule is declared in the code: switch it off instead")]
    Seeded,
    /// "Reset to code" on a schedule the code does not declare.
    #[error("the code declares no such schedule")]
    NotSeeded,
    /// Another start came first: a double click, or the clock.
    #[error("this schedule started since you looked")]
    AlreadyStarted,
    #[error("the job queue refused `{task}`: {reason}")]
    Refused { task: String, reason: String },
    /// A mistake in how the [`Schedules`](crate::Schedules) were built.
    #[error("{0}")]
    Setup(String),
    #[error("schedule tables: {0} (run `manage schedules sync`, then migrate)")]
    Store(#[from] ExecError),
}

/// A queue error as the store's, so a block rolls back on it.
pub(crate) fn store(e: JobError) -> ExecError {
    match e {
        JobError::Store(e) => e,
        e => protocol(e.to_string()),
    }
}

fn protocol(why: String) -> ExecError {
    ExecError::Driver(sqlx::Error::Protocol(why))
}

/// Run `body` in one `atomic` block on `pool`; any error rolls it back.
pub(crate) async fn block<T, F, Fut>(pool: &Pool, body: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, Error>> + Send + 'static,
{
    let refused = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&refused);
    let done = atomic(pool, move |_tx| {
        Box::pin(async move {
            body().await.map_err(|e| match e {
                Error::Store(e) => e,
                e => {
                    let why = protocol(e.to_string());
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                    why
                }
            })
        })
    })
    .await;
    done.map_err(|e| {
        let refused = refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        refused.unwrap_or(Error::Store(e))
    })
}
