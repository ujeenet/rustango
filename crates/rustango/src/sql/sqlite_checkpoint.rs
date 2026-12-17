//! The WAL checkpointer of a file-backed SQLite pool.
//!
//! Under steady writes SQLite's own checkpoint never finds a moment with no
//! reader, so it cannot reset the WAL, which then grows without bound. Each
//! tick copies the WAL into the database (`PASSIVE`, which takes no write
//! lock); past [`CheckpointPlan::truncate_above`] it truncates it instead,
//! which holds writers back for at most [`CHECKPOINT_BUSY`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{ConnectOptions as _, Connection as _};
use tokio::sync::Notify;

use super::sqlite::{
    JOURNAL_MODE_SQL, LOCKING_MODE_SQL, WAL_CHECKPOINT_PASSIVE_SQL, WAL_CHECKPOINT_TRUNCATE_SQL,
    WAL_SIZE_LIMIT,
};

/// How long a truncating checkpoint waits on readers and writers before it gives up.
const CHECKPOINT_BUSY: Duration = Duration::from_millis(100);

/// Below this WAL size a tick does nothing: SQLite's own checkpoint copes
/// (its default threshold is 1000 pages of 4 KiB).
const SKIP_BELOW: u64 = 4 << 20;

/// Close the checkpoint connection after this many ticks with nothing to do.
const IDLE_TICKS: u32 = 30;

/// Warn after this many ticks that could not finish or saw the WAL grow.
const WARN_AFTER: u32 = 10;

/// At most one warning per pool this often.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// When and how a pool checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckpointPlan {
    pub(crate) period: Duration,
    pub(crate) skip_below: u64,
    /// The `journal_size_limit` the pool sets, by default.
    pub(crate) truncate_above: u64,
    pub(crate) idle_ticks: u32,
}

impl CheckpointPlan {
    pub(crate) fn every(period: Duration) -> Self {
        Self {
            period,
            skip_below: SKIP_BELOW,
            truncate_above: WAL_SIZE_LIMIT,
            idle_ticks: IDLE_TICKS,
        }
    }
}

/// What the checkpointer did, for its tests.
#[derive(Debug, Default)]
pub(crate) struct CheckpointStats {
    pub(crate) passive: AtomicU32,
    pub(crate) truncate: AtomicU32,
    pub(crate) opened: AtomicU32,
    pub(crate) open: AtomicBool,
    pub(crate) stopped: AtomicBool,
}

/// The pool, as the checkpointer sees it.
pub(crate) trait PoolLife: Send + Sync {
    fn is_closed(&self) -> bool;
    /// The pool's options, `None` for a non-SQLite pool.
    fn sqlite_options(&self) -> Option<SqliteConnectOptions>;
}

/// The pool's options, while it is open and not dropped.
fn live(pool: &Weak<dyn PoolLife>) -> Option<SqliteConnectOptions> {
    let pool = pool.upgrade()?;
    if pool.is_closed() {
        return None;
    }
    pool.sqlite_options()
}

/// Checkpoint every `plan.period` until the pool closes or drops.
pub(crate) async fn run(
    pool: Weak<dyn PoolLife>,
    shutdown: Arc<Notify>,
    plan: CheckpointPlan,
    stats: Arc<CheckpointStats>,
) {
    let mut conn: Option<SqliteConnection> = None;
    let mut checked = false;
    let mut idle = 0u32;
    let mut trouble = Trouble::default();
    loop {
        let closed = shutdown.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        if live(&pool).is_none() {
            break;
        }
        tokio::select! {
            () = tokio::time::sleep(plan.period) => {}
            () = &mut closed => break,
        }
        // Closed or dropped during the sleep: never connect, so a purged file stays gone.
        let Some(options) = live(&pool) else { break };
        let wal = wal_len(&options);
        if checked && wal < plan.skip_below {
            idle += 1;
            if idle >= plan.idle_ticks {
                close(&mut conn, &stats).await;
            }
            continue;
        }
        idle = 0;
        if conn.is_none() {
            match open(&options).await {
                Ok(c) => {
                    stats.opened.fetch_add(1, Ordering::Relaxed);
                    stats.open.store(true, Ordering::Relaxed);
                    conn = Some(c);
                }
                Err(e) if stops(&e) => break,
                Err(error) => {
                    tracing::debug!(target: "rustango::sql::pool", %error, "WAL checkpoint could not connect");
                    continue;
                }
            }
        }
        let Some(c) = conn.as_mut() else { continue };
        if !checked {
            match walled(c).await {
                Ok(true) => checked = true,
                Ok(false) => break,
                Err(error) => {
                    tracing::debug!(target: "rustango::sql::pool", %error, "WAL checkpoint could not read the journal mode");
                    continue;
                }
            }
            if wal < plan.skip_below {
                continue;
            }
        }
        let truncate = wal > plan.truncate_above;
        let (sql, counter) = if truncate {
            (WAL_CHECKPOINT_TRUNCATE_SQL, &stats.truncate)
        } else {
            (WAL_CHECKPOINT_PASSIVE_SQL, &stats.passive)
        };
        counter.fetch_add(1, Ordering::Relaxed);
        match sqlx::query_as::<_, (i64, i64, i64)>(sql)
            .fetch_one(&mut *c)
            .await
        {
            Ok((busy, log, _)) => trouble.note(&options, truncate, busy != 0, log),
            Err(e) if stops(&e) => break,
            Err(error) => {
                tracing::debug!(target: "rustango::sql::pool", %error, "WAL checkpoint skipped");
            }
        }
    }
    close(&mut conn, &stats).await;
    stats.stopped.store(true, Ordering::Relaxed);
}

/// The `-wal` file's size, 0 when there is none.
fn wal_len(options: &SqliteConnectOptions) -> u64 {
    let mut path = PathBuf::from(options.get_filename()).into_os_string();
    path.push("-wal");
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// A connection that gives up quickly and never creates the file.
async fn open(options: &SqliteConnectOptions) -> Result<SqliteConnection, sqlx::Error> {
    options
        .clone()
        .create_if_missing(false)
        .busy_timeout(CHECKPOINT_BUSY)
        .connect()
        .await
}

/// `true` for a WAL database this connection can checkpoint.
async fn walled(c: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
    let journal: String = sqlx::query_scalar(JOURNAL_MODE_SQL)
        .fetch_one(&mut *c)
        .await?;
    let locking: String = sqlx::query_scalar(LOCKING_MODE_SQL)
        .fetch_one(&mut *c)
        .await?;
    let ok = journal.eq_ignore_ascii_case("wal") && !locking.eq_ignore_ascii_case("exclusive");
    if !ok {
        tracing::debug!(target: "rustango::sql::pool", %journal, %locking, "no WAL checkpoint for this database");
    }
    Ok(ok)
}

/// A read-only database never needs (or allows) a checkpoint.
fn stops(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .and_then(|c| c.parse::<i32>().ok())
        .is_some_and(|c| c & 0xff == libsqlite3_sys::SQLITE_READONLY)
}

async fn close(conn: &mut Option<SqliteConnection>, stats: &CheckpointStats) {
    if let Some(c) = conn.take() {
        let _ = tokio::time::timeout(super::db_pool::CLOSE_TIMEOUT, c.close()).await;
        stats.open.store(false, Ordering::Relaxed);
    }
}

/// Truncating ticks that could not finish, or with the WAL still growing.
#[derive(Default)]
struct Trouble {
    busy: u32,
    growing: u32,
    last_log: i64,
    warned: Option<Instant>,
}

impl Trouble {
    /// A passive tick means the WAL is under the limit: nothing to report.
    fn note(&mut self, options: &SqliteConnectOptions, truncate: bool, busy: bool, log: i64) {
        self.busy = if truncate && busy { self.busy + 1 } else { 0 };
        self.growing = if truncate && log > self.last_log {
            self.growing + 1
        } else {
            0
        };
        self.last_log = if truncate { log } else { 0 };
        if self.busy < WARN_AFTER && self.growing < WARN_AFTER {
            return;
        }
        if self.warned.is_some_and(|t| t.elapsed() < WARN_EVERY) {
            return;
        }
        self.warned = Some(Instant::now());
        tracing::warn!(
            target: "rustango::sql::pool",
            database = %options.get_filename().display(),
            busy_ticks = self.busy,
            growing_ticks = self.growing,
            wal_frames = log,
            "the SQLite WAL is not being checkpointed: a long reader or writer holds it"
        );
    }
}
