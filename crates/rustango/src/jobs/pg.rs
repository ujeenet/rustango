//! Database-backed job queue. Runs on PostgreSQL, MySQL 8.0+ or
//! SQLite through [`crate::sql::Pool`]. The type is named
//! `PgJobQueue` for back-compat; it is not PG-only.
//!
//! ## How a job is picked up
//!
//! | Backend | Strategy | Worker concurrency |
//! |---------|---|---|
//! | PostgreSQL | `WITH next AS (… FOR UPDATE SKIP LOCKED) UPDATE … RETURNING` | Many writers, no contention. |
//! | MySQL 8.0+ | The same `FOR UPDATE SKIP LOCKED` shape. | Many writers. |
//! | SQLite | `UPDATE … WHERE id = (SELECT id … LIMIT 1) RETURNING …` in a transaction. SQLite already serializes writers, so pickup is exclusive. | One writer at a time. Best for low or medium load. |
//!
//! Two replicas never grab the same row. A retry stays in the same
//! table with `run_at` pushed into the future by the backoff.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::jobs::{Job, JobQueue, JobRegistry, JobSink};
//! use rustango::jobs::pg::PgJobQueue;
//! use std::sync::Arc;
//!
//! // Once per deploy — creates `rustango_jobs` if it doesn't exist.
//! PgJobQueue::ensure_table(&pool_enum).await?;
//!
//! let queue = Arc::new(
//!     PgJobQueue::with_workers(pool_enum.clone(), 4)
//!         .poll_interval(std::time::Duration::from_secs(1)),
//! );
//! queue.register::<SendWelcomeEmail>().await;
//! queue.start().await;
//!
//! // From a handler:
//! queue.dispatch(&SendWelcomeEmail { user_id: 42 }).await?;
//! ```
//!
//! ## Schema (Postgres types shown; other backends use equivalents)
//!
//! ```sql
//! CREATE TABLE rustango_jobs (
//!     id           BIGSERIAL PRIMARY KEY,
//!     name         TEXT        NOT NULL,
//!     payload      JSONB       NOT NULL,
//!     attempt      INTEGER     NOT NULL DEFAULT 0,
//!     max_attempts INTEGER     NOT NULL,
//!     run_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
//!     locked_at    TIMESTAMPTZ,
//!     locked_by    TEXT,
//!     last_error   TEXT,
//!     created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
//!     context      JSONB, -- the enqueuer's audit source and timezone
//!     queue_name   TEXT,  -- see `PgJobQueue::queue_name`
//!     unique_key   TEXT,  -- see `Dispatch::unique`; UNIQUE with `name`
//!     limit_key    TEXT,  -- see `Dispatch::limit`
//!     limit_max    INTEGER,
//!     budget       INTEGER, -- the runs a retry gives, once `max_attempts` changed
//!     started_at   TIMESTAMPTZ -- set while a run the history records goes on
//! );
//! -- One row, locked while a limited job is claimed:
//! CREATE TABLE rustango_job_gate (id INTEGER PRIMARY KEY);
//! INSERT INTO rustango_job_gate (id) VALUES (1);
//! ```
//!
//! Dead jobs move to `rustango_jobs_failed`, which a queue needs too; see
//! [`PgJobQueue::purge_failed_jobs`]:
//!
//! ```sql
//! CREATE TABLE rustango_jobs_failed (
//!     id         BIGSERIAL   PRIMARY KEY,
//!     job_id     BIGINT      NOT NULL, -- its id in rustango_jobs
//!     name       TEXT        NOT NULL,
//!     payload    JSONB       NOT NULL,
//!     attempts   INTEGER     NOT NULL,
//!     error      TEXT        NOT NULL,
//!     context    JSONB,
//!     queue_name TEXT,
//!     unique_key TEXT,
//!     limit_key  TEXT,    -- kept, so a retried dead job keeps its limit
//!     limit_max  INTEGER,
//!     created_at TIMESTAMPTZ,
//!     failed_at  TIMESTAMPTZ NOT NULL,
//!     max_attempts INTEGER, -- the runs a retry gives again, unless `budget` is set
//!     budget     INTEGER
//! );
//! CREATE INDEX rustango_jobs_failed_at_idx ON rustango_jobs_failed (failed_at);
//! CREATE INDEX rustango_jobs_failed_job_idx ON rustango_jobs_failed (job_id);
//! ```
//!
//! With [`PgJobQueue::run_history`] each ended run leaves a row in
//! `rustango_job_runs`; `migrate` makes that table too.
//!
//! ## Several queues on one table
//!
//! Queues sharing `rustango_jobs` pick each other's jobs unless each has
//! its own [`PgJobQueue::queue_name`]. A named queue runs only its own
//! jobs; an unnamed one only unnamed jobs.
//!
//! `migrate` creates both tables (on each tenant under tenancy). For a
//! pool it does not reach, call [`PgJobQueue::ensure_table`].
//!
//! ## Lock recovery
//!
//! A running queue unlocks its own rows locked longer than five minutes, so jobs
//! from a crashed worker run again; tune it with
//! [`PgJobQueue::reclaim_stuck_after`] or turn it off with
//! [`PgJobQueue::no_reclaim`] and call [`PgJobQueue::reclaim_stuck_jobs`]
//! on a schedule instead. A running job refreshes its lock
//! every [`PgJobQueue::heartbeat_interval`], so keep the threshold well
//! above that. Lock times are the database's clock, not the hosts'.
//! `attempt` counts at pickup: a job that crashes its process still
//! spends an attempt.
//!
//! A reclaimed job that was still alive runs on two workers at once; its
//! first run sees [`JobCtx::stopping`] fire at its next heartbeat. The
//! queue's own writes (heartbeat, finish, retry) match `(id, locked_by)`,
//! so that run writes nothing to the row. The job's own writes are not
//! fenced: a later run has a higher [`JobCtx::attempt`], so key them on
//! `(id, attempt)` if a stale run must not land.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{watch, Mutex, Notify};

use super::run_list::{self, JobRun, RunFilter, RunPage, RunSummary};
use super::runs::{
    clear_start, end_run, runs_here, EndedRun, OpenRun, Retention, RunHistory, RunOutcome, Stamp,
    HISTORY_LIMIT, RUNS,
};
use super::sealed::{Aad, Stored};
use super::tables::{
    self, as_text, carried_columns, exactly, filter, is, is_null, matching, not_null, null_of,
    order, FAILED, GATE, GATE_ROW, JOBS,
};
use super::{
    DeadLetterFn, Dispatch, Enqueued, HandlerRegistry, HistoryMode, Job, JobCtx, JobDeadLetter,
    JobError, JobId, JobQueue, JobRegistry, JobSink, LeaseLoss, NameSet, Next, Origin, Registered,
    Running, StopSignal, UniqueKey, DEFAULT_SHUTDOWN_GRACE,
};
use crate::core::funcs::{coalesce, now};
use crate::core::{
    case, AggregateExpr, AggregateQuery, Assignment, ClaimQuery, CountQuery, DeleteQuery, Expr,
    FieldType, InsertQuery, LockMode, Op, RowChange, SelectQuery, SqlValue, UpdateQuery, WhereExpr,
    F,
};
use crate::sql::{DialectKind, ExecError, Pool, PoolTx, RowRef};

/// Database-backed job queue over [`crate::sql::Pool`] (PostgreSQL,
/// MySQL 8+ or SQLite).
///
/// Share it as `Arc<PgJobQueue>`. Workers start only
/// when you call [`PgJobQueue::start`].
///
/// Rows are not bound to a tenant: for one queue per tenant use
/// `TenantJobs` (`tenancy` feature).
///
/// `start` panics on the prod tier when a sealed job is
/// registered and `RUSTANGO_SECRET_KEY` is missing or short.
pub struct PgJobQueue {
    pool: Pool,
    core: QueueCore,
    run: Mutex<Option<Running>>,
    worker_count: usize,
    dead_letter: Arc<Mutex<Option<DeadLetterFn>>>,
    poll_interval: Duration,
    shutdown_grace: Duration,
    /// Used by `dispatch` to nudge workers out of their poll sleep so
    /// new jobs run with sub-second latency under low load.
    notify: Arc<Notify>,
    worker_id_prefix: String,
    heartbeat_interval: Duration,
    shape: TableShape,
    reclaim_after: Option<Duration>,
    /// The reclaim and the clean-up, stopped with the workers.
    sweepers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    limited: Arc<LimitedPoll>,
    retention: Retention,
}

/// A queue's handlers and the rows it claims, apart from the pool it runs
/// on: a database queue has one pool, the tenant workers one per tenant.
#[derive(Clone)]
pub(crate) struct QueueCore {
    pub(crate) registry: Arc<Mutex<HandlerRegistry>>,
    /// The registry's own set, read at each pickup without its lock.
    pub(crate) unhandled: Arc<NameSet>,
    /// The job types whose claims store no start, read the same way.
    pub(crate) unrecorded: Arc<NameSet>,
    pub(crate) queue_name: Option<Arc<str>>,
    /// [`PgJobQueue::allow_unregistered_dispatch`].
    pub(crate) allow_unregistered: bool,
}

impl Default for QueueCore {
    fn default() -> Self {
        let registry = HandlerRegistry::default();
        Self {
            unhandled: registry.unhandled.clone(),
            unrecorded: registry.unrecorded.clone(),
            registry: Arc::new(Mutex::new(registry)),
            queue_name: None,
            allow_unregistered: false,
        }
    }
}

/// The side of a database queue that takes jobs, shared with its runs.
#[derive(Clone)]
pub(crate) struct DbSink {
    pool: Pool,
    core: QueueCore,
    shape: TableShape,
    notify: Arc<Notify>,
    limited: Arc<LimitedPoll>,
}

/// A database queue's look for limited rows, shared by its workers.
#[derive(Default)]
pub(crate) struct LimitedPoll {
    /// The last free claim saw a due limited row.
    seen: std::sync::atomic::AtomicBool,
    /// When a look last found none claimable: the next waits a poll.
    none_at: std::sync::Mutex<Option<std::time::Instant>>,
}

impl LimitedPoll {
    fn wanted(&self, poll: Duration) -> bool {
        use std::sync::atomic::Ordering;
        self.seen.load(Ordering::Relaxed)
            && self
                .none_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none_or(|at| at.elapsed() >= poll)
    }

    fn found_none(&self) {
        *self
            .none_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
    }
}

/// The timed look for due jobs, shared by a queue's idle workers: one waits
/// for it at a time, the others for a local wake or their turn.
struct Lookout {
    turn: Mutex<()>,
    /// When the next look is due.
    next: watch::Sender<tokio::time::Instant>,
}

impl Lookout {
    fn new() -> Self {
        Self {
            turn: Mutex::default(),
            next: watch::Sender::new(tokio::time::Instant::now()),
        }
    }

    /// The next look is due in `wait`; the waiting worker follows.
    fn look_in(&self, wait: Duration) {
        let now = tokio::time::Instant::now();
        // A poll "never" is far enough at a year.
        let far = Duration::from_secs(365 * 24 * 60 * 60);
        self.next.send_replace(now + wait.min(far));
    }

    /// Wait until the timed look is this worker's to make.
    async fn my_look(&self, poll: Duration) {
        let _turn = self.turn.lock().await;
        let mut next = self.next.subscribe();
        loop {
            let at = *next.borrow_and_update();
            tokio::select! {
                () = tokio::time::sleep_until(at) => break,
                _ = next.changed() => {}
            }
        }
        // Set before the look, so one that stalls holds back no other worker.
        self.look_in(poll);
    }
}

impl DbSink {
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Where a worker claims, and whose jobs.
    fn on(&self) -> (&Pool, &QueueCore) {
        (&self.pool, &self.core)
    }

    /// Insert `payload` and wake a worker, after the commit inside a block.
    pub(crate) async fn enqueue<T: Job>(
        &self,
        payload: &T,
        opts: Dispatch,
    ) -> Result<Enqueued, JobError> {
        let notify = self.notify.clone();
        let queue = self.core.queue_name.as_deref();
        self.core
            .enqueue_on(
                &self.pool,
                &self.shape,
                queue,
                payload,
                opts,
                None,
                move || {
                    notify.notify_one();
                },
            )
            .await
    }
}

/// [`PgJobQueue::reclaim_stuck_after`]'s default.
pub(crate) const DEFAULT_RECLAIM_AFTER: Duration = Duration::from_secs(300);

/// [`PgJobQueue::heartbeat_interval`]'s default.
pub(crate) const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(10);

/// A lease-owner prefix unique to this queue in this process: `q<n>` keeps
/// two queues apart, the nonce two hosts with no `HOSTNAME` and one pid.
pub(crate) fn worker_id_prefix() -> String {
    static QUEUE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static NONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let nonce = NONCE.get_or_init(|| uuid::Uuid::new_v4().simple().to_string());
    let host = hostname().unwrap_or_else(|| "unknown".into());
    format!(
        "host:{}:pid:{}:{nonce}:q{}",
        // Room for the rest inside MySQL's `VARCHAR(255)`.
        crate::migrate::ddl::clip(&host, 128),
        std::process::id(),
        QUEUE_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// The columns an older or hand-written `rustango_jobs` may lack.
#[derive(Clone, Copy)]
pub(crate) struct Columns {
    /// `context`, with the type `ensure_table` gives it.
    context: bool,
    queue_name: bool,
    unique_key: bool,
    /// The optional columns both tables have, which `bury` copies.
    carried: Carried,
    /// `rustango_jobs_failed.max_attempts`, which an older table lacks.
    failed_max_attempts: bool,
    /// `rustango_jobs.budget`.
    budget: bool,
    /// `limit_key` and `limit_max`.
    limits: bool,
    /// `rustango_job_gate` exists.
    gate: bool,
    /// `rustango_jobs.started_at`.
    pub(super) started_at: bool,
    /// `rustango_jobs_failed.queue_name`.
    dead_queue_name: bool,
}

/// Optional columns a dead job keeps and a retry puts back, in both tables.
pub(crate) const CARRIED: [&str; 6] = [
    "context",
    "queue_name",
    "unique_key",
    "limit_key",
    "limit_max",
    "budget",
];

/// Which of [`CARRIED`] a pair of tables both have, one bit each.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Carried(u8);

impl Carried {
    /// The [`CARRIED`] columns in both `from` and `to`.
    pub(crate) fn of(
        from: &std::collections::HashMap<String, String>,
        to: &std::collections::HashMap<String, String>,
    ) -> Self {
        Self(
            CARRIED
                .iter()
                .enumerate()
                .filter(|(_, c)| from.contains_key(**c) && to.contains_key(**c))
                .fold(0, |bits, (i, _)| bits | (1 << i)),
        )
    }

    /// These columns less `name`.
    #[must_use]
    pub(crate) fn without(self, name: &str) -> Self {
        let bit = CARRIED
            .iter()
            .position(|c| *c == name)
            .map_or(0, |i| 1 << i);
        Self(self.0 & !bit)
    }

    /// The shared columns, in [`CARRIED`] order.
    pub(crate) fn names(self) -> impl Iterator<Item = &'static str> {
        CARRIED
            .iter()
            .enumerate()
            .filter(move |(i, _)| self.0 & (1 << i) != 0)
            .map(|(_, c)| *c)
    }
}

impl Columns {
    /// Whether a limited job can be stored and claimed here.
    pub(crate) fn can_limit(self) -> bool {
        self.limits && self.gate
    }

    /// These columns as a [`QueueFilter`] on the dead table reads them.
    pub(super) fn of_dead(self) -> Self {
        Self {
            queue_name: self.dead_queue_name,
            ..self
        }
    }

    fn lease(self) -> LeaseColumns {
        LeaseColumns {
            started_at: self.started_at,
            queue_name: self.queue_name,
            context: self.context,
        }
    }
}

/// The columns of `rustango_jobs` a lost run is read from.
#[derive(Clone, Copy)]
struct LeaseColumns {
    started_at: bool,
    queue_name: bool,
    context: bool,
}

/// The table a limited claim locks one row of.
pub(super) const GATE_TABLE: &str = crate::core::framework_table("rustango_job_gate");

/// The table a limit needs and this database lacks: migrate adds the
/// columns and the gate together.
const NO_LIMIT: JobError = JobError::TableMissing { table: GATE_TABLE };

/// [`Columns`], read once per pool: warmed at `start`, else on first use
/// through the caller's open block, so it never waits on a second connection.
/// The tenant workers keep one per tenant and pool source.
#[derive(Clone, Default)]
pub(crate) struct TableShape(Arc<std::sync::Mutex<Arc<Seen>>>);

/// One read of a database's tables.
#[derive(Default)]
struct Seen {
    columns: tokio::sync::OnceCell<Columns>,
    /// `rustango_job_runs` exists: read only for a queue with a history.
    runs: tokio::sync::OnceCell<bool>,
    /// Told that the history cannot be written here.
    warned: std::sync::atomic::AtomicBool,
    /// Until when no history is written: its table was locked.
    rests: std::sync::Mutex<Option<std::time::Instant>>,
}

impl TableShape {
    fn seen(&self) -> Arc<Seen> {
        Arc::clone(
            &self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// A failed read is an error, not a missing column, and is not cached.
    pub(crate) async fn get(&self, pool: &Pool) -> Result<Columns, JobError> {
        let seen = self.seen();
        let columns = seen.columns.get_or_try_init(|| read_columns(pool)).await;
        columns.copied()
    }

    /// Whether this database can take history rows. A read that fails counts
    /// as no and is not cached: jobs go on.
    pub(super) async fn has_runs(&self, pool: &Pool) -> bool {
        let seen = self.seen();
        let runs = seen.runs.get_or_try_init(|| runs_here(pool));
        runs.await.is_ok_and(|here| *here)
    }

    /// `true` once until the tables are read again: one warning per database.
    pub(super) fn first_history_warning(&self) -> bool {
        !self.seen().warned.swap(true, Ordering::Relaxed)
    }

    /// Whether the history rests now; see [`Self::rest_history`].
    pub(super) fn history_rests(&self) -> bool {
        let seen = self.seen();
        let until = seen.rests.lock();
        let until = *until.unwrap_or_else(std::sync::PoisonError::into_inner);
        until.is_some_and(|until| std::time::Instant::now() < until)
    }

    /// Write no history here for `pause`, so a locked table costs one wait,
    /// not one per job.
    pub(super) fn rest_history(&self, pause: Duration) {
        let seen = self.seen();
        let until = seen.rests.lock();
        *until.unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::time::Instant::now() + pause);
    }

    /// Read the columns again at the next use: a migrate changed them.
    pub(super) fn forget(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::default();
    }
}

/// Where a job stands; see [`PgJobQueue::states`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobState {
    /// Due now or later, after this many runs that failed.
    #[non_exhaustive]
    Waiting {
        attempts: u32,
        last_error: Option<String>,
    },
    /// On a worker.
    Running,
    /// Out of attempts, or failed for good; it does not run again.
    #[non_exhaustive]
    Failed { attempts: u32, error: String },
    /// Gone, and the last run in its history ended well. Said only of a queue
    /// with [`PgJobQueue::run_history`], while the history keeps that run.
    #[non_exhaustive]
    Finished { finished_at: DateTime<Utc> },
}

/// Ids per statement of [`PgJobQueue::states`].
const ID_BATCH: usize = 500;

/// Add the states of `ids` to `found`.
async fn read_states(
    pool: &Pool,
    ids: &[JobId],
    found: &mut std::collections::HashMap<JobId, JobState>,
) -> Result<(), crate::sql::ExecError> {
    use crate::core::SqlValue;
    let keys: Vec<i64> = ids.iter().filter_map(|id| Some(id.row_key()?.0)).collect();
    if keys.is_empty() {
        return Ok(());
    }
    let one_of_them = |id| {
        filter(
            id,
            Op::In,
            SqlValue::List(keys.iter().copied().map(SqlValue::I64).collect()),
        )
    };
    // A recreated table reuses row ids; the time in the id tells them apart.
    let mut add = |row: i64, created: Option<DateTime<Utc>>, state: JobState| {
        let mine = |id: &&JobId| {
            id.row_key()
                .is_some_and(|(key, at)| key == row && (at.is_none() || at == created))
        };
        if let Some(id) = ids.iter().find(mine) {
            found.insert(id.clone(), state);
        }
    };
    let runs = |n: i32| u32::try_from(n).unwrap_or(0);
    // The live table first: a job that dies in between is then in the second.
    type Live = (
        i64,
        Option<DateTime<Utc>>,
        i32,
        Option<String>,
        Option<String>,
    );
    let live = matching(&JOBS, vec![one_of_them("id")]).projection(vec![
        "id",
        "created_at",
        "attempt",
        "locked_by",
        "last_error",
    ]);
    let live: Vec<Live> = crate::sql::select_rows_on(&live, pool).await?;
    for (row, created, attempt, locked_by, last_error) in live {
        let state = if locked_by.is_some() {
            JobState::Running
        } else {
            JobState::Waiting {
                attempts: runs(attempt),
                last_error,
            }
        };
        add(row, created, state);
    }
    let dead = matching(&FAILED, vec![one_of_them("job_id")]).projection(vec![
        "job_id",
        "created_at",
        "attempts",
        "error",
    ]);
    let dead: Vec<(i64, Option<DateTime<Utc>>, i32, String)> =
        crate::sql::select_rows_on(&dead, pool).await?;
    for (row, created, attempts, error) in dead {
        let attempts = runs(attempts);
        add(row, created, JobState::Failed { attempts, error });
    }
    Ok(())
}

/// Both tables must exist: a missing `rustango_jobs_failed` would show only
/// at the first dead job.
async fn read_columns(pool: &Pool) -> Result<Columns, JobError> {
    let cols = own_table(pool, "rustango_jobs").await?;
    let failed = own_table(pool, "rustango_jobs_failed").await?;
    let want = pool.dialect().column_type(FieldType::Json, None);
    let want = want.to_ascii_lowercase();
    let context = match cols.get("context") {
        Some(ty) if *ty == want => true,
        Some(ty) => {
            tracing::warn!(
                target: "rustango::jobs::pg", "rustango_jobs.context is `{ty}`, not `{want}`; jobs run as `system`. \
                 Fix the column type, then restart."
            );
            false
        }
        None => {
            tracing::warn!(
                target: "rustango::jobs::pg", "rustango_jobs has no `context` column; jobs run as `system`. \
                 Run `migrate` (or call PgJobQueue::ensure_table), then restart."
            );
            false
        }
    };
    let gate = !crate::sql::column_types(pool, GATE_TABLE)
        .await
        .map_err(JobError::Store)?
        .is_empty();
    Ok(Columns {
        context,
        queue_name: cols.contains_key("queue_name"),
        unique_key: cols.contains_key("unique_key"),
        // A `context` of another type would not copy.
        carried: if context {
            Carried::of(&cols, &failed)
        } else {
            Carried::of(&cols, &failed).without("context")
        },
        failed_max_attempts: failed.contains_key("max_attempts"),
        budget: cols.contains_key("budget"),
        limits: cols.contains_key("limit_key") && cols.contains_key("limit_max"),
        gate,
        started_at: cols.contains_key("started_at"),
        dead_queue_name: failed.contains_key("queue_name"),
    })
}

/// `table`'s columns, or `TableMissing` when the connection's own schema lacks
/// it: a schema tenant never uses another schema's job tables. An empty read
/// is probed: MySQL hides a table the login has no right on, which is a denial.
pub(crate) async fn own_table(
    pool: &Pool,
    table: &'static str,
) -> Result<std::collections::HashMap<String, String>, JobError> {
    let cols = crate::sql::column_types(pool, table)
        .await
        .map_err(JobError::Store)?;
    if cols.is_empty() {
        crate::sql::check_not_denied(pool, table)
            .await
            .map_err(JobError::Store)?;
        return Err(JobError::TableMissing { table });
    }
    Ok(cols)
}

/// Which rows a queue claims and counts.
#[derive(Clone, Copy)]
pub(crate) enum QueueFilter<'a> {
    /// A table without `queue_name`: every row, as before it existed.
    All,
    /// `queue_name IS NULL`.
    Unnamed,
    /// `queue_name = <name>`.
    Named(&'a str),
}

const NO_UNIQUE_COLUMN: &str = "rustango_jobs has no `unique_key` column, so a unique key \
     cannot be held; run `migrate` (or call PgJobQueue::ensure_table), then restart";

/// `at` cut to whole microseconds, the precision every backend stores.
pub(crate) fn whole_micros(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap_or(at)
}

/// The database's clock, which lease times use.
pub(crate) async fn db_now(pool: &Pool) -> Result<DateTime<Utc>, ExecError> {
    let now: Vec<(DateTime<Utc>,)> =
        crate::sql::select_values_on(&[vec![("now", now())]], pool).await?;
    Ok(now.into_iter().next().ok_or(sqlx::Error::RowNotFound)?.0)
}

/// This process's clock. Lease times (`locked_at`) use the database's
/// instead, so hosts whose clocks disagree still agree on a lease.
pub(crate) fn local_now() -> DateTime<Utc> {
    let now = Utc::now();
    #[cfg(test)]
    let now = now + tests::SKEW.with(std::cell::Cell::get);
    now
}

const NO_QUEUE_COLUMN: &str = "rustango_jobs has no `queue_name` column, so a named queue \
     cannot run; run `migrate` (or call PgJobQueue::ensure_table), then restart";

impl<'a> QueueFilter<'a> {
    pub(crate) fn of(
        name: Option<&'a str>,
        columns: Columns,
    ) -> Result<QueueFilter<'a>, &'static str> {
        match (name, columns.queue_name) {
            (Some(name), true) => Ok(Self::Named(name)),
            (Some(_), false) => Err(NO_QUEUE_COLUMN),
            (None, true) => Ok(Self::Unnamed),
            (None, false) => Ok(Self::All),
        }
    }

    /// The rows it takes; `None` for every row.
    pub(super) fn rows(self) -> Option<WhereExpr> {
        match self {
            Self::All => None,
            Self::Unnamed => Some(is_null("queue_name")),
            Self::Named(name) => Some(exactly("queue_name", name)),
        }
    }

    pub(super) fn name(self) -> Option<&'a str> {
        match self {
            Self::Named(name) => Some(name),
            Self::All | Self::Unnamed => None,
        }
    }
}

impl PgJobQueue {
    /// `((database, queue name), queue)`: the jobs this queue claims, and
    /// this queue across its clones.
    #[cfg(feature = "email")]
    pub(crate) fn identity(&self) -> ((u64, Option<Arc<str>>), usize) {
        (
            (self.pool.scope_key(), self.core.queue_name.clone()),
            Arc::as_ptr(&self.core.registry) as usize,
        )
    }

    /// The database this queue stores its jobs in.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Build a queue from a [`crate::sql::Pool`] with `worker_count`
    /// worker tasks. Call [`Self::start`] to spawn them.
    #[must_use]
    pub fn with_workers(pool: impl Into<Pool>, worker_count: usize) -> Self {
        Self {
            pool: pool.into(),
            core: QueueCore::default(),
            run: Mutex::new(None),
            worker_count,
            dead_letter: Arc::new(Mutex::new(None)),
            poll_interval: Duration::from_secs(1),
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            notify: Arc::new(Notify::new()),
            worker_id_prefix: worker_id_prefix(),
            heartbeat_interval: DEFAULT_HEARTBEAT,
            shape: TableShape::default(),
            reclaim_after: Some(DEFAULT_RECLAIM_AFTER),
            sweepers: Mutex::default(),
            limited: Arc::default(),
            retention: Retention::default(),
        }
    }

    /// Default: 4 workers, 1-second poll interval.
    #[must_use]
    pub fn new(pool: impl Into<Pool>) -> Self {
        Self::with_workers(pool, 4)
    }

    /// Run only jobs dispatched through a queue of this name, so queues
    /// sharing `rustango_jobs` (and their handlers) keep apart. An unnamed
    /// queue then runs only unnamed jobs. Needs the `queue_name` column
    /// [`Self::ensure_table`] adds.
    #[must_use]
    pub fn queue_name(mut self, name: impl Into<String>) -> Self {
        self.core.queue_name = Some(name.into().into());
        self
    }

    /// How long the queue's idle workers, together, wait between checks.
    /// Default: 1 second. A lower value cuts latency but adds idle DB
    /// load. `dispatch` wakes workers directly, so this only matters
    /// when there is no work.
    #[must_use]
    pub fn poll_interval(mut self, d: Duration) -> Self {
        self.poll_interval = d;
        self
    }

    /// How often a running job refreshes its `locked_at`. Default: 10
    /// seconds, at least 1 ms. Reclaim only rows locked well longer than
    /// this, or a long job runs twice.
    #[must_use]
    pub fn heartbeat_interval(mut self, d: Duration) -> Self {
        // `tokio::time::interval` panics on zero.
        self.heartbeat_interval = d.max(Duration::from_millis(1));
        self
    }

    /// While running, unlock this queue's rows (its `queue_name`, or unnamed
    /// rows for an unnamed queue) locked longer than `older_than`: at
    /// `start`, then every `min(older_than, 60s)`. Default: 5 minutes.
    ///
    /// A worker killed mid-job never reaches `shutdown`, so this is what
    /// frees its rows. `older_than` is raised to the pool's acquire timeout
    /// plus three of this queue's heartbeats. The heartbeat runs in its own task, so a handler that
    /// blocks its thread keeps its lease, except on a current-thread runtime.
    ///
    /// A worker also keeps its lease while it writes how a job ended, for 30
    /// minutes at most: a write that hangs longer lets the job run again.
    #[must_use]
    pub fn reclaim_stuck_after(mut self, older_than: Duration) -> Self {
        self.reclaim_after = Some(older_than);
        self
    }

    /// Never unlock stuck rows; run [`Self::reclaim_stuck_jobs`] yourself,
    /// or a killed worker's jobs stay locked.
    #[must_use]
    pub fn no_reclaim(mut self) -> Self {
        self.reclaim_after = None;
        self
    }

    /// Let `dispatch` enqueue a job type this queue has no handler for.
    /// For a producer whose jobs a worker in another process runs; by
    /// default such a dispatch is refused, as nothing here would run it.
    #[must_use]
    pub fn allow_unregistered_dispatch(mut self) -> Self {
        self.core.allow_unregistered = true;
        self
    }

    /// How long `shutdown` waits for running jobs before aborting them
    /// and unlocking their rows. Default: [`DEFAULT_SHUTDOWN_GRACE`].
    #[must_use]
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Keep a row in `rustango_job_runs` for each run that ended: when it
    /// started and finished, how long it took, how it went. Off by default.
    ///
    /// A run never waits for its history or fails because of it: without the
    /// table (`migrate` makes it) jobs run on, with one warning.
    ///
    /// This process also deletes rows of this queue older than `history`
    /// keeps, also with [`Self::no_reclaim`].
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use rustango::jobs::{DatabaseJobQueue, RunHistory};
    ///
    /// # fn demo(pool: rustango::sql::Pool) {
    /// let queue = DatabaseJobQueue::with_workers(pool, 4)
    ///     .run_history(RunHistory::new().keep_ok(Duration::from_secs(86_400)));
    /// # }
    /// ```
    #[must_use]
    pub fn run_history(mut self, history: RunHistory) -> Self {
        self.retention.runs = Some(history);
        self
    }

    /// Delete this queue's dead jobs `age` after they died. Default: never,
    /// as a dead job can still be retried.
    #[must_use]
    pub fn purge_failed_after(mut self, age: Duration) -> Self {
        self.retention.dead = Some(age);
        self
    }

    /// The clean-up's timers (first, every, limit, again), for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn clean_up_pace(mut self, [first, every, limit, again]: [Duration; 4]) -> Self {
        self.retention.pace = super::runs::Pace {
            first,
            every,
            limit,
            again,
        };
        self
    }

    fn sink(&self) -> DbSink {
        DbSink {
            pool: self.pool.clone(),
            core: self.core.clone(),
            shape: self.shape.clone(),
            notify: self.notify.clone(),
            limited: Arc::clone(&self.limited),
        }
    }

    /// Worker `n`, with the `locked_by` it writes.
    fn worker(&self, n: usize) -> Worker {
        Worker {
            id: format!("{}:w{n}", self.worker_id_prefix),
            heartbeat: self.heartbeat_interval,
            shape: self.shape.clone(),
            queue_name: self.core.queue_name.clone(),
            history: self.retention.mode(),
            ending_lease: ENDING_LEASE,
        }
    }

    /// Set a callback invoked for jobs that exhaust retries or return
    /// [`JobError::Fatal`]. The job is already in `rustango_jobs_failed`
    /// when it runs, so a panic here loses nothing.
    pub async fn on_dead_letter<F, Fut>(&self, callback: F)
    where
        F: Fn(JobDeadLetter) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let boxed: DeadLetterFn = Arc::new(move |dl| Box::pin(callback(dl)));
        *self.dead_letter.lock().await = Some(boxed);
    }

    /// Create the `rustango_jobs` table, its pickup index and its
    /// `locked_at` reclaim index if they are missing, and
    /// `rustango_jobs_failed` for dead jobs, `rustango_job_gate` for job
    /// limits and `rustango_job_runs` for the run history. `migrate` runs it,
    /// so a boot after `migrate` needs no call; safe to call every boot
    /// anyway. MySQL gets plain indexes because it
    /// has no partial indexes.
    ///
    /// # Errors
    /// The driver's DDL error.
    pub async fn ensure_table(pool: &Pool) -> Result<(), crate::sql::ExecError> {
        tables::ensure_jobs_table(pool).await?;
        tables::ensure_failed_table(pool).await?;
        tables::ensure_gate_table(pool).await?;
        super::runs::ensure_runs_table(pool).await
    }

    /// Clear `locked_at` on any row locked at least `older_than` ago, by the
    /// database's clock, so jobs left reserved by a crashed worker run
    /// again. Call it on a schedule, for example once a minute. Every
    /// queue's rows: a started queue's own sweep frees only its own.
    ///
    /// Keep `older_than` above three of the workers' heartbeats, or a live
    /// job may run twice. It is not raised here, as this call does not know
    /// the workers' heartbeat, and `Duration::ZERO` frees every lock on purpose.
    ///
    /// Returns the number of rows reclaimed.
    ///
    /// # Errors
    /// [`JobError::TableMissing`] when the connection's own schema has no
    /// `rustango_jobs`; [`JobError::Store`] for the driver error.
    pub async fn reclaim_stuck_jobs(pool: &Pool, older_than: Duration) -> Result<u64, JobError> {
        let cols = own_table(pool, "rustango_jobs").await?;
        let columns = LeaseColumns {
            started_at: cols.contains_key("started_at"),
            queue_name: cols.contains_key("queue_name"),
            context: cols.contains_key("context"),
        };
        let lease = (&TableShape::default(), columns);
        reclaim_in(pool, older_than, QueueFilter::All, false, lease, None)
            .await
            .map_err(JobError::Store)
    }

    /// Where these jobs stand in `pool`'s database. A job that was cancelled
    /// or never was there has no entry: its row is gone. So has a finished
    /// one, unless the run history holds its run: [`JobState::Finished`].
    ///
    /// # Errors
    /// [`JobError::TableMissing`] when the connection's own schema has no job
    /// tables; [`JobError::Store`] when they cannot be read.
    pub async fn states(
        pool: &Pool,
        ids: &[JobId],
    ) -> Result<std::collections::HashMap<JobId, JobState>, JobError> {
        own_table(pool, "rustango_jobs").await?;
        own_table(pool, "rustango_jobs_failed").await?;
        let mut found = std::collections::HashMap::new();
        for batch in ids.chunks(ID_BATCH) {
            read_states(pool, batch, &mut found)
                .await
                .map_err(JobError::Store)?;
        }
        let gone: Vec<&JobId> = ids.iter().filter(|id| !found.contains_key(id)).collect();
        if !gone.is_empty() && runs_here(pool).await.map_err(JobError::Store)? {
            let last = run_list::last_of(pool, &gone).await;
            for (id, run) in last.map_err(JobError::Store)? {
                // Cancelled or deleted after a run that failed is not finished.
                if run.outcome == RunOutcome::Ok {
                    let finished_at = run.finished_at;
                    found.insert(id, JobState::Finished { finished_at });
                }
            }
        }
        Ok(found)
    }

    /// The runs `filter` asks for, newest first, a page at a time.
    ///
    /// ```no_run
    /// use rustango::jobs::{DatabaseJobQueue, JobError, RunFilter, RunOutcome};
    ///
    /// # async fn demo(pool: rustango::sql::Pool) -> Result<(), JobError> {
    /// let failed = RunFilter::new().outcome(RunOutcome::Failed);
    /// let page = DatabaseJobQueue::runs(&pool, &failed).await?;
    /// for run in &page.runs {
    ///     println!("{} took {:?}: {:?}", run.name, run.duration, run.error);
    /// }
    /// if let Some(next) = page.next {
    ///     let older = DatabaseJobQueue::runs(&pool, &failed.before(next)).await?;
    ///     println!("{} more", older.runs.len());
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// [`JobError::TableMissing`] when the connection's own schema has no
    /// `rustango_job_runs`; [`JobError::Store`] for the driver error.
    pub async fn runs(pool: &Pool, filter: &RunFilter) -> Result<RunPage, JobError> {
        own_table(pool, RUNS).await?;
        run_list::page(pool, filter).await.map_err(JobError::Store)
    }

    /// The newest run of each job in `ids`; a job without one is not in the map.
    ///
    /// # Errors
    /// As [`Self::runs`].
    pub async fn last_runs(
        pool: &Pool,
        ids: &[JobId],
    ) -> Result<std::collections::HashMap<JobId, JobRun>, JobError> {
        own_table(pool, RUNS).await?;
        let ids: Vec<&JobId> = ids.iter().collect();
        run_list::last_of(pool, &ids).await.map_err(JobError::Store)
    }

    /// Per job type: how many runs since `since` ended well or not, how long
    /// they took, and the last one. It reads every run of that time, so a
    /// longer period costs more.
    ///
    /// # Errors
    /// As [`Self::runs`].
    pub async fn run_summary(
        pool: &Pool,
        since: DateTime<Utc>,
    ) -> Result<Vec<RunSummary>, JobError> {
        run_list::summary(pool, since).await
    }

    /// Blank the error texts in the history of job `id`, such as when a
    /// person asks you to delete their data. The runs stay, with their times.
    /// Returns the runs changed.
    ///
    /// # Errors
    /// As [`Self::runs`].
    pub async fn forget_runs(pool: &Pool, id: &JobId) -> Result<u64, JobError> {
        own_table(pool, RUNS).await?;
        let Some(key) = id.row_key() else {
            return Ok(0);
        };
        crate::sql::update_pool(&run_list::forget(key), pool)
            .await
            .map_err(JobError::Store)
    }

    /// Delete dead jobs that moved to `rustango_jobs_failed` at least
    /// `older_than` ago, by this host's clock. Returns the rows deleted.
    ///
    /// # Errors
    /// [`JobError::TableMissing`] when the connection's own schema has no
    /// `rustango_jobs_failed`; [`JobError::Store`] for the driver error.
    pub async fn purge_failed_jobs(pool: &Pool, older_than: Duration) -> Result<u64, JobError> {
        own_table(pool, "rustango_jobs_failed").await?;
        super::runs::purge_dead(pool, QueueFilter::All, older_than, None)
            .await
            .map(|swept| swept.deleted)
            .map_err(JobError::Store)
    }

    /// Delete run history older than `history` keeps, of every queue in
    /// `pool`'s database. A running queue does it for its own rows; use this
    /// where no workers run, such as for a suspended tenant. Returns the rows
    /// deleted.
    ///
    /// # Errors
    /// [`JobError::TableMissing`] when the connection's own schema has no
    /// `rustango_job_runs`; [`JobError::Store`] for the driver error.
    pub async fn purge_runs(pool: &Pool, history: &RunHistory) -> Result<u64, JobError> {
        own_table(pool, RUNS).await?;
        super::runs::purge_history(pool, QueueFilter::All, history, None)
            .await
            .map(|swept| swept.deleted)
            .map_err(JobError::Store)
    }
}

impl JobRegistry for PgJobQueue {
    async fn register<T: Job>(&self) {
        self.core.registry.lock().await.register::<T>();
    }

    async fn register_with<T, F, Fut>(&self, run: F)
    where
        T: Job,
        F: Fn(T, JobCtx) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), JobError>> + Send + 'static,
    {
        self.core
            .registry
            .lock()
            .await
            .register_with::<T, F, Fut>(run);
    }
}

impl JobSink for PgJobQueue {
    /// Inside an `atomic` block on this queue's pool, the insert joins that
    /// block; do not hold its `TxGuard` across this call.
    async fn dispatch<T: Job>(&self, payload: &T) -> Result<(), JobError> {
        self.enqueue(payload, Dispatch::now()).await.map(drop)
    }

    /// As [`Self::dispatch`]. A unique key needs the `unique_key` column
    /// [`Self::ensure_table`] adds.
    async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        self.sink().enqueue(payload, opts).await
    }

    /// Only a job no worker holds: queued, or waiting on a retry.
    async fn cancel(&self, id: &JobId) -> Result<bool, JobError> {
        let queue = self.core.queue_name.as_deref();
        self.core
            .cancel_on(&self.pool, &self.shape, queue, id)
            .await
    }
}

impl JobQueue for PgJobQueue {
    async fn start(&self) {
        let mut slot = self.run.lock().await;
        if slot.is_some() {
            return;
        }
        // Before any dispatch inside a block can need it.
        if let Err(e) = self.shape.get(&self.pool).await {
            tracing::error!(target: "rustango::jobs::pg", error = %e, "job queue start");
        }
        if let Some(problem) = super::sealed::key_problem(&*self.core.registry.lock().await) {
            // `start` cannot return an error, so prod stops at boot here.
            assert!(!problem.refuse, "job queue start: {}", problem.message);
            tracing::error!(target: "rustango::jobs::pg", "{}", problem.message);
        }
        crate::observe::announce();
        let (mut run, stop) = Running::new();
        super::local_wake::add_queue(&self.notify);
        let sink = Arc::new(self.sink());
        let lookout = Arc::new(Lookout::new());
        for n in 0..self.worker_count {
            let (sink, lookout) = (sink.clone(), lookout.clone());
            let dead_letter = self.dead_letter.clone();
            let stop = stop.clone();
            let poll = self.poll_interval;
            let worker = self.worker(n);
            run.spawn(n, async move {
                worker_loop((sink, lookout), dead_letter, stop, poll, worker).await;
            });
        }
        if let Some(older_than) = self.reclaim_after {
            let older_than = older_than.max(super::lease_floor(
                self.pool.acquire_timeout(),
                self.heartbeat_interval,
            ));
            let every = older_than.min(Duration::from_secs(60));
            let sweep = sweep_loop(
                self.pool.clone(),
                older_than,
                every,
                stop.clone(),
                self.shape.clone(),
                self.core.queue_name.clone(),
            );
            self.sweepers.lock().await.push(tokio::spawn(sweep));
        }
        if self.retention.cleans() {
            let clean = super::runs::clean_loop(
                self.pool.clone(),
                self.retention,
                self.shape.clone(),
                self.core.queue_name.clone(),
                stop.clone(),
            );
            self.sweepers.lock().await.push(tokio::spawn(clean));
        }
        *slot = Some(run);
    }

    async fn shutdown(&self) {
        let mut slot = self.run.lock().await;
        let Some(run) = slot.take() else { return };
        for sweeper in self.sweepers.lock().await.drain(..) {
            sweeper.abort();
        }
        let aborted = run.stop(self.shutdown_grace).await;
        // Hand the aborted jobs back now rather than at the next reclaim. All
        // at once, so a slow history costs one wait, not one per worker.
        let aborted: Vec<Worker> = aborted.into_iter().map(|n| self.worker(n)).collect();
        let release = aborted
            .iter()
            .map(|worker| release_worker_rows(&self.pool, worker, None));
        let release = futures_util::future::join_all(release);
        if tokio::time::timeout(STEP_TIMEOUT, release).await.is_err() {
            tracing::warn!(target: "rustango::jobs::pg", "handing aborted jobs back timed out; a reclaim frees them");
        }
    }

    async fn pending_count(&self) -> usize {
        self.core.pending_on(&self.pool, &self.shape).await
    }
}

impl QueueCore {
    /// Insert `payload` on `pool` into `queue`; `wake` runs once it is
    /// visible, after the commit inside a block. The stored context names
    /// `pool`'s tenant; a sealed payload is bound to `tenant`, the org id its
    /// workers run as, and to `queue`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn enqueue_on<T: Job>(
        &self,
        pool: &Pool,
        shape: &TableShape,
        queue: Option<&str>,
        payload: &T,
        opts: Dispatch,
        tenant: Option<i64>,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<Enqueued, JobError> {
        use crate::core::SqlValue;
        if !self.allow_unregistered {
            self.registry.lock().await.require(T::NAME).map_err(|_| {
                JobError::Queue(format!(
                    "job `{}` has no handler on this queue; register it here (no `start()` \
                     needed), or build the queue with `.allow_unregistered_dispatch()` when \
                     a worker in another process runs it",
                    T::NAME
                ))
            })?;
        }
        let value = serde_json::to_value(payload).map_err(|e| JobError::Queue(e.to_string()))?;
        // The queue a worker claims it from: `QueueFilter::of` below refuses a mismatch.
        let value = super::sealed::store::<T>(value, || Aad::new(T::NAME, queue, tenant))?;
        let max_attempts = i32::try_from(super::max_attempts(payload)).unwrap_or(i32::MAX);
        // Whole µs, as every backend stores it, so the id returned here is
        // the one the run sees.
        let now = whole_micros(local_now());
        // Bind `run_at` / `created_at` instead of letting the column
        // default fill them. An older table may still default to
        // `CURRENT_TIMESTAMP`, and SQLite cannot ALTER a default. Such
        // a row sorts below every canonical one and would jump the
        // `ORDER BY run_at, id` pickup queue forever.
        // `SqlValue::Json` stores as JSONB on PG, JSON on MySQL and
        // TEXT on SQLite, so one call covers all three backends.
        let mut cols = vec!["name", "payload", "max_attempts", "run_at", "created_at"];
        let mut binds = vec![
            SqlValue::String(T::NAME.to_owned()),
            SqlValue::Json(value),
            SqlValue::I32(max_attempts),
            SqlValue::DateTime(opts.run_at().unwrap_or(now)),
            SqlValue::DateTime(now),
        ];
        let columns = shape.get(pool).await?;
        // The target's alias names, not the caller's: the job runs there.
        let context = crate::core::task_context::TaskContext::capture()
            .on_pool(pool)
            .with_trace(crate::observe::link());
        if let Some(ctx) = context.to_stored() {
            if columns.context {
                cols.push("context");
                binds.push(SqlValue::Json(ctx));
            }
        }
        let queue = QueueFilter::of(queue, columns).map_err(|e| JobError::Queue(e.to_owned()))?;
        if let Some(name) = queue.name() {
            cols.push("queue_name");
            binds.push(SqlValue::String(name.to_owned()));
        }
        if let Some(limit) = opts.job_limit() {
            // Stored where no worker gates it, it would run unlimited.
            if !columns.can_limit() {
                return Err(NO_LIMIT);
            }
            cols.extend(["limit_key", "limit_max"]);
            binds.push(SqlValue::String(limit.key().to_owned()));
            binds.push(SqlValue::I32(
                i32::try_from(limit.max().get()).unwrap_or(i32::MAX),
            ));
        }
        let unique = opts.unique_key();
        if let Some(key) = unique {
            if !columns.unique_key {
                return Err(JobError::Queue(NO_UNIQUE_COLUMN.to_owned()));
            }
            cols.push("unique_key");
            binds.push(SqlValue::String(key.as_str().to_owned()));
        }
        let insert = with_id(InsertQuery::new(&JOBS, cols, binds));
        // A plain insert, not `ON CONFLICT`: SQLite checks a conflict target
        // against a connection's cached schema, which may predate the index.
        // A holder can finish between the refusal and the lookup; then insert again.
        for _ in 0..3 {
            // Inside an `atomic` block on the pool the row joins that
            // transaction, and the worker is woken only once it commits.
            match insert_id(&insert, pool).await {
                Ok(id) => {
                    crate::sql::after_commit_on(pool, wake);
                    return Ok(Enqueued::Queued(JobId::of_row(id, Some(now))));
                }
                Err(e) => match unique {
                    Some(key) if e.is_unique_violation() => {
                        if let Some(holder) = unique_holder(pool, T::NAME, key).await? {
                            return Ok(Enqueued::Duplicate(holder));
                        }
                    }
                    // Typed, so a caller tells a failed write from a refused job.
                    _ => return Err(JobError::Store(e)),
                },
            }
        }
        Err(JobError::Queue(format!(
            "unique key `{}` kept changing hands; try again",
            unique.map_or("", UniqueKey::as_str)
        )))
    }

    /// Drop a queued job on `pool` that no worker holds.
    pub(crate) async fn cancel_on(
        &self,
        pool: &Pool,
        shape: &TableShape,
        queue: Option<&str>,
        id: &JobId,
    ) -> Result<bool, JobError> {
        let Some((row, created_at)) = id.row_key() else {
            return Err(JobError::Queue(format!(
                "`{id}` is not an id this queue gave out"
            )));
        };
        let columns = shape.get(pool).await?;
        let queue = QueueFilter::of(queue, columns).map_err(|e| JobError::Queue(e.to_owned()))?;
        let mut waiting = vec![is("id", row), is_null("locked_at")];
        // A recreated table reuses row ids; its enqueue time tells them apart.
        waiting.extend(created_at.map(|at| is("created_at", at)));
        waiting.extend(queue.rows());
        let delete = DeleteQuery::new(&JOBS, WhereExpr::And(waiting));
        let gone = crate::sql::delete_pool(&delete, pool)
            .await
            .map_err(JobError::Store)?;
        Ok(gone > 0)
    }

    /// Jobs on `pool` waiting for a worker; 0 when the table cannot be read.
    pub(crate) async fn pending_on(&self, pool: &Pool, shape: &TableShape) -> usize {
        let Ok(columns) = shape.get(pool).await else {
            return 0;
        };
        let Ok(queue) = QueueFilter::of(self.queue_name.as_deref(), columns) else {
            return 0;
        };
        let mut waiting = vec![is_null("locked_at")];
        waiting.extend(queue.rows());
        let count = CountQuery::new(&JOBS, WhereExpr::And(waiting));
        crate::sql::count_rows_on(pool, &count)
            .await
            .map_or(0, |n| usize::try_from(n).unwrap_or(0))
    }
}

/// `insert` that gives the new row's id.
fn with_id(mut insert: InsertQuery) -> InsertQuery {
    insert.returning = vec!["id"];
    insert
}

/// Insert a job row; its id, by [`with_id`].
async fn insert_id(insert: &InsertQuery, pool: &Pool) -> Result<i64, ExecError> {
    let row = crate::sql::insert_returning_pool(insert, pool).await?;
    match crate::sql::inserted_pk(insert, &row, &JOBS.fields[0])? {
        SqlValue::I64(id) => Ok(id),
        _ => Err(sqlx::Error::RowNotFound.into()),
    }
}

/// The queued or running job of type `name` on `pool` that holds `key`.
async fn unique_holder(
    pool: &Pool,
    name: &str,
    key: &UniqueKey,
) -> Result<Option<JobId>, JobError> {
    let held = vec![
        is("name", name.to_owned()),
        is("unique_key", key.as_str().to_owned()),
    ];
    let mut holder = matching(&JOBS, held).projection(vec!["id", "created_at"]);
    let found: Result<Vec<(i64, DateTime<Utc>)>, ExecError> = if crate::sql::in_block(pool) {
        // A locking read sees a holder committed after the block's
        // snapshot, which MySQL's plain read would not.
        holder.lock_mode = Some(LockMode {
            share: true,
            silent_on_sqlite: true,
            ..LockMode::default()
        });
        // In a savepoint: a lock wait that times out must not end the block.
        crate::sql::atomic(pool, move |tx| {
            Box::pin(
                async move { crate::sql::select_rows_on(&holder, &mut *tx.lock().await?).await },
            )
        })
        .await
    } else {
        crate::sql::select_rows_on(&holder, pool).await
    };
    Ok(found
        .map_err(JobError::Store)?
        .into_iter()
        .next()
        .map(|(id, at)| JobId::of_row(id, Some(at))))
}

/// The job names this process has no handler for, left out of a read of due
/// rows. With none, the usual case, the query is as if this did not exist.
#[derive(Clone)]
pub(crate) struct Skip(pub(crate) Option<Arc<[String]>>);

impl Skip {
    /// The row's `name` is one of these; `None` without names. Compared
    /// exactly, as handlers are looked up.
    pub(super) fn any_of(&self) -> Option<WhereExpr> {
        let names = self.0.as_deref().filter(|names| !names.is_empty())?;
        let same = names.iter().map(|n| exactly("name", n));
        Some(WhereExpr::Or(same.collect()))
    }

    /// The row's `name` is none of these.
    fn none_of(&self) -> Option<WhereExpr> {
        self.any_of().map(|any| WhereExpr::Not(Box::new(any)))
    }
}

/// When one queue next has work, by [`next_due`].
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct QueueDue {
    /// The earliest `run_at` of an unlocked row without a limit (any row on
    /// a table without the limit columns), on the enqueuer's clock.
    pub(crate) next_free: Option<DateTime<Utc>>,
    /// The earliest `run_at` of an unlocked limited row.
    pub(crate) next_limited: Option<DateTime<Utc>>,
    /// The oldest `locked_at`, on the database's clock.
    pub(crate) oldest_lock: Option<DateTime<Utc>>,
}

/// `at` is due by this host's clock, as `pick_one` reads it.
pub(crate) fn due_now(at: Option<DateTime<Utc>>) -> bool {
    at.is_some_and(|at| at <= local_now())
}

#[cfg(feature = "tenancy")]
impl QueueDue {
    /// An unlimited row is claimable now.
    pub(crate) fn free_due(&self) -> bool {
        due_now(self.next_free)
    }

    /// A limited row is due now; whether its key has room is not known yet.
    pub(crate) fn limited_due(&self) -> bool {
        due_now(self.next_limited)
    }

    /// The earliest unlocked row, limited or not.
    pub(crate) fn next_run(&self) -> Option<DateTime<Utc>> {
        match (self.next_free, self.next_limited) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// When a tenant's queues next have work, by [`next_due`].
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone)]
pub(crate) struct Due {
    /// The database's clock, which lease times use.
    pub(crate) db_now: DateTime<Utc>,
    /// One per queue asked for, in that order; empty for a named queue on
    /// a table without `queue_name`.
    pub(crate) queues: Vec<QueueDue>,
    /// Running rows over the whole table, when asked for.
    pub(crate) running: Option<i64>,
    /// The oldest lock that holds a limit's seat in any queue: of a limited
    /// row, or of any row when running rows are counted.
    pub(crate) oldest_seat: Option<DateTime<Utc>>,
}

#[cfg(feature = "tenancy")]
impl Due {
    /// How long until a queue's next unlocked row is due; `None` with none queued.
    pub(crate) fn wait(&self) -> Option<Duration> {
        let next = self.queues.iter().filter_map(QueueDue::next_run).min()?;
        Some((next - local_now()).to_std().unwrap_or_default())
    }

    /// A lock older than `older_than` by the database's clock, in queue `at`.
    pub(crate) fn stale_lock(&self, at: usize, older_than: Duration) -> bool {
        let Ok(age) = chrono::Duration::from_std(older_than) else {
            return false;
        };
        self.queues
            .get(at)
            .and_then(|q| q.oldest_lock)
            .is_some_and(|at| at + age <= self.db_now)
    }

    /// A seat's lock older than `older_than`, in any queue.
    pub(crate) fn stale_seat(&self, older_than: Duration) -> bool {
        chrono::Duration::from_std(older_than)
            .is_ok_and(|age| self.oldest_seat.is_some_and(|at| at + age <= self.db_now))
    }
}

/// The probe's rows. One queue on a table without limits and no count reads as
/// it always did; otherwise one row per queue, each with its own `MIN` reads,
/// never a `GROUP BY` over the backlog.
#[cfg(feature = "tenancy")]
fn probe_rows(
    queues: &[QueueFilter<'_>],
    skip: &Skip,
    limits: bool,
    count_running: bool,
) -> Vec<Vec<(&'static str, Expr)>> {
    let earliest = |at, state, more: [Option<WhereExpr>; 3]| {
        let all = std::iter::once(state).chain(more.into_iter().flatten());
        one_value(AggregateExpr::Min(at), all.collect())
    };
    let locked = || not_null("locked_at");
    let free = || is_null("locked_at");
    if let ([q], false, false) = (queues, limits, count_running) {
        return vec![vec![
            ("db_now", now()),
            (
                "next_run",
                earliest("run_at", free(), [q.rows(), skip.none_of(), None]),
            ),
            (
                "oldest_lock",
                earliest("locked_at", locked(), [q.rows(), None, None]),
            ),
        ]];
    }
    let row = |(i, q): (usize, &QueueFilter<'_>)| {
        let label = match q.name() {
            Some(name) => Expr::from(name.to_owned()),
            None => null_of(FieldType::String),
        };
        let unlimited = limits.then(|| is_null("limit_key"));
        let limited = if limits {
            let limit = Some(not_null("limit_key"));
            earliest("run_at", free(), [limit, q.rows(), skip.none_of()])
        } else {
            null_of(FieldType::DateTime)
        };
        let running = if count_running && i == 0 {
            one_value(AggregateExpr::Count(None), vec![locked()])
        } else {
            null_of(FieldType::I64)
        };
        // A dead worker's seat in a queue no one here runs is freed too.
        let seat = if i == 0 && (count_running || limits) {
            let limit = (!count_running).then(|| not_null("limit_key"));
            earliest("locked_at", locked(), [limit, None, None])
        } else {
            null_of(FieldType::DateTime)
        };
        vec![
            ("db_now", now()),
            ("queue_name", label),
            (
                "next_run",
                earliest("run_at", free(), [q.rows(), skip.none_of(), unlimited]),
            ),
            ("next_limited", limited),
            (
                "oldest_lock",
                earliest("locked_at", locked(), [q.rows(), None, None]),
            ),
            ("running", running),
            ("oldest_seat", seat),
        ]
    };
    queues.iter().enumerate().map(row).collect()
}

/// `value` of the job rows that meet `filters`, as one value.
#[cfg(feature = "tenancy")]
fn one_value(value: AggregateExpr, filters: Vec<WhereExpr>) -> Expr {
    Expr::Subquery(Box::new(value_of(value, filters)))
}

/// `value` over the job rows that meet `filters`.
fn value_of(value: AggregateExpr, filters: Vec<WhereExpr>) -> SelectQuery {
    matching(&JOBS, filters).computed(vec![Expr::Aggregate(Box::new(value))])
}

/// One autocommit, non-locking statement: when each of `queues` next has
/// work and its oldest lock. Plain reads, so MySQL takes no gap lock that
/// would hold a dispatch insert, as a claim on an empty queue does.
#[cfg(feature = "tenancy")]
pub(crate) async fn next_due(
    pool: &Pool,
    queues: &[QueueFilter<'_>],
    skip: &Skip,
    limits: bool,
    count_running: bool,
) -> Result<Due, JobError> {
    type Branch = (
        DateTime<Utc>,
        Option<String>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<i64>,
        Option<DateTime<Utc>>,
    );
    let probe = probe_rows(queues, skip, limits, count_running);
    let no_row = || JobError::Store(ExecError::Driver(sqlx::Error::RowNotFound));
    if let ([_], false, false) = (queues, limits, count_running) {
        let rows: Vec<(DateTime<Utc>, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> =
            crate::sql::select_values_on(&probe, pool)
                .await
                .map_err(JobError::Store)?;
        let (db_now, next_free, oldest_lock) = rows.into_iter().next().ok_or_else(no_row)?;
        return Ok(Due {
            db_now,
            queues: vec![QueueDue {
                next_free,
                next_limited: None,
                oldest_lock,
            }],
            running: None,
            oldest_seat: None,
        });
    }
    let rows: Vec<Branch> = crate::sql::select_values_on(&probe, pool)
        .await
        .map_err(JobError::Store)?;
    let db_now = rows.first().map(|r| r.0).ok_or_else(no_row)?;
    let mut due = Due {
        db_now,
        queues: vec![QueueDue::default(); queues.len()],
        running: None,
        oldest_seat: None,
    };
    for (_, label, next_free, next_limited, oldest_lock, running, seat) in rows {
        due.running = due.running.or(running);
        due.oldest_seat = due.oldest_seat.or(seat);
        // Labelled by name: a `UNION ALL` keeps no order.
        if let Some(at) = queues.iter().position(|q| q.name() == label.as_deref()) {
            due.queues[at] = QueueDue {
                next_free,
                next_limited,
                oldest_lock,
            };
        }
    }
    Ok(due)
}

/// The next limited row of `queue` whose key has room, and whether a due
/// limited row waits on a full key. Plain reads: counts of running rows
/// only, then one `MIN` that leaves the full keys out.
pub(crate) async fn limited_due(
    pool: &Pool,
    queue: QueueFilter<'_>,
    skip: &Skip,
) -> Result<(Option<DateTime<Utc>>, bool), JobError> {
    let running: KeyCounts = crate::sql::fetch_aggregate_rows_on(&running_keys(), pool)
        .await
        .map_err(JobError::Store)?;
    let mut waiting = vec![is_null("locked_at"), not_null("limit_key")];
    waiting.extend(queue.rows());
    waiting.extend(skip.none_of());
    let with_room = waiting.iter().cloned().chain(has_room(&running)).collect();
    let earliest = |filters| async move {
        let next = value_of(AggregateExpr::Min("run_at"), filters);
        crate::sql::select_rows_on::<(Option<DateTime<Utc>>,)>(&next, pool)
            .await
            .map_err(JobError::Store)
            .map(|rows| rows.into_iter().next().and_then(|(at,)| at))
    };
    let next = earliest(with_room).await?;
    if due_now(next) || running.is_empty() {
        return Ok((next, false));
    }
    // None claimable now: blocked when a due one waits on a full key.
    Ok((next, due_now(earliest(waiting).await?)))
}

// --------------------------------------------------------------------- worker loop

/// One worker's identity: the `locked_by` it writes and checks.
#[derive(Clone)]
pub(crate) struct Worker {
    pub(crate) id: String,
    pub(crate) heartbeat: Duration,
    pub(crate) shape: TableShape,
    pub(crate) queue_name: Option<Arc<str>>,
    /// Which runs its queue records.
    pub(crate) history: HistoryMode,
    /// [`ENDING_LEASE`]; shorter in tests.
    pub(crate) ending_lease: Duration,
}

impl Worker {
    /// What this worker's claims write as the start, with one warning per
    /// database that cannot keep the history asked for.
    async fn stamp(&self, pool: &Pool, columns: Columns, core: &QueueCore) -> Stamp {
        let wanted = self.history != HistoryMode::Never;
        if wanted && columns.started_at && self.shape.has_runs(pool).await {
            return Stamp::Now {
                except: Skip(core.unrecorded.skip()),
            };
        }
        if wanted && self.shape.first_history_warning() {
            tracing::warn!(
                target: "rustango::jobs::pg", worker = %self.id,
                "this database lacks `rustango_job_runs` or `rustango_jobs.started_at`, so its \
                 runs are not recorded; run `migrate` (or call PgJobQueue::ensure_table)"
            );
        }
        Stamp::of_off(columns.started_at)
    }

    /// Clears the start of a row this worker unlocks.
    async fn clear_start(&self, pool: &Pool) -> Option<Assignment> {
        // Warm since the claim.
        clear_start(self.shape.get(pool).await.is_ok_and(|c| c.started_at))
    }

    /// [`end_run`] under this worker's lease.
    async fn end(
        &self,
        pool: &Pool,
        change: &[RowChange],
        row: Option<&EndedRun>,
    ) -> Result<bool, JobError> {
        end_run(pool, &self.shape, change, row)
            .await
            .map_err(JobError::Store)
    }
}

/// One pickup of a database queue's worker. A due limited row goes first
/// while one is claimable, so a steady free backlog never starves it; a
/// look that finds none claimable waits a poll for the whole queue.
async fn pick_next(sink: &DbSink, worker: &Worker, poll: Duration) -> Result<Pick, JobError> {
    let DbSink {
        pool,
        core,
        limited,
        ..
    } = sink;
    let columns = worker.shape.get(pool).await?;
    let queue = QueueFilter::of(worker.queue_name.as_deref(), columns)
        .map_err(|e| JobError::Queue(e.to_owned()))?;
    let skip = Skip(core.unhandled.skip());
    if columns.can_limit() && limited.wanted(poll) {
        if let Some(job) = pick_limited(sink, worker, columns, queue, &skip).await? {
            return Ok(job);
        }
    }
    let plain = Claim::plain(columns);
    let (picked, limited_due) = claim_next(sink.on(), worker, columns, queue, &skip, plain).await?;
    limited
        .seen
        .store(limited_due, std::sync::atomic::Ordering::Relaxed);
    if limited_due && !columns.can_limit() {
        // Limited rows and no gate in the shape: it is older than a migrate.
        worker.shape.forget();
    }
    if !matches!(picked, Pick::Empty) || !columns.can_limit() || !limited.wanted(poll) {
        return Ok(picked);
    }
    Ok(pick_limited(sink, worker, columns, queue, &skip)
        .await?
        .unwrap_or(Pick::Empty))
}

/// A row through the gate when a limited one has room; `None` when the gate
/// is busy (the free claim runs) or none is claimable (the queue waits).
async fn pick_limited(
    sink: &DbSink,
    worker: &Worker,
    columns: Columns,
    queue: QueueFilter<'_>,
    skip: &Skip,
) -> Result<Option<Pick>, JobError> {
    let DbSink { pool, limited, .. } = sink;
    if !due_now(limited_due(pool, queue, skip).await?.0) {
        limited.found_none();
        return Ok(None);
    }
    let gated = Claim::Gated { cluster: None };
    match claim_next(sink.on(), worker, columns, queue, skip, gated)
        .await?
        .0
    {
        job @ Pick::Job(_) => Ok(Some(job)),
        Pick::Busy => Ok(None),
        Pick::Empty | Pick::Full | Pick::NoGate => {
            limited.found_none();
            Ok(None)
        }
    }
}

/// [`pick_one`] for `worker`. A lost gate is `TableMissing`; a limited row
/// claimed through a shape read before its columns existed goes back unrun.
async fn claim_next(
    (pool, core): (&Pool, &QueueCore),
    worker: &Worker,
    columns: Columns,
    queue: QueueFilter<'_>,
    skip: &Skip,
    claim: Claim,
) -> Result<(Pick, bool), JobError> {
    let take = Take {
        context: columns.context,
        stamp: worker.stamp(pool, columns, core).await,
    };
    let (pick, limited_due) = pick_one(pool, &worker.id, &take, queue, skip, claim)
        .await
        .map_err(JobError::Store)?;
    match pick {
        Pick::NoGate => Err(NO_LIMIT),
        Pick::Job(row) if row.limited && claim == Claim::Any => {
            tracing::warn!(
                target: "rustango::jobs::pg", id = row.id, worker = %worker.id,
                "a limited job met a table shape read before migrate; reading it again"
            );
            unpick(pool, worker, row.id).await;
            worker.shape.forget();
            Ok((Pick::Empty, false))
        }
        pick => Ok((pick, limited_due)),
    }
}

use crate::sql::within;
pub(super) use crate::sql::STEP_TIMEOUT;

/// Whether a claim that failed with `e` may still have taken a job: the
/// connection went quiet or broke before the server's answer.
fn unanswered(e: &JobError) -> bool {
    matches!(e, JobError::Store(ExecError::Driver(sqlx::Error::Io(_))))
}

/// Give back, unrun, what a claim that began at `began` took without this
/// worker hearing of it. Only while `worker` runs nothing.
async fn recover_claim(
    pool: &Pool,
    worker: &Worker,
    began: std::time::Instant,
) -> Result<(), ExecError> {
    if within(pool, give_back(pool, worker, began)).await?? == 0 {
        // A server that just came back may still be running the claim.
        tokio::time::sleep(LANDING).await;
        within(pool, give_back(pool, worker, began)).await??;
    }
    Ok(())
}

/// Between the two looks of [`recover_claim`].
const LANDING: Duration = Duration::from_secs(1);

/// Unlock the rows `worker` locked since `began`, refunding the attempt.
async fn give_back(
    pool: &Pool,
    worker: &Worker,
    began: std::time::Instant,
) -> Result<usize, ExecError> {
    let now = db_now(pool).await?;
    // Not an older row, whose ending could not be written: that job ran.
    let since = chrono::Duration::from_std(began.elapsed())
        .ok()
        .and_then(|age| now.checked_sub_signed(age))
        .unwrap_or(now);
    let mine = vec![
        is("locked_by", worker.id.clone()),
        filter("locked_at", Op::Gte, since),
        filter("locked_at", Op::Lte, now),
    ];
    let rows = matching(&JOBS, mine).projection(vec!["id"]);
    let rows: Vec<(i64,)> = crate::sql::select_rows_on(&rows, pool).await?;
    for (id,) in &rows {
        // Up to `now`: an update that lands late never frees a later claim.
        let until = filter("locked_at", Op::Lte, now);
        let back = unrun(worker.clear_start(pool).await, worker, *id).only(until);
        crate::sql::change_on(&back, pool).await?;
        tracing::warn!(
            target: "rustango::jobs::pg", id, worker = %worker.id,
            "gave back a job whose claim got no answer"
        );
    }
    Ok(rows.len())
}

async fn worker_loop(
    (sink, lookout): (Arc<DbSink>, Arc<Lookout>),
    dead_letter: Arc<Mutex<Option<DeadLetterFn>>>,
    mut stop: StopSignal,
    poll_interval: Duration,
    worker: Worker,
) {
    let DbSink {
        pool, core, notify, ..
    } = &*sink;
    let origin = Origin::Database(sink.clone());
    // When a claim began whose end is not known.
    let mut unsure = None;
    // This look is the queue's timed one.
    let mut timed = false;
    while !stop.is_set() {
        if let Some(began) = unsure {
            if let Err(e) = recover_claim(pool, &worker, began).await {
                tracing::error!(target: "rustango::jobs::pg", worker = %worker.id, error = %e, "looking for an unanswered claim's job failed");
                tokio::select! {
                    () = tokio::time::sleep(poll_interval) => {}
                    () = stop.wait() => {}
                }
                continue;
            }
            unsure = None;
        }
        let began = std::time::Instant::now();
        let picked = within(pool, pick_next(&sink, &worker, poll_interval)).await;
        match picked.map_err(JobError::Store).and_then(|picked| picked) {
            // Stop fired during the pick: hand the row back unrun.
            Ok(Pick::Job(row)) if stop.is_set() => unpick(pool, &worker, row.id).await,
            Ok(Pick::Job(row)) => {
                // More may be due: the next idle worker looks at once.
                if std::mem::take(&mut timed) {
                    lookout.look_in(Duration::ZERO);
                }
                run_one(pool, core, &dead_letter, &worker, row, &stop, &origin).await;
                // Loop again immediately — there might be more.
            }
            Ok(Pick::Empty | Pick::Busy | Pick::Full | Pick::NoGate) => {
                // No work: the queue looks again in a poll, or on a notify.
                lookout.look_in(poll_interval);
                timed = tokio::select! {
                    () = lookout.my_look(poll_interval) => true,
                    () = notify.notified() => false,
                    () = stop.wait() => false,
                };
            }
            Err(e) => {
                unsure = unanswered(&e).then_some(began);
                tracing::error!(target: "rustango::jobs::pg", error = %e, "job queue pickup failed");
                tokio::select! {
                    () = tokio::time::sleep(poll_interval) => {}
                    () = stop.wait() => {}
                }
            }
        }
    }
}

/// `queues` on `pool` by [`next_due`], with the table's shape. A named
/// queue on a table without `queue_name` is left empty.
#[cfg(feature = "tenancy")]
pub(crate) async fn probe(
    pool: &Pool,
    shape: &TableShape,
    queues: &[Option<&str>],
    unhandled: &NameSet,
    count_running: bool,
) -> Result<(Columns, Due), JobError> {
    let columns = shape.get(pool).await?;
    let asked: Vec<QueueFilter<'_>> = queues
        .iter()
        .filter_map(|q| QueueFilter::of(*q, columns).ok())
        .collect();
    let skip = Skip(unhandled.skip());
    let mut due = next_due(pool, &asked, &skip, columns.limits, count_running).await?;
    // Back in the order asked, a missing queue empty.
    let mut found = std::mem::take(&mut due.queues).into_iter();
    due.queues = queues
        .iter()
        .map(|q| match QueueFilter::of(*q, columns) {
            Ok(_) => found.next().unwrap_or_default(),
            Err(_) => QueueDue::default(),
        })
        .collect();
    Ok((columns, due))
}

/// Whether `rustango_jobs` has the start by now, whatever the shape says.
pub(super) async fn has_start(pool: &Pool) -> Result<bool, JobError> {
    Ok(own_table(pool, "rustango_jobs")
        .await?
        .contains_key("started_at"))
}

/// Unlock `worker`'s rows on `pool` locked longer than `older_than`.
#[cfg(feature = "tenancy")]
pub(crate) async fn reclaim_for(
    pool: &Pool,
    worker: &Worker,
    older_than: Duration,
    tenant: &str,
) -> Result<u64, JobError> {
    let columns = worker.shape.get(pool).await?;
    let queue = QueueFilter::of(worker.queue_name.as_deref(), columns)
        .map_err(|e| JobError::Queue(e.to_owned()))?;
    reclaim_in(
        pool,
        older_than,
        queue,
        false,
        (&worker.shape, columns.lease()),
        Some(tenant),
    )
    .await
    .map_err(JobError::Store)
}

/// How old a lock must be to free its seat in a queue no one here runs: that
/// queue's workers may beat slower, so never below the default age.
pub(crate) fn seat_age(older_than: Duration) -> Duration {
    older_than.max(DEFAULT_RECLAIM_AFTER)
}

/// Free the stale seats in every queue: limited rows, or every row when
/// `every_row` (a cluster limit counts them all).
pub(crate) async fn reclaim_seats(
    pool: &Pool,
    older_than: Duration,
    every_row: bool,
    (shape, columns): (&TableShape, Columns),
    tenant: Option<&str>,
) -> Result<u64, JobError> {
    let (all, lease) = (QueueFilter::All, (shape, columns.lease()));
    reclaim_in(pool, older_than, all, !every_row, lease, tenant)
        .await
        .map_err(JobError::Store)
}

/// How a slice of tenant jobs ended.
#[cfg(feature = "tenancy")]
pub(crate) struct Slice {
    pub(crate) ran: usize,
    /// It stopped at a full limit.
    pub(crate) blocked: bool,
    /// It stopped at a gate another claim held.
    pub(crate) busy: bool,
}

/// Claim and run jobs on `pool` one after another, up to `max_jobs` or
/// `budget`, as one tenant worker's turn. The jobs run.
#[cfg(feature = "tenancy")]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_slice(
    pool: &Pool,
    core: &QueueCore,
    dead_letter: &Arc<Mutex<Option<DeadLetterFn>>>,
    worker: &Worker,
    claim: Claim,
    stop: &StopSignal,
    origin: &Origin,
    (max_jobs, budget): (usize, Duration),
) -> Result<Slice, JobError> {
    let started = tokio::time::Instant::now();
    let columns = within(pool, worker.shape.get(pool))
        .await
        .map_err(JobError::Store)??;
    let queue = QueueFilter::of(worker.queue_name.as_deref(), columns)
        .map_err(|e| JobError::Queue(e.to_owned()))?;
    let mut slice = Slice {
        ran: 0,
        blocked: false,
        busy: false,
    };
    while slice.ran < max_jobs && started.elapsed() < budget && !stop.is_set() {
        let skip = Skip(core.unhandled.skip());
        let began = std::time::Instant::now();
        let picked = claim_next((pool, core), worker, columns, queue, &skip, claim);
        let picked = within(pool, picked).await.map_err(JobError::Store);
        let (picked, _) = match picked.and_then(|picked| picked) {
            Err(e) if unanswered(&e) => {
                // One look: the turn ends, and a reclaim frees what it missed.
                let look = tokio::time::timeout(STEP_TIMEOUT, recover_claim(pool, worker, began));
                let _ = look.await;
                return Err(e);
            }
            picked => picked?,
        };
        match picked {
            // Stop fired during the pick: hand the row back unrun.
            Pick::Job(row) if stop.is_set() => {
                unpick(pool, worker, row.id).await;
                break;
            }
            Pick::Job(row) => {
                run_one(pool, core, dead_letter, worker, row, stop, origin).await;
                slice.ran += 1;
            }
            Pick::Busy => {
                slice.busy = true;
                break;
            }
            Pick::Full => {
                slice.blocked = true;
                break;
            }
            Pick::Empty | Pick::NoGate => break,
        }
    }
    Ok(slice)
}

/// [`PgJobQueue::reclaim_stuck_jobs`] over the rows `queue` claims. A row's
/// `queue_name` never changes, so the per-row update needs no filter.
async fn reclaim_in(
    pool: &Pool,
    older_than: Duration,
    queue: QueueFilter<'_>,
    limited_only: bool,
    (shape, columns): (&TableShape, LeaseColumns),
    tenant: Option<&str>,
) -> Result<u64, crate::sql::ExecError> {
    // Workers stamp `locked_at` with the database's clock, so the
    // cutoff is taken from it too, then bound: no backend needs its
    // own `NOW() - INTERVAL` SQL.
    let now = db_now(pool).await?;
    // Older than any time stored: nothing to reclaim.
    let Some(cutoff) = chrono::Duration::from_std(older_than)
        .ok()
        .and_then(|age| now.checked_sub_signed(age))
    else {
        return Ok(0);
    };
    // `<=`: SQLite's clock has whole ms, so ZERO still frees a lock
    // taken in this tick.
    let stale = || [not_null("locked_at"), filter("locked_at", Op::Lte, cutoff)];
    let mut lost: Vec<WhereExpr> = stale().into_iter().chain(queue.rows()).collect();
    if limited_only {
        lost.push(not_null("limit_key"));
    }
    let held = read_held(pool, lost, columns, tenant).await?;
    let mut records = None;
    let mut reclaimed = 0;
    let mut failed = None;
    // One row at a time by key: a range UPDATE locks the `locked_at`
    // index before the row, the heartbeat the row first, and MySQL
    // deadlocks the two (1213). The cutoff is checked again per row.
    for row in held {
        // The attempt too: a row claimed anew meanwhile is another run.
        let mut same = vec![is("id", row.id)];
        same.extend(stale());
        same.push(is("attempt", row.attempt));
        let free = change(unlock(clear_start(columns.started_at)), same);
        let lost = match row.lost("the worker stopped without finishing this run") {
            // Read once, and only after a recorded run was lost.
            Some(lost) => {
                let here = match records {
                    Some(here) => here,
                    None => runs_here(pool).await.unwrap_or(false),
                };
                records = Some(here);
                here.then_some(lost)
            }
            None => None,
        };
        // One row that fails never stops the sweep.
        match end_run(pool, shape, &[free], lost.as_ref()).await {
            Ok(freed) => reclaimed += u64::from(freed),
            Err(e) => {
                tracing::warn!(target: "rustango::jobs::pg", id = row.id, error = %e, "unlocking a stuck job failed");
                failed = Some(e);
            }
        }
    }
    match failed {
        Some(e) if reclaimed == 0 => Err(e),
        _ => Ok(reclaimed),
    }
}

/// A locked row a dead or stopped worker leaves.
struct Held {
    id: i64,
    attempt: i32,
    /// The run it was in the middle of, with its last heartbeat.
    run: Option<(OpenRun, DateTime<Utc>)>,
}

impl Held {
    /// The history row of the run that ended here; `None` when it is not recorded.
    fn lost(&self, why: &str) -> Option<EndedRun> {
        let (run, last_beat) = self.run.clone()?;
        Some(run.lost(last_beat, why))
    }
}

/// The locked rows `filters` take: one statement, and one more when a run
/// among them is recorded. Only the first must succeed.
async fn read_held(
    pool: &Pool,
    filters: Vec<WhereExpr>,
    columns: LeaseColumns,
    tenant: Option<&str>,
) -> Result<Vec<Held>, ExecError> {
    let recorded = if columns.started_at {
        case()
            .when(is_null("started_at"), 0_i64)
            .default(1_i64)
            .build()
    } else {
        Expr::from(0_i64)
    };
    let recorded = Expr::Cast {
        expr: Box::new(recorded),
        ty: FieldType::I64,
    };
    let held = matching(&JOBS, filters.clone()).computed(vec![
        F("id").into(),
        F("attempt").into(),
        recorded,
    ]);
    let rows: Vec<(i64, i32, i64)> = crate::sql::select_rows_on(&held, pool).await?;
    let mut runs = std::collections::HashMap::new();
    if rows.iter().any(|r| r.2 != 0) {
        match read_recorded(pool, filters, columns, tenant).await {
            Ok(read) => runs = read,
            Err(e) => tracing::warn!(
                target: "rustango::jobs::runs", error = %e,
                "reading lost runs failed; their jobs go on without a history row"
            ),
        }
    }
    let held = |(id, attempt, _)| Held {
        id,
        attempt,
        run: runs.remove(&(id, attempt)),
    };
    Ok(rows.into_iter().map(held).collect())
}

/// The recorded runs among those rows, with their last heartbeats, by job
/// row and attempt.
async fn read_recorded(
    pool: &Pool,
    mut filters: Vec<WhereExpr>,
    columns: LeaseColumns,
    tenant: Option<&str>,
) -> Result<std::collections::HashMap<(i64, i32), (OpenRun, DateTime<Utc>)>, crate::sql::ExecError>
{
    let or_null = |has: bool, column| {
        if has {
            as_text(F(column).into())
        } else {
            null_of(FieldType::String)
        }
    };
    type Row = (
        i64,
        i32,
        String,
        Option<String>,
        Option<String>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
        DateTime<Utc>,
        Option<String>,
    );
    filters.push(not_null("started_at"));
    let recorded = matching(&JOBS, filters).computed(vec![
        F("id").into(),
        F("attempt").into(),
        F("name").into(),
        or_null(columns.queue_name, "queue_name"),
        or_null(columns.context, "context"),
        F("run_at").into(),
        F("created_at").into(),
        F("started_at").into(),
        F("locked_at").into(),
        F("locked_by").into(),
    ]);
    let rows: Vec<Row> = crate::sql::select_rows_on(&recorded, pool).await?;
    let run = |(id, attempt, name, queue, context, due, created, started_at, beat, by): Row| {
        let run = OpenRun {
            job_id: id,
            job_created_at: created,
            attempt,
            name,
            queue,
            source: source_of(context.as_deref(), tenant),
            due_at: Some(due),
            started_at,
            worker: by.unwrap_or_default(),
        };
        ((id, attempt), (run, beat))
    };
    Ok(rows.into_iter().map(run).collect())
}

/// Who queued a job, from its stored context, for a page or a record of
/// `tenant`; never the rest of the context.
pub(crate) fn source_of(context: Option<&str>, tenant: Option<&str>) -> Option<String> {
    let value = serde_json::from_str(context?).ok()?;
    crate::core::task_context::TaskContext::from_stored(Some(value)).source_token(tenant)
}

/// One sweep of this queue's own rows, so it never frees a live job of a
/// queue with a longer heartbeat; then of the stale limit seats of every
/// queue, as a key counts over all of them.
async fn sweep(
    pool: &Pool,
    older_than: Duration,
    shape: &TableShape,
    queue_name: Option<&str>,
) -> Result<u64, JobError> {
    let columns = shape.get(pool).await?;
    let queue = QueueFilter::of(queue_name, columns).map_err(|e| JobError::Queue(e.to_owned()))?;
    let own = reclaim_in(
        pool,
        older_than,
        queue,
        false,
        (shape, columns.lease()),
        None,
    )
    .await
    .map_err(JobError::Store)?;
    if !columns.can_limit() {
        return Ok(own);
    }
    let seats = reclaim_seats(pool, seat_age(older_than), false, (shape, columns), None);
    Ok(own + seats.await?)
}

/// [`PgJobQueue::reclaim_stuck_after`]'s sweeps, one every `every`.
async fn sweep_loop(
    pool: Pool,
    older_than: Duration,
    every: Duration,
    mut stop: StopSignal,
    shape: TableShape,
    queue_name: Option<Arc<str>>,
) {
    // Cut off, it goes on at the next sweep: each row is freed on its own.
    let limit = every.max(pool.acquire_timeout().saturating_add(STEP_TIMEOUT));
    while !stop.is_set() {
        let sweep = sweep(&pool, older_than, &shape, queue_name.as_deref());
        match tokio::time::timeout(limit, sweep).await {
            Err(_) => {
                tracing::error!(target: "rustango::jobs::pg", "stuck-job sweep took over {limit:?}")
            }
            Ok(Ok(0)) => {}
            Ok(Ok(n)) => {
                tracing::warn!(target: "rustango::jobs::pg", reclaimed = n, "unlocked jobs a dead worker left locked")
            }
            Ok(Err(e)) => {
                tracing::error!(target: "rustango::jobs::pg", error = %e, "stuck-job sweep failed")
            }
        }
        tokio::select! {
            () = tokio::time::sleep(every) => {}
            () = stop.wait() => {}
        }
    }
}

#[derive(Debug)]
pub(crate) struct PickedJob {
    id: i64,
    name: String,
    payload: Value,
    attempt: i32,
    max_attempts: i32,
    /// Set at dispatch; with `id` it names the job even across a recreated table.
    created_at: Option<DateTime<Utc>>,
    /// The enqueuer's context, empty on a table without the column.
    context: crate::core::task_context::TaskContext,
    /// It has a `limit_key`.
    limited: bool,
    /// When it was due and started; `None` for a run that is not recorded.
    recorded: Option<(Option<DateTime<Utc>>, DateTime<Utc>)>,
    /// When this process had it.
    claimed: std::time::Instant,
}

/// What a claim reads and writes beyond the row itself.
struct Take {
    /// The `context` column is there.
    context: bool,
    stamp: Stamp,
}

/// How a pickup treats job limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    /// A table without the limit columns: every row, as before they existed.
    Any,
    /// Rows without a limit, with no lock: the usual claim.
    Free,
    /// Under the gate: rows without a limit and limited rows whose key has
    /// room, none while the table runs `cluster` jobs or more.
    Gated { cluster: Option<u32> },
}

impl Claim {
    /// The plain claim `columns` allows.
    pub(crate) fn plain(columns: Columns) -> Self {
        if columns.limits {
            Self::Free
        } else {
            Self::Any
        }
    }
}

/// What one pickup found.
pub(crate) enum Pick {
    Job(PickedJob),
    /// Nothing claimable now.
    Empty,
    /// Another worker holds the gate: give the worker slot back.
    Busy,
    /// The `cluster` limit is reached.
    Full,
    /// The gate's row is gone: a limited claim never runs without it.
    NoGate,
}

/// Running jobs by limit key.
type KeyCounts = Vec<(String, i64)>;

/// A gate's verdict before the pick.
enum GateRead {
    Open(KeyCounts),
    Shut(Pick),
}

/// Read the gate in a claim's transaction: lock its row (none on SQLite,
/// whose write transaction is already exclusive), then count. Fresh
/// statements, so the counts see every claim committed before the lock.
async fn read_gate(tx: &mut PoolTx<'_>, cluster: Option<u32>) -> Result<GateRead, ExecError> {
    if tx.dialect().kind() != DialectKind::Sqlite {
        let mut gate = matching(&GATE, vec![is("id", GATE_ROW)]).projection(vec!["id"]);
        // `NOWAIT`: a busy gate frees the worker at once.
        gate.lock_mode = Some(LockMode {
            nowait: true,
            ..LockMode::default()
        });
        match crate::sql::select_rows_on::<(i32,)>(&gate, &mut *tx).await {
            Ok(row) if row.is_empty() => return Ok(GateRead::Shut(Pick::NoGate)),
            Ok(_) => {}
            Err(e) if lock_busy(&e) => return Ok(GateRead::Shut(Pick::Busy)),
            Err(e) => return Err(e),
        }
    }
    if let Some(max) = cluster {
        let running = CountQuery::new(&JOBS, not_null("locked_at"));
        if crate::sql::count_rows_on(&mut *tx, &running).await? >= i64::from(max) {
            return Ok(GateRead::Shut(Pick::Full));
        }
    }
    let keys = crate::sql::fetch_aggregate_rows_on(&running_keys(), tx).await?;
    Ok(GateRead::Open(keys))
}

/// Running rows by limit key: only locked rows, never the backlog.
fn running_keys() -> AggregateQuery {
    let count = vec![("running".into(), AggregateExpr::Count(None))];
    let mut keys = AggregateQuery::new(&JOBS, count);
    keys.where_clause = WhereExpr::And(vec![not_null("locked_at"), not_null("limit_key")]);
    keys.group_by = vec!["limit_key"];
    keys
}

/// The gate is held by another claim: PG 55P03, MySQL 3572 (MariaDB
/// 1205), SQLite busy with any extended code.
fn lock_busy(e: &ExecError) -> bool {
    let ExecError::Driver(sqlx::Error::Database(db)) = e else {
        return false;
    };
    #[cfg(feature = "mysql")]
    if let Some(m) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return matches!(m.number(), 3572 | 1205);
    }
    let code = db.code();
    let code = code.as_deref();
    #[cfg(feature = "sqlite")]
    if db.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
        return code
            .and_then(|c| c.parse::<i32>().ok())
            .is_some_and(|c| c & 0xff == 5);
    }
    code == Some("55P03")
}

/// The rows a gated claim may take while `running` hold seats: not a limited
/// row whose own maximum its key's count has reached.
fn has_room(running: &KeyCounts) -> Option<WhereExpr> {
    if running.is_empty() {
        return None;
    }
    let full = running
        .iter()
        .map(|(key, n)| {
            WhereExpr::And(vec![
                exactly("limit_key", key),
                filter("limit_max", Op::Lte, *n),
            ])
        })
        .collect();
    Some(WhereExpr::Or(vec![
        is_null("limit_key"),
        WhereExpr::Not(Box::new(WhereExpr::Or(full))),
    ]))
}

/// A row without a limit, or one whose key has a free seat, counted by the
/// claim itself: SQLite's one writer needs no gate for that. Each limited row
/// it looks at costs one count of that key's running rows.
fn has_seat() -> WhereExpr {
    let taken = value_of(
        AggregateExpr::Count(None),
        vec![
            not_null("locked_at"),
            WhereExpr::ExprCompare {
                lhs: F("limit_key").into(),
                op: Op::Eq,
                rhs: Expr::OuterRef("limit_key"),
            },
        ],
    );
    WhereExpr::Or(vec![
        is_null("limit_key"),
        WhereExpr::ExprCompare {
            lhs: F("limit_max").into(),
            op: Op::Gt,
            rhs: Expr::Subquery(Box::new(taken)),
        },
    ])
}

/// The claim [`pick_one`] sends, past a gate that counted `running`.
fn claim_query(
    kind: DialectKind,
    worker_id: &str,
    take: &Take,
    queue: QueueFilter<'_>,
    skip: &Skip,
    claim: Claim,
    running: &KeyCounts,
) -> ClaimQuery {
    let mut due = vec![is_null("locked_at"), filter("run_at", Op::Lte, local_now())];
    due.extend(queue.rows());
    due.extend(skip.none_of());
    let limited = || {
        let limit = std::iter::once(not_null("limit_key"));
        let mut limited = matching(&JOBS, due.iter().cloned().chain(limit).collect());
        // On a big backlog MySQL reads every unlocked row through
        // `locked_idx` (200 ms at 300k), not the limited ones.
        limited.index_hint = Some(tables::LIMIT_INDEX);
        limited
    };
    let also = (claim == Claim::Free).then(limited);
    due.extend(match claim {
        Claim::Any => None,
        Claim::Free if kind == DialectKind::Sqlite => Some(has_seat()),
        Claim::Free => Some(is_null("limit_key")),
        Claim::Gated { .. } => has_room(running),
    });
    let mut pick = matching(&JOBS, due);
    pick.order_by = order([("run_at", false), ("id", false)]);
    // The database's clock: the lease starts there, as the heartbeat and the
    // reclaim read it.
    let mut set = vec![
        Assignment::new("locked_at", now()),
        Assignment::new("locked_by", worker_id.to_owned()),
        Assignment::new("attempt", F("attempt") + 1),
    ];
    set.extend(take.stamp.set());
    let mut query = ClaimQuery::new(pick, set);
    query.also = also;
    // A table read without the limit columns takes every column, so a
    // limited row claimed through a stale shape is seen and handed back.
    if claim != Claim::Any {
        let mut columns = vec![
            "id",
            "name",
            "payload",
            "attempt",
            "max_attempts",
            "created_at",
        ];
        if take.context {
            columns.push("context");
        }
        if take.stamp.records() {
            columns.extend(["run_at", "started_at"]);
        }
        query.returning = Some(columns);
    }
    query
}

/// One pickup by `claim`, and whether a limited row of the queue is due:
/// a [`Claim::Free`] claim reads that in the same statement, so a table
/// that holds no limited row pays no extra round trip.
///
/// The claim is the worker's own: it never joins a caller's block.
async fn pick_one(
    pool: &Pool,
    worker_id: &str,
    take: &Take,
    queue: QueueFilter<'_>,
    skip: &Skip,
    claim: Claim,
) -> Result<(Pick, bool), ExecError> {
    let kind = pool.dialect().kind();
    let query =
        |running: &KeyCounts| claim_query(kind, worker_id, take, queue, skip, claim, running);
    let read = |row: RowRef<'_>| read_job(row, take);
    let cluster = match claim {
        Claim::Gated { cluster } => Some(cluster),
        Claim::Any | Claim::Free => None,
    };
    let (job, limited_due) = if cluster.is_none() && crate::sql::claims_alone(pool) {
        let mut conn = pool.acquire().await?;
        crate::sql::claim_on(&mut conn, &query(&Vec::new()), read).await?
    } else {
        // A gated claim counts first and one of every column reads the catalog
        // first, so SQLite takes the write lock at the start.
        let reads_first = cluster.is_some() || claim == Claim::Any;
        let mut tx = match crate::sql::begin_claim(pool, reads_first).await {
            Err(e) if lock_busy(&e) => return Ok((Pick::Busy, false)),
            tx => tx?,
        };
        let running = match cluster {
            Some(cluster) => match read_gate(&mut tx, cluster).await? {
                GateRead::Open(running) => running,
                GateRead::Shut(why) => return Ok((why, false)),
            },
            None => Vec::new(),
        };
        let claimed = crate::sql::claim_on(&mut tx, &query(&running), read).await?;
        tx.commit().await?;
        claimed
    };
    let job = job.transpose()?;
    Ok((job.map_or(Pick::Empty, Pick::Job), limited_due))
}

macro_rules! read_job {
    ($row:expr, $take:expr, $payload:expr, $context:expr) => {
        PickedJob {
            id: $row.try_get("id")?,
            name: $row.try_get("name")?,
            payload: $payload,
            attempt: $row.try_get("attempt")?,
            max_attempts: $row.try_get("max_attempts")?,
            created_at: decode_created_at($row.try_get("created_at")),
            context: crate::core::task_context::TaskContext::from_stored(if $take.context {
                $context
            } else {
                None
            }),
            limited: has_limit($row.try_get("limit_key")),
            recorded: $take
                .stamp
                .records()
                .then(|| decode_start($row.try_get("run_at"), $row.try_get("started_at")))
                .flatten(),
            claimed: std::time::Instant::now(),
        }
    };
}

/// A claimed row by its column names.
fn read_job(row: RowRef<'_>, take: &Take) -> Result<PickedJob, sqlx::Error> {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    use sqlx::types::Json;
    use sqlx::Row as _;
    Ok(match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(r) => read_job!(
            r,
            take,
            r.try_get::<Json<Value>, _>("payload")?.0,
            decode_context(r.try_get("context")).map(|c: Json<Value>| c.0)
        ),
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => read_job!(
            r,
            take,
            r.try_get::<Json<Value>, _>("payload")?.0,
            decode_context(r.try_get("context")).map(|c: Json<Value>| c.0)
        ),
        // Text there: one that is not JSON fails in its handler.
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(r) => read_job!(
            r,
            take,
            serde_json::from_str(r.try_get("payload")?).unwrap_or(Value::Null),
            decode_context(r.try_get("context"))
                .and_then(|c: String| serde_json::from_str(&c).ok())
        ),
    })
}

/// A claimed row's `limit_key` is set; a table without the column has none.
fn has_limit(got: Result<Option<String>, sqlx::Error>) -> bool {
    matches!(got, Ok(Some(_)))
}

/// When a recorded run was due and started; the start is NULL for a type
/// the history leaves out.
fn decode_start(
    due: Result<DateTime<Utc>, sqlx::Error>,
    started: Result<Option<DateTime<Utc>>, sqlx::Error>,
) -> Option<(Option<DateTime<Utc>>, DateTime<Utc>)> {
    Some((due.ok(), started.ok().flatten()?))
}

/// The row is already locked here: an unreadable `created_at` only narrows
/// the job id to the row id.
fn decode_created_at(got: Result<DateTime<Utc>, sqlx::Error>) -> Option<DateTime<Utc>> {
    got.map_err(
        |e| tracing::warn!(target: "rustango::jobs::pg", error = %e, "unreadable job created_at"),
    )
    .ok()
}

/// The row is already locked here: a bad `context` value must not stop
/// the job, so it runs with no context instead.
fn decode_context<T>(got: Result<Option<T>, sqlx::Error>) -> Option<T> {
    got.unwrap_or_else(|e| {
        tracing::warn!(target: "rustango::jobs::pg", error = %e, "unreadable job context; running as system");
        None
    })
}

/// Run one claimed row of `origin`'s queue; on a tenant worker `pool` is
/// that tenant's.
async fn run_one(
    pool: &Pool,
    core: &QueueCore,
    dead_letter: &Arc<Mutex<Option<DeadLetterFn>>>,
    worker: &Worker,
    mut job: PickedJob,
    stop: &StopSignal,
    origin: &Origin,
) {
    let entry = core.registry.lock().await.lookup_or_skip(&job.name);
    let Some(entry) = entry else {
        // Another process may have the handler; the pickup spends no attempt.
        unpick(pool, worker, job.id).await;
        return;
    };
    let tenant = run_tenant(origin);
    // `attempt` already counts this run. Past the cap means earlier runs
    // died with their worker; running it again could crash the next one.
    // Rows queued by an older release may still hold 0.
    let runs = u32::try_from(job.attempt).unwrap_or(0);
    let max_attempts = u32::try_from(job.max_attempts).unwrap_or(0);
    if super::attempts_spent(runs.saturating_sub(1), max_attempts) {
        // A pickup past the cap runs nothing, so it is no attempt. The row
        // may count several: one cut short here leaves its count behind.
        job.attempt = (job.attempt - 1).min(job.max_attempts.max(1));
        let msg = NO_ATTEMPTS_LEFT;
        // No row: the run that stopped is in the history as lost.
        let end = DeadEnd {
            error: msg,
            row: None,
        };
        handle_dead_letter(pool, dead_letter, worker, &job, &entry, end, tenant).await;
        return;
    }

    // The enqueuer's context, as `InMemoryJobQueue` does.
    // `attempt` already counts this run; the row outlives its retries.
    let (loss, lease) = LeaseLoss::new();
    let id = JobId::of_row(job.id, job.created_at);
    let ctx = JobCtx::new(id, runs, stop.clone(), origin.clone())
        .with_lease(lease)
        .with_sender(job.context.trace());
    // The stored context outside, the running pool's scope inside: stored
    // alias names never override the tenant the job runs on.
    let stored = Stored::Row {
        value: job.payload.clone(),
        aad: Aad::new(&job.name, worker.queue_name.as_deref(), org_id(tenant)),
    };
    let handler = run_scope(pool, tenant, (entry.handler)(stored, ctx));
    let handler = job.context.clone().install(handler);
    // Its own clock around the handler, so a database's or host's never counts.
    let run = async {
        let began = std::time::Instant::now();
        (handler.await, began.elapsed())
    };
    let ((outcome, took), held) = run_with_heartbeat(pool, worker, job.id, loss, run).await;
    if !held {
        // Another worker may own the row now; its outcome is not ours to write.
        tracing::warn!(target: "rustango::jobs::pg", id = job.id, worker = %worker.id, "job lease lost; result dropped");
        return;
    }

    let since_claim = job.claimed.elapsed();
    let row = |outcome: RunOutcome, error: Option<&str>| {
        let (due_at, started_at) = job.recorded?;
        if !super::runs::records(worker.history, entry.history, outcome) {
            return None;
        }
        let run = OpenRun {
            job_id: job.id,
            job_created_at: job.created_at,
            attempt: job.attempt,
            name: job.name.clone(),
            queue: worker.queue_name.as_deref().map(str::to_owned),
            source: job.context.source_token(slug_of(tenant)),
            due_at,
            started_at,
            worker: worker.id.clone(),
        };
        let finished_at = started_at
            .checked_add_signed(chrono::Duration::from_std(since_claim).unwrap_or_default())
            .map_or(started_at, whole_micros);
        let error = error.map(|e| entry.kept_error(e));
        Some(run.ended(outcome, finished_at, took, error.as_deref()))
    };
    match outcome.next(runs, max_attempts) {
        Next::Done => finish_job(pool, worker, job.id, row(RunOutcome::Ok, None)).await,
        Next::Retry { wait, error } => {
            let backoff = chrono::Duration::from_std(wait).unwrap_or_default();
            let next_run: DateTime<Utc> = local_now() + backoff;
            let row = row(RunOutcome::Retry, Some(&error));
            schedule_retry(
                pool,
                worker,
                job.id,
                next_run,
                &entry.kept_error(&error),
                row,
            )
            .await;
        }
        Next::DeadLetter(msg) => {
            let end = DeadEnd {
                error: &msg,
                row: row(RunOutcome::Failed, Some(&msg)),
            };
            handle_dead_letter(pool, dead_letter, worker, &job, &entry, end, tenant).await;
        }
    }
}

/// The tenant a run belongs to; none without tenancy.
#[cfg(feature = "tenancy")]
type RunTenant = crate::core::tenant::TenantSlug;
#[cfg(not(feature = "tenancy"))]
type RunTenant = std::convert::Infallible;

/// The tenant `origin`'s workers run for.
fn run_tenant(origin: &Origin) -> Option<&RunTenant> {
    match origin {
        #[cfg(feature = "tenancy")]
        Origin::Tenant(run) => Some(run.tenant().slug()),
        Origin::Memory(_) | Origin::Database(_) => None,
    }
}

/// The slug the stored contexts name that tenant by.
fn slug_of(tenant: Option<&RunTenant>) -> Option<&str> {
    #[cfg(feature = "tenancy")]
    return tenant.map(|t| t.slug.as_str());
    #[cfg(not(feature = "tenancy"))]
    tenant.map(|t| match *t {})
}

/// The org id a sealed payload of this run is bound to.
fn org_id(tenant: Option<&RunTenant>) -> Option<i64> {
    #[cfg(feature = "tenancy")]
    return tenant.map(|t| t.org_id);
    #[cfg(not(feature = "tenancy"))]
    tenant.map(|t| match *t {})
}

/// The innermost scope of a run on `pool`: its tenant's (audit and alias
/// names), else a tagged pool's alias names, else none.
pub(crate) async fn run_scope<F: std::future::Future>(
    pool: &Pool,
    tenant: Option<&RunTenant>,
    fut: F,
) -> F::Output {
    #[cfg(feature = "tenancy")]
    if let Some(t) = tenant {
        return crate::tenancy::sweep::tenant_scope(t.slug.clone(), pool, fut).await;
    }
    let _ = tenant;
    match crate::sql::schema_alias::tagged_names(pool) {
        Some(names) => crate::sql::schema_alias::with_schema_names(names, fut).await,
        None => fut.await,
    }
}

/// Drive `run`, refreshing the row's `locked_at` every heartbeat so a
/// reclaim sweep does not hand a live job to a second worker. Once a
/// heartbeat finds the lease gone it fires `loss`, and the flag is `false`.
async fn run_with_heartbeat<F>(
    pool: &Pool,
    worker: &Worker,
    id: i64,
    loss: LeaseLoss,
    run: F,
) -> (F::Output, bool)
where
    F: std::future::Future,
{
    let worker_id = worker.id.clone();
    let lease = keep_lease(pool, worker, id, move || {
        warn_lost(&worker_id, id);
        // Tell the job, which may stop early (`JobCtx::stopping`).
        loss.fire();
    })
    .await;
    let out = run.await;
    // The beat only ends by finding the lease gone.
    (out, !lease.0.is_finished())
}

/// The longest one ending write keeps its job leased. A write whose
/// connection died without a word never returns: after this the lease runs
/// out, and a reclaim runs the job again unless the write did land. Far above
/// the reclaim age (5 min), so a merely slow write is safe.
pub(super) const ENDING_LEASE: Duration = Duration::from_secs(30 * 60);

/// `write` under the lease, for [`Worker::ending_lease`] at most: `None` once
/// that is over, so a write that hangs holds neither the job, its seat nor
/// the worker for good.
async fn end_leased<T>(
    pool: &Pool,
    worker: &Worker,
    id: i64,
    write: impl std::future::Future<Output = T>,
) -> Option<T> {
    let _lease = keep_lease(pool, worker, id, || {}).await;
    let ended = tokio::time::timeout(worker.ending_lease, write).await;
    if ended.is_err() {
        tracing::error!(
            target: "rustango::jobs::pg", id, worker = %worker.id,
            "writing how a job ended hangs; its lease runs out now, and a reclaim runs the job again"
        );
    }
    ended.ok()
}

/// Refresh the lease of row `id` every heartbeat until the guard is dropped;
/// `gone` is called once a beat finds it lost.
async fn keep_lease(
    pool: &Pool,
    worker: &Worker,
    id: i64,
    gone: impl FnOnce() + Send + 'static,
) -> AbortOnDrop {
    // Its own task: a handler that blocks its thread cannot starve the
    // lease, and a heartbeat waiting on a connection never stops the caller.
    let (pool, worker_id, every) = (pool.clone(), worker.id.clone(), worker.heartbeat);
    let (started, ready) = tokio::sync::oneshot::channel();
    let lease = AbortOnDrop(tokio::spawn(async move {
        let mut beat = tokio::time::interval(every);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        beat.tick().await; // the first tick is immediate
        let _ = started.send(());
        loop {
            beat.tick().await;
            if !refresh(&pool, &worker_id, id).await {
                return gone();
            }
        }
    }));
    // Until it has run once the task sits in this thread's LIFO slot, which
    // no other worker steals; a blocking caller would then starve it.
    let _ = ready.await;
    lease
}

/// Aborts the task when dropped, so an aborted worker stops its heartbeat.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// [`refresh`] with a warning when the lease is lost.
async fn heartbeat(pool: &Pool, worker_id: &str, id: i64) -> bool {
    let held = refresh(pool, worker_id, id).await;
    if !held {
        warn_lost(worker_id, id);
    }
    held
}

fn warn_lost(worker_id: &str, id: i64) {
    tracing::warn!(target: "rustango::jobs::pg", id, worker = worker_id, "job lease lost while running");
}

/// Refresh the lease. `false` only when the row is no longer this
/// worker's; a failed write is logged and treated as still held.
async fn refresh(pool: &Pool, worker_id: &str, id: i64) -> bool {
    // The database's clock: a reclaim on another host compares against it.
    let beat = vec![Assignment::new("locked_at", now())];
    let beat = change(beat, held_by(worker_id, id));
    match within(pool, crate::sql::change_on(&beat, pool))
        .await
        .and_then(|changed| changed)
    {
        Ok(changed) => changed > 0,
        Err(e) => {
            tracing::error!(target: "rustango::jobs::pg", id, error = %e, "job heartbeat failed");
            true
        }
    }
}

/// Row `id` while `worker_id` holds it.
fn held_by(worker_id: &str, id: i64) -> Vec<WhereExpr> {
    vec![is("id", id), is("locked_by", worker_id.to_owned())]
}

/// `set` on the job rows that meet `filters`.
fn change(set: Vec<Assignment>, filters: Vec<WhereExpr>) -> RowChange {
    RowChange::Update(UpdateQuery::new(&JOBS, set, WhereExpr::And(filters)))
}

/// Give a row back, with `start` from [`clear_start`].
fn unlock(start: Option<Assignment>) -> Vec<Assignment> {
    let free = ["locked_at", "locked_by"].map(|column| Assignment::new(column, SqlValue::Null));
    free.into_iter().chain(start).collect()
}

/// Most time the history may take of a stop: past it the rows go back alone.
/// More than a locked history gets, so the server ends that wait and keeps no
/// lock on the job's row.
pub(super) const RELEASE_HISTORY: Duration =
    HISTORY_LIMIT.saturating_add(Duration::from_millis(500));

/// Unlock every row `worker` still holds; a run the history records ends as lost.
pub(crate) async fn release_worker_rows(pool: &Pool, worker: &Worker, tenant: Option<&str>) {
    let columns = worker.shape.get(pool).await.ok();
    let recorded = worker.history != HistoryMode::Never && worker.shape.has_runs(pool).await;
    if let Some(columns) = columns.filter(|_| recorded) {
        let release = release_lost(pool, worker, columns.lease(), tenant);
        match tokio::time::timeout(RELEASE_HISTORY, release).await {
            Ok(Ok(())) => return,
            Ok(Err(e)) => {
                tracing::warn!(target: "rustango::jobs::pg", worker = %worker.id, error = %e, "recording a stopped run failed");
            }
            Err(_) => {
                tracing::warn!(target: "rustango::jobs::pg", worker = %worker.id, "recording a stopped run took too long");
            }
        }
    }
    let start = clear_start(columns.is_some_and(|c| c.started_at));
    let all = change(unlock(start), vec![is("locked_by", worker.id.clone())]);
    if let Err(e) = crate::sql::change_on(&all, pool).await {
        tracing::error!(target: "rustango::jobs::pg", worker = %worker.id, error = %e, "releasing an aborted job failed");
    }
}

/// Unlock `worker`'s rows, each with the history row of its lost run.
async fn release_lost(
    pool: &Pool,
    worker: &Worker,
    columns: LeaseColumns,
    tenant: Option<&str>,
) -> Result<(), crate::sql::ExecError> {
    let mine = vec![is("locked_by", worker.id.clone())];
    for row in read_held(pool, mine, columns, tenant).await? {
        let start = clear_start(columns.started_at);
        let free = change(unlock(start), held_by(&worker.id, row.id));
        let lost = row.lost("the worker was stopped before this run finished");
        end_run(pool, &worker.shape, &[free], lost.as_ref()).await?;
    }
    Ok(())
}

/// Unlock a row this worker picked but did not run, refunding the attempt.
async fn unpick(pool: &Pool, worker: &Worker, id: i64) {
    let back = unrun(worker.clear_start(pool).await, worker, id);
    let back = within(pool, crate::sql::change_on(&back, pool)).await;
    if let Err(e) = back.and_then(|changed| changed) {
        tracing::error!(target: "rustango::jobs::pg", id, worker = %worker.id, error = %e, "releasing an unrun job failed");
    }
}

/// The change of [`unpick`], with `start` from [`clear_start`].
fn unrun(start: Option<Assignment>, worker: &Worker, id: i64) -> RowChange {
    let mut set = unlock(start);
    set.push(Assignment::new("attempt", F("attempt") - 1));
    change(set, held_by(&worker.id, id))
}

/// Waits between the tries of a finishing write, each ±10 %.
const FINISH_WAITS: [Duration; 4] = [
    Duration::from_millis(50),
    Duration::from_millis(150),
    Duration::from_millis(400),
    Duration::from_millis(700),
];

/// Most time the retries may take: below the shutdown grace (5 s) and the
/// reclaim age (5 min), so neither hands out the row in between.
const FINISH_BUDGET: Duration = Duration::from_secs(2);

/// Run a finishing write, again after a short wait while it fails: left
/// unwritten, a finished job would run again. `false` once this worker no
/// longer holds the row. The lease is kept meanwhile, so a write that waits
/// for a locked table lets no reclaim start the job a second time, up to
/// [`ENDING_LEASE`]; after that it is given up as a lost lease, never tried
/// again, as the server may still commit it.
async fn finish_write<F, Fut>(
    pool: &Pool,
    worker: &Worker,
    id: i64,
    what: &str,
    write: F,
) -> Result<bool, JobError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<bool, JobError>>,
{
    let ending = finish_tries(pool, worker, id, what, write);
    end_leased(pool, worker, id, ending)
        .await
        .unwrap_or(Ok(false))
}

/// The tries of [`finish_write`].
async fn finish_tries<F, Fut>(
    pool: &Pool,
    worker: &Worker,
    id: i64,
    what: &str,
    write: F,
) -> Result<bool, JobError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<bool, JobError>>,
{
    let mut last = match write().await {
        Err(e) => e,
        held => return held,
    };
    let retries = async {
        for wait in FINISH_WAITS {
            tracing::warn!(target: "rustango::jobs::pg", id, error = %last, "job {what} failed; trying again");
            if !heartbeat(pool, &worker.id, id).await {
                return Some(false);
            }
            tokio::time::sleep(jitter(wait)).await;
            match write().await {
                Err(e) => last = e,
                Ok(held) => return Some(held),
            }
        }
        None
    };
    let held = tokio::time::timeout(FINISH_BUDGET, retries).await;
    held.ok().flatten().ok_or(last)
}

/// `wait` ±10 %, so tenants and processes do not act in step.
pub(crate) fn jitter(wait: Duration) -> Duration {
    wait.mul_f64(0.9 + 0.2 * unit_random())
}

/// A number in `[0, 1)`, not for secrets.
pub(crate) fn unit_random() -> f64 {
    let bits = uuid::Uuid::new_v4().as_u128() >> 75;
    #[allow(clippy::cast_precision_loss)]
    let unit = bits as f64 / (1u64 << 53) as f64;
    unit
}

/// Log a finishing write that failed or found the lease gone.
fn log_finish(what: &str, id: i64, worker: &Worker, res: Result<bool, JobError>) {
    match res {
        Ok(false) => {
            tracing::warn!(target: "rustango::jobs::pg", id, worker = %worker.id, "job lease lost; {what} skipped")
        }
        Ok(true) => {}
        Err(e) => {
            tracing::error!(target: "rustango::jobs::pg", id, error = %e, "job {what} failed")
        }
    }
}

/// Delete a finished job — only while this worker still holds it.
async fn finish_job(pool: &Pool, worker: &Worker, id: i64, row: Option<EndedRun>) {
    let change = [delete_held(worker, id)];
    let write = || worker.end(pool, &change, row.as_ref());
    let done = finish_write(pool, worker, id, "delete", write).await;
    log_finish("delete", id, worker, done);
}

fn delete_held(worker: &Worker, id: i64) -> RowChange {
    let held = WhereExpr::And(held_by(&worker.id, id));
    RowChange::Delete(DeleteQuery::new(&JOBS, held))
}

/// MySQL's `TEXT` holds 65,535 bytes; a longer write fails in strict mode.
pub(crate) const LAST_ERROR_MAX_BYTES: usize = 65_535;

/// `error` as it is stored: cut on every backend, so it reads the same anywhere.
fn stored_error(error: &str) -> String {
    crate::migrate::ddl::clip(error, LAST_ERROR_MAX_BYTES).to_owned()
}

async fn schedule_retry(
    pool: &Pool,
    worker: &Worker,
    id: i64,
    next_run: DateTime<Utc>,
    last_error: &str,
    row: Option<EndedRun>,
) {
    let mut set = unlock(worker.clear_start(pool).await);
    set.push(Assignment::new("run_at", next_run));
    set.push(Assignment::new("last_error", stored_error(last_error)));
    let change = [change(set, held_by(&worker.id, id))];
    let write = || worker.end(pool, &change, row.as_ref());
    let done = finish_write(pool, worker, id, "retry", write).await;
    log_finish("retry", id, worker, done);
}

/// The error of a job whose earlier runs spent its attempts.
pub(super) const NO_ATTEMPTS_LEFT: &str =
    "no attempts left: an earlier run stopped without finishing";

/// How a job died: its error, and the history row of its last run.
struct DeadEnd<'a> {
    error: &'a str,
    row: Option<EndedRun>,
}

async fn handle_dead_letter(
    pool: &Pool,
    dead_letter: &Arc<Mutex<Option<DeadLetterFn>>>,
    worker: &Worker,
    job: &PickedJob,
    entry: &Registered,
    DeadEnd { error, row }: DeadEnd<'_>,
    tenant: Option<&RunTenant>,
) {
    // Confirm the lease first: the callback must not fire for a row
    // another worker now owns.
    if !heartbeat(pool, &worker.id, job.id).await {
        return;
    }
    // Kept before the callback runs, which may panic or be unset. The
    // callback is at most once: a crash after the move skips it.
    let row = row.as_ref();
    let kept = &entry.kept_error(error);
    let write = || async move {
        let columns = worker.shape.get(pool).await?;
        bury(pool, worker, job, columns, kept, row).await
    };
    match finish_write(pool, worker, job.id, "dead letter", write).await {
        Ok(true) => {}
        // The lease went: not ours to finish.
        Ok(false) => return,
        Err(e) => {
            // Left in place, its attempts spent: a reclaim dead-letters it
            // again instead of running it.
            spend_attempts(pool, worker, job, kept, row).await;
            tracing::error!(
                target: "rustango::jobs::pg", id = job.id, job = entry.name, error = %e,
                "keeping a dead job failed; it stays in rustango_jobs. \
                 Call PgJobQueue::ensure_table to add rustango_jobs_failed"
            );
            return;
        }
    }
    let cb = dead_letter.lock().await.clone();
    if let Some(cb) = cb {
        let attempts = u32::try_from(job.attempt).unwrap_or(0);
        #[cfg_attr(not(feature = "tenancy"), allow(unused_mut))]
        let mut dl = entry.dead_letter(job.payload.clone(), attempts, error.to_owned());
        #[cfg(feature = "tenancy")]
        {
            dl.tenant = tenant.cloned();
        }
        // The callback sees who enqueued the job and the tenant it ran on,
        // as the job did.
        job.context
            .clone()
            .install(run_scope(pool, tenant, super::deliver_dead_letter(cb, dl)))
            .await;
    } else {
        tracing::error!(
            target: "rustango::jobs::pg", job = entry.name,
            attempts = job.attempt,
            // As the dead row keeps it: a sealed job's text can quote its payload.
            error = kept.as_str(),
            "job dead-lettered into rustango_jobs_failed (no callback configured)"
        );
    }
}

/// Move a dead job to `rustango_jobs_failed` in one transaction, copying
/// its row. `false` when this worker no longer holds it.
async fn bury(
    pool: &Pool,
    worker: &Worker,
    job: &PickedJob,
    columns: Columns,
    error: &str,
    row: Option<&EndedRun>,
) -> Result<bool, JobError> {
    let mut columns_to: Vec<(&'static str, Expr)> = vec![
        ("job_id", F("id").into()),
        ("name", F("name").into()),
        ("payload", F("payload").into()),
        // The row's own count includes a pickup that ran nothing.
        ("attempts", job.attempt.into()),
        ("created_at", F("created_at").into()),
    ];
    // Kept for a retry's budget.
    if columns.failed_max_attempts {
        columns_to.push(("max_attempts", F("max_attempts").into()));
    }
    columns_to.extend(carried_columns(columns.carried));
    columns_to.push(("error", stored_error(error).into()));
    columns_to.push(("failed_at", whole_micros(local_now()).into()));
    let held = matching(&JOBS, held_by(&worker.id, job.id));
    let change = [
        RowChange::Copy(tables::copy(held, &FAILED, columns_to)),
        delete_held(worker, job.id),
    ];
    worker.end(pool, &change, row).await
}

/// Leave a dead job no attempts, so a reclaim dead-letters it again
/// instead of running it.
async fn spend_attempts(
    pool: &Pool,
    worker: &Worker,
    job: &PickedJob,
    error: &str,
    row: Option<&EndedRun>,
) {
    let id = job.id;
    let mut set = vec![Assignment::new("last_error", stored_error(error))];
    if job.attempt < job.max_attempts {
        if worker.shape.get(pool).await.is_ok_and(|c| c.budget) {
            // The cap comes down to the real count; a retry reads `budget`.
            let budget = coalesce([F("budget").into(), job.max_attempts.into()]);
            set.push(Assignment::new("budget", budget));
            set.push(Assignment::new("max_attempts", job.attempt));
        } else {
            set.push(Assignment::new("attempt", job.max_attempts));
        }
    } else {
        // Without the pickup that ran nothing.
        set.push(Assignment::new("attempt", job.attempt));
    }
    // The run is over: a reclaim must not record it once more as lost.
    set.extend(worker.clear_start(pool).await);
    let change = [change(set, held_by(&worker.id, id))];
    // Leased: until it is written a reclaim would run the job again.
    let done = end_leased(pool, worker, id, worker.end(pool, &change, row)).await;
    log_finish("attempt spend", id, worker, done.unwrap_or(Ok(false)));
}

/// Sealed payloads in `rustango_jobs` and `rustango_jobs_failed`, by the
/// key that opens them.
#[cfg(feature = "_aead")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SealedRows {
    pub(crate) current: usize,
    /// Open only under `RUSTANGO_SECRET_KEY_PREVIOUS`.
    pub(crate) previous: usize,
    pub(crate) resealed: usize,
    /// Claimed by a worker between the read and the write; run again later.
    pub(crate) skipped: usize,
    /// Neither key opens them, or not JSON; a worker dead-letters them.
    pub(crate) unreadable: usize,
}

#[cfg(feature = "_aead")]
impl SealedRows {
    /// One line for `reseal-jobs` and `reseal-tenant-secrets`.
    pub(crate) fn summary(&self, apply: bool) -> String {
        let unreadable = match self.unreadable {
            0 => String::new(),
            n => format!(", {n} unreadable (neither key opens, or not JSON)"),
        };
        if apply {
            format!(
                "{} re-sealed, {} skipped (claimed meanwhile){unreadable}",
                self.resealed, self.skipped
            )
        } else {
            format!("{} under the previous key{unreadable}", self.previous)
        }
    }

    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn add(&mut self, other: Self) {
        self.current += other.current;
        self.previous += other.previous;
        self.resealed += other.resealed;
        self.skipped += other.skipped;
        self.unreadable += other.unreadable;
    }
}

/// Rows read per page while re-sealing.
#[cfg(feature = "_aead")]
const RESEAL_PAGE: i64 = 500;

/// Rows re-sealed per UPDATE: 3 binds each, under every backend's bind limit.
#[cfg(feature = "_aead")]
const RESEAL_BATCH: usize = 100;

/// Count the sealed job payloads on `pool` by key and, with `apply`, seal
/// again under the current key those only the previous key opens. `tenant`
/// is the org id the tenant workers bind them to. A table not there is skipped.
///
/// # Errors
/// [`JobError::Store`] when a read or write fails.
#[cfg(feature = "_aead")]
pub(crate) async fn reseal_rows(
    pool: &Pool,
    tenant: Option<i64>,
    apply: bool,
) -> Result<SealedRows, JobError> {
    use super::sealed::{reseal, Resealed};
    let mut out = SealedRows::default();
    for table in [&JOBS, &FAILED] {
        let cols = match own_table(pool, table.table).await {
            Ok(cols) => cols,
            Err(JobError::TableMissing { .. }) => continue,
            Err(e) => return Err(e),
        };
        let queue = if cols.contains_key("queue_name") {
            F("queue_name").into()
        } else {
            null_of(FieldType::String)
        };
        // Text, as the workers read it: one row that is not JSON is counted, not fatal.
        let columns = vec![
            F("id").into(),
            F("name").into(),
            as_text(F("payload").into()),
            queue,
        ];
        let page = |after: i64| {
            let mut page =
                matching(table, vec![filter("id", Op::Gt, after)]).computed(columns.clone());
            page.order_by = order([("id", false)]);
            page.limit = Some(RESEAL_PAGE);
            page
        };
        let mut after = 0i64;
        loop {
            type Row = (i64, String, Option<String>, Option<String>);
            let rows: Vec<Row> = crate::sql::select_rows_on(&page(after), pool)
                .await
                .map_err(JobError::Store)?;
            let Some(last) = rows.last() else { break };
            after = last.0;
            let mut fresh_rows = Vec::new();
            for (id, name, payload, queue) in rows {
                let Some(payload) = payload.and_then(|p| serde_json::from_str::<Value>(&p).ok())
                else {
                    out.unreadable += 1;
                    continue;
                };
                match reseal(&payload, &Aad::new(&name, queue.as_deref(), tenant)) {
                    Resealed::Plain => {}
                    Resealed::Current => out.current += 1,
                    Resealed::Unreadable => out.unreadable += 1,
                    Resealed::Previous(fresh) => {
                        out.previous += 1;
                        fresh_rows.push((id, fresh));
                    }
                }
            }
            if !apply {
                continue;
            }
            for batch in fresh_rows.chunks(RESEAL_BATCH) {
                let wrote = reseal_batch(pool, table, batch).await?;
                out.resealed += wrote;
                out.skipped += batch.len() - wrote;
            }
        }
    }
    Ok(out)
}

/// One UPDATE writing each row's re-sealed payload; returns the rows written.
#[cfg(feature = "_aead")]
async fn reseal_batch(
    pool: &Pool,
    table: &'static crate::core::ModelSchema,
    batch: &[(i64, Value)],
) -> Result<usize, JobError> {
    let payload = batch.iter().fold(case(), |payload, (id, fresh)| {
        payload.when(is("id", *id), fresh.clone())
    });
    let mut filters = vec![tables::one_of("id", batch.iter().map(|(id, _)| *id))];
    // A claimed row is left: its worker opens it under either key.
    if table.table == JOBS.table {
        filters.push(is_null("locked_at"));
    }
    let set = vec![Assignment::new("payload", payload)];
    let update = UpdateQuery::new(table, set, WhereExpr::And(filters));
    let wrote = crate::sql::update_pool(&update, pool)
        .await
        .map_err(JobError::Store)?;
    Ok(usize::try_from(wrote)
        .unwrap_or(usize::MAX)
        .min(batch.len()))
}

/// For `check --deploy`: a warning while `RUSTANGO_SECRET_KEY_PREVIOUS` is
/// set and sealed job payloads on `pool` (`label`) still need it.
#[cfg(feature = "_aead")]
pub(crate) async fn previous_key_audit(
    pool: &Pool,
    tenant: Option<i64>,
    label: &str,
) -> Option<String> {
    use crate::crypto::aead::PREVIOUS_KEY_VAR;
    std::env::var_os(PREVIOUS_KEY_VAR)?;
    match reseal_rows(pool, tenant, false).await {
        Ok(rows) if rows.previous == 0 => None,
        Ok(rows) => Some(format!(
            "{label}: {} sealed job payload(s) open only under {PREVIOUS_KEY_VAR}; \
             run `reseal-jobs --apply` before unsetting it",
            rows.previous
        )),
        Err(e) => Some(format!(
            "{label}: could not read the sealed job payloads: {e}"
        )),
    }
}

/// Best-effort hostname with no extra dependency: read the env var
/// most container runtimes set.
fn hostname() -> Option<String> {
    std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    //! Pure-Rust tests that need no database. Live PG / MySQL /
    //! SQLite coverage lives in `tests/jobs_*_live.rs`.

    use super::*;

    thread_local! {
        /// How far this thread's [`local_now`] runs ahead (or behind).
        pub(super) static SKEW: std::cell::Cell<chrono::TimeDelta> =
            const { std::cell::Cell::new(chrono::TimeDelta::zero()) };
    }

    /// Run this thread's process clock `by` off until the guard drops.
    #[cfg(feature = "sqlite")]
    fn skew_clock(by: chrono::TimeDelta) -> impl Drop {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SKEW.with(|s| s.set(chrono::TimeDelta::zero()));
            }
        }
        SKEW.with(|s| s.set(by));
        Reset
    }

    #[cfg(feature = "sqlite")]
    const TAKE: Take = Take {
        context: false,
        stamp: Stamp::Clear,
    };

    fn dummy_pool() -> Pool {
        // Never connects. Only lets us build a `PgJobQueue` for
        // assertions that do no I/O.
        #[cfg(feature = "postgres")]
        {
            Pool::Postgres(
                crate::sql::PgPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("postgres://localhost:1/none")
                    .expect("lazy pool"),
            )
        }
        #[cfg(all(not(feature = "postgres"), feature = "sqlite"))]
        {
            Pool::Sqlite(
                crate::sql::SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("sqlite::memory:")
                    .expect("lazy pool"),
            )
        }
        #[cfg(all(not(feature = "postgres"), not(feature = "sqlite"), feature = "mysql"))]
        {
            Pool::Mysql(
                crate::sql::MySqlPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("mysql://localhost:1/none")
                    .expect("lazy pool"),
            )
        }
    }

    #[tokio::test]
    async fn worker_id_prefix_includes_pid() {
        let q = PgJobQueue::with_workers(dummy_pool(), 0);
        assert!(q.worker_id_prefix.contains("pid:"));
    }

    /// Two hosts with no `HOSTNAME` and the same pid must not share a `locked_by`.
    #[tokio::test]
    async fn worker_id_prefix_has_a_per_process_nonce() {
        let q = PgJobQueue::with_workers(dummy_pool(), 0);
        let pid = format!("pid:{}:", std::process::id());
        let after_pid = q.worker_id_prefix.split_once(&pid).expect("pid").1;
        let nonce = after_pid.split(':').next().unwrap();
        assert!(
            nonce.len() >= 16 && nonce.bytes().all(|b| b.is_ascii_hexdigit()),
            "{}",
            q.worker_id_prefix
        );
    }

    #[tokio::test]
    async fn poll_interval_is_overridable() {
        let q = PgJobQueue::with_workers(dummy_pool(), 0).poll_interval(Duration::from_millis(250));
        assert_eq!(q.poll_interval, Duration::from_millis(250));
    }

    /// A zero interval would panic in `tokio::time::interval`.
    #[tokio::test]
    async fn heartbeat_interval_is_at_least_a_millisecond() {
        let q = PgJobQueue::with_workers(dummy_pool(), 0).heartbeat_interval(Duration::ZERO);
        assert_eq!(q.heartbeat_interval, Duration::from_millis(1));
    }

    #[tokio::test]
    async fn dead_letter_callback_can_be_set() {
        let q = PgJobQueue::with_workers(dummy_pool(), 0);
        q.on_dead_letter(|_| async {}).await;
        assert!(q.dead_letter.lock().await.is_some());
    }

    #[tokio::test]
    async fn register_lookups_handler_under_static_name() {
        use serde::{Deserialize, Serialize};

        #[derive(Serialize, Deserialize)]
        struct Demo;

        impl Job for Demo {
            const NAME: &'static str = "demo:job";
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }

        let q = PgJobQueue::with_workers(dummy_pool(), 0);
        q.register::<Demo>().await;
        let r = q.core.registry.lock().await.lookup("demo:job");
        assert_eq!(r.expect("registered").name, "demo:job");
    }

    /// A job holding the only connection must not stall its heartbeat.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn heartbeat_waits_beside_a_job_holding_the_connection() {
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        let pool = Pool::Sqlite(sqlite.clone());
        PgJobQueue::ensure_table(&pool).await.expect("table");
        let worker = Worker {
            id: "w".into(),
            heartbeat: Duration::from_millis(20),
            shape: TableShape::default(),
            queue_name: None,
            history: HistoryMode::Never,
            ending_lease: ENDING_LEASE,
        };
        let job = async {
            let _conn = sqlite.acquire().await.expect("conn");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let started = std::time::Instant::now();
        let ((), held) = run_with_heartbeat(&pool, &worker, 1, LeaseLoss::new().0, job).await;
        assert!(held);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stalled for {:?}",
            started.elapsed()
        );
    }

    /// A worker host an hour slow, or a sweeper an hour fast, must not see a
    /// live lease as stale: every lease time is the database's.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn skewed_host_clocks_do_not_reclaim_a_live_lease() {
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        let pool = Pool::Sqlite(sqlite);
        PgJobQueue::ensure_table(&pool).await.expect("table");
        let due = Utc::now() - chrono::TimeDelta::hours(2);
        crate::sql::raw_execute_pool("INSERT INTO rustango_jobs (name, payload, max_attempts, run_at) VALUES ('j', '{}', 3, ?)", vec![crate::core::SqlValue::DateTime(due)], &pool)
        .await
        .expect("insert");
        let hour = chrono::TimeDelta::hours(1);
        let reclaim = || PgJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(3));
        {
            let _slow = skew_clock(-hour);
            let job = pick_one(&pool, "w", &TAKE, QueueFilter::All, &Skip(None), Claim::Any)
                .await
                .expect("pick")
                .0;
            assert!(matches!(job, Pick::Job(_)), "picked");
        }
        assert_eq!(reclaim().await.expect("reclaim"), 0, "slow worker's pickup");
        {
            let _slow = skew_clock(-hour);
            assert!(heartbeat(&pool, "w", 1).await, "still held");
        }
        assert_eq!(
            reclaim().await.expect("reclaim"),
            0,
            "slow worker's heartbeat"
        );
        {
            let _fast = skew_clock(hour);
            assert_eq!(reclaim().await.expect("reclaim"), 0, "fast sweeper");
        }
    }

    /// `Duration::ZERO` frees a lease taken in the same clock tick: SQLite's
    /// clock has whole milliseconds.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_zero_reclaim_frees_a_lease_taken_in_the_same_tick() {
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        let pool = Pool::Sqlite(sqlite);
        PgJobQueue::ensure_table(&pool).await.expect("table");
        let due = Utc::now() - chrono::TimeDelta::hours(1);
        crate::sql::raw_execute_pool("INSERT INTO rustango_jobs (name, payload, max_attempts, run_at) VALUES ('j', '{}', 3, ?)", vec![crate::core::SqlValue::DateTime(due)], &pool)
        .await
        .expect("insert");
        for round in 0..20 {
            let job = pick_one(&pool, "w", &TAKE, QueueFilter::All, &Skip(None), Claim::Any)
                .await
                .expect("pick")
                .0;
            assert!(matches!(job, Pick::Job(_)), "round {round}: picked");
            let freed = PgJobQueue::reclaim_stuck_jobs(&pool, Duration::ZERO)
                .await
                .expect("reclaim");
            assert_eq!(freed, 1, "round {round}");
        }
    }

    /// A database whose one job `worker` holds, and the job's row id.
    #[cfg(feature = "sqlite")]
    async fn one_claimed_job(worker: &str) -> (Pool, i64) {
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        let pool = Pool::Sqlite(sqlite);
        PgJobQueue::ensure_table(&pool).await.expect("table");
        let due = Utc::now() - chrono::TimeDelta::hours(1);
        let columns = vec!["name", "payload", "max_attempts", "run_at"];
        let values = vec![
            "j".into(),
            serde_json::json!({}).into(),
            3.into(),
            due.into(),
        ];
        let id = insert_id(&with_id(InsertQuery::new(&JOBS, columns, values)), &pool)
            .await
            .expect("insert");
        let job = pick_one(
            &pool,
            worker,
            &TAKE,
            QueueFilter::All,
            &Skip(None),
            Claim::Any,
        )
        .await;
        assert!(matches!(job, Ok((Pick::Job(_), _))), "picked");
        (pool, id)
    }

    /// A write that waits for a locked table keeps the lease, so no reclaim
    /// frees the job and runs it again meanwhile.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_slow_ending_keeps_the_lease() {
        let (pool, id) = one_claimed_job("w").await;
        let worker = Worker {
            id: "w".into(),
            heartbeat: Duration::from_millis(5),
            shape: TableShape::default(),
            queue_name: None,
            history: HistoryMode::Never,
            ending_lease: ENDING_LEASE,
        };
        let leased_at = || async {
            let row = matching(&JOBS, vec![is("id", id)]).projection(vec!["locked_at"]);
            let row: Vec<(DateTime<Utc>,)> =
                crate::sql::select_rows_on(&row, &pool).await.expect("row");
            row[0].0
        };
        let first = leased_at().await;
        // Ends once a beat came while it ran.
        let slow = || async {
            while leased_at().await == first {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Ok(true)
        };
        let ending = finish_write(&pool, &worker, id, "delete", slow);
        let ended = tokio::time::timeout(Duration::from_secs(10), ending).await;
        assert!(ended.expect("no beat while it ended").expect("held"));
    }

    /// An ending that never returns keeps its worker and its job only so long:
    /// then a reclaim frees the job.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_hanging_ending_gives_the_job_up() {
        let (pool, id) = one_claimed_job("w").await;
        let worker = Worker {
            id: "w".into(),
            heartbeat: Duration::from_millis(5),
            shape: TableShape::default(),
            queue_name: None,
            history: HistoryMode::Never,
            ending_lease: Duration::from_millis(100),
        };
        let hangs = std::future::pending::<Result<bool, JobError>>;
        let ending = finish_write(&pool, &worker, id, "delete", hangs);
        let ended = tokio::time::timeout(Duration::from_secs(10), ending).await;
        let ended = ended.expect("the hanging write kept the worker");
        assert!(!ended.expect("no error"), "taken for written");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let age = Duration::from_millis(20);
        let freed = PgJobQueue::reclaim_stuck_jobs(&pool, age).await;
        assert_eq!(freed.expect("sweep"), 1, "the hanging write kept the job");
    }

    /// Lease times come from the database's clock; the host's is read only
    /// through `local_now`, which the skew test can move.
    #[test]
    fn the_host_clock_is_read_only_through_local_now() {
        let src = include_str!("pg.rs");
        let body = &src[..src.find("\nmod tests").expect("the test module")];
        let reads = body.matches("Utc::now()").count();
        assert_eq!(reads, 1, "read the host clock through `local_now`");
        let at = body.find("Utc::now()").expect("one read");
        let local_now = body.find("fn local_now()").expect("local_now");
        assert!(at > local_now && at - local_now < 80, "outside `local_now`");
    }

    /// Every backend stores whole µs; the id `enqueue` returns must match.
    #[test]
    fn enqueue_times_are_cut_to_whole_micros() {
        let at = DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        assert_eq!(whole_micros(at).timestamp_subsec_nanos(), 123_456_000);
    }

    #[tokio::test]
    async fn register_lookup_returns_none_for_unknown_name() {
        let q = PgJobQueue::with_workers(dummy_pool(), 0);
        assert!(q.core.registry.lock().await.lookup("unknown").is_none());
    }

    /// The probe as SQL without its quotes, and the names it binds.
    #[cfg(all(feature = "sqlite", feature = "tenancy"))]
    fn probe_sql(
        d: &crate::sql::Sqlite,
        queues: &[QueueFilter<'_>],
        skip: &Skip,
        limits: bool,
        count_running: bool,
    ) -> (String, Vec<String>) {
        let probe = probe_rows(queues, skip, limits, count_running);
        let stmt = crate::sql::compile_value_rows(d, &probe).expect("compiles");
        let binds = stmt.params().iter().map(|p| match p {
            SqlValue::String(s) => s.clone(),
            other => panic!("{other:?}"),
        });
        (stmt.sql.replace('"', ""), binds.collect())
    }

    #[cfg(all(feature = "sqlite", feature = "tenancy"))]
    const RUNNING_SQL: &str = "SELECT COUNT(*) FROM rustango_jobs WHERE locked_at IS NOT NULL";

    /// The probe of the unnamed queue alone keeps its old shape; queues and
    /// limits add `UNION ALL` branches, never a `GROUP BY` over the backlog.
    #[cfg(all(feature = "sqlite", feature = "tenancy"))]
    #[test]
    fn probe_sql_is_pinned() {
        let d = crate::sql::Sqlite;
        let skip = Skip(None);
        let (one, binds) = probe_sql(&d, &[QueueFilter::Unnamed], &skip, false, false);
        let now = crate::sql::Dialect::utc_now_sql(&d);
        assert_eq!(
            one,
            format!(
                "SELECT {now} AS db_now, \
                 (SELECT MIN(run_at) FROM rustango_jobs WHERE locked_at IS NULL AND queue_name IS NULL) AS next_run, \
                 (SELECT MIN(locked_at) FROM rustango_jobs WHERE locked_at IS NOT NULL AND queue_name IS NULL) AS oldest_lock"
            )
        );
        assert!(binds.is_empty());
        let queues = [QueueFilter::Unnamed, QueueFilter::Named("bulk")];
        let (two, binds) = probe_sql(&d, &queues, &skip, true, true);
        assert_eq!(two.matches(" UNION ALL ").count(), 1);
        assert!(!two.contains("GROUP BY"), "{two}");
        assert_eq!(two.matches("limit_key IS NULL").count(), 2);
        assert_eq!(two.matches("limit_key IS NOT NULL").count(), 2);
        assert_eq!(two.matches(RUNNING_SQL).count(), 1);
        // Label, then the name in each of its three reads, in text order.
        assert_eq!(binds, vec!["bulk"; 4]);
    }

    /// An idle poll of a table that holds no limited row reads nothing for limits.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_idle_poll_reads_nothing_for_limits() {
        use crate::sql::query_counter::QueryCounter;
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        let pool = Pool::Sqlite(sqlite);
        PgJobQueue::ensure_table(&pool).await.expect("table");
        let q = PgJobQueue::with_workers(pool.clone(), 0);
        let sink = q.sink();
        let worker = Worker {
            id: "w".into(),
            heartbeat: Duration::from_secs(1),
            shape: TableShape::default(),
            queue_name: None,
            history: HistoryMode::Never,
            ending_lease: ENDING_LEASE,
        };
        // Warm: the shape's catalog reads are not the poll's.
        assert!(worker.shape.get(&pool).await.expect("shape").can_limit());
        let (picked, reads) = QueryCounter::scope(async {
            let picked = pick_next(&sink, &worker, Duration::from_secs(1)).await;
            (picked, QueryCounter::current())
        })
        .await;
        assert!(matches!(picked, Ok(Pick::Empty)));
        assert_eq!(reads, 0, "an idle poll read limits");
    }

    /// Four idle workers look once per poll together, and a timed look that
    /// finds a job sends the next idle worker at once.
    #[tokio::test(start_paused = true)]
    async fn idle_workers_share_one_timed_look() {
        const POLL: Duration = Duration::from_secs(1);
        let lookout = Lookout::new();
        lookout.look_in(POLL);
        let looks = std::cell::Cell::new(0);
        let idle = || async {
            loop {
                lookout.my_look(POLL).await;
                looks.set(looks.get() + 1);
                lookout.look_in(POLL);
            }
        };
        let four = || futures_util::future::join_all([idle(), idle(), idle(), idle()]);
        let ran = tokio::time::timeout(Duration::from_millis(10_500), four()).await;
        assert!(ran.is_err(), "the workers never end");
        assert_eq!(looks.get(), 10);

        // Every worker finds a job on its timed look, and none waits a poll.
        let start = tokio::time::Instant::now();
        lookout.look_in(POLL);
        let busy = || async {
            lookout.my_look(POLL).await;
            lookout.look_in(Duration::ZERO);
        };
        futures_util::future::join_all([busy(), busy(), busy(), busy()]).await;
        assert!(start.elapsed() < POLL + Duration::from_millis(50));
    }

    /// The same through real workers on every backend. Claims are not counted
    /// as queries; on MySQL and SQLite each one opens a transaction, which is.
    #[cfg(all(feature = "tenancy", feature = "testkit"))]
    mod shared_look {
        use super::super::*;
        use crate::sql::query_counter::QueryCounter;
        use crate::testkit::matrix::OwnDatabase;

        async fn no_table(_: &Pool) {}

        async fn idle_workers_poll_as_one(pool: &Pool) {
            const POLL: Duration = Duration::from_millis(200);
            let db = OwnDatabase::on(pool).await;
            PgJobQueue::ensure_table(&db.pool).await.expect("table");
            let queue = PgJobQueue::with_workers(db.pool.clone(), 4);
            let (sink, lookout) = (Arc::new(queue.sink()), Arc::new(Lookout::new()));
            let (run, stop) = Running::<usize>::new();
            let workers = (0..4).map(|n| {
                let shared = (sink.clone(), lookout.clone());
                let dead = queue.dead_letter.clone();
                worker_loop(shared, dead, stop.clone(), POLL, queue.worker(n))
            });
            let looks = QueryCounter::scope(async {
                let all = futures_util::future::join_all(workers);
                let _ = tokio::time::timeout(POLL * 10, all).await;
                QueryCounter::transactions()
            })
            .await;
            drop(run);
            if !crate::sql::claims_alone(&db.pool) {
                // Four first looks, then at most one per poll.
                assert!((8..=14).contains(&looks), "{looks} looks");
            }
        }

        crate::tri_dialect_test!(
            setup: no_table,
            scenarios: [idle_workers_poll_as_one],
        );
    }

    /// A claim of every column waits for another writer, as each claim does.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_claim_of_every_column_waits_for_a_writer() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Any;
        impl Job for Any {
            const NAME: &'static str = "test:any";
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().expect("dir");
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("q.db").display());
        let pool = Pool::connect(&url).await.expect("pool");
        PgJobQueue::ensure_table(&pool).await.expect("table");
        let q = PgJobQueue::with_workers(pool.clone(), 0).allow_unregistered_dispatch();
        q.enqueue(&Any, Dispatch::now()).await.expect("a job");
        let writer = crate::sql::begin_claim(&pool, true).await.expect("begin");
        let done = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            writer.commit().await.expect("commit");
        });
        let all = (QueueFilter::All, Skip(None));
        let job = pick_one(&pool, "w", &TAKE, all.0, &all.1, Claim::Any).await;
        assert!(matches!(job, Ok((Pick::Job(_), _))), "it did not wait");
        done.await.expect("the writer");
    }

    /// A limited dispatch to a table without the gate is refused, never stored unlimited.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_limit_without_the_gate_is_refused() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Limited;
        impl Job for Limited {
            const NAME: &'static str = "test:limited";
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }
        let pool = Pool::connect("sqlite::memory:").await.expect("pool");
        PgJobQueue::ensure_table(&pool).await.expect("table");
        crate::sql::raw_execute_pool("DROP TABLE rustango_job_gate", Vec::new(), &pool)
            .await
            .expect("drop the gate");
        let q = PgJobQueue::with_workers(pool.clone(), 0);
        q.register::<Limited>().await;
        let limit = super::super::JobLimit::new("k", std::num::NonZeroU32::MIN).unwrap();
        let err = q
            .enqueue(&Limited, Dispatch::now().limit(limit))
            .await
            .unwrap_err();
        assert!(
            matches!(err, JobError::TableMissing { table: GATE_TABLE }),
            "{err}"
        );
        assert_eq!(q.pending_count().await, 0);
    }
}
