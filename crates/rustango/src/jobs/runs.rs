//! The run history of a database queue: one row in `rustango_job_runs` per
//! ended run, written together with the change of the job's own row.
//!
//! It never changes a job's fate: when the history part of a write fails,
//! the job's part runs again alone, at once.
//!
//! Raw SQL like the rest of `jobs/`: the job tables have no model.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::pg::{live_column_types, local_now, Columns, QueueFilter, TableShape};
use super::{HistoryMode, JobError};
use crate::core::SqlValue;
use crate::sql::{BootIndex, DialectKind, ExecError, Pool};

/// The history's table.
pub(crate) const RUNS: &str = "rustango_job_runs";

/// The most of an error the history keeps; the full text stays with the job.
const ERROR_MAX_BYTES: usize = 4096;
/// Characters of the source and the worker id: MySQL's column widths.
const SOURCE_MAX_CHARS: usize = 200;
const WORKER_MAX_CHARS: usize = 255;

// ------------------------------------------------------------------ settings

/// What a database queue records of its ended runs, and for how long. Off
/// until you pass one to `DatabaseJobQueue::run_history` or
/// `TenantJobs::run_history`.
///
/// ```
/// use std::time::Duration;
/// use rustango::jobs::{HistoryMode, RunHistory};
///
/// let history = RunHistory::new()
///     .keep_ok(Duration::from_secs(86_400))
///     .keep_failures(Duration::from_secs(30 * 86_400))
///     .mode(HistoryMode::FailuresOnly);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RunHistory {
    mode: HistoryMode,
    keep_ok: Duration,
    keep_failures: Duration,
}

impl Default for RunHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl RunHistory {
    /// Every run; good ones kept 7 days, the others 90.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mode: HistoryMode::All,
            keep_ok: Duration::from_secs(7 * 86_400),
            keep_failures: Duration::from_secs(90 * 86_400),
        }
    }

    /// Record nothing new, and go on deleting old rows by age: switching the
    /// history off never freezes the errors it holds.
    #[must_use]
    pub fn off() -> Self {
        Self::new().mode(HistoryMode::Never)
    }

    /// How long a run that ended well stays. Default: 7 days.
    #[must_use]
    pub fn keep_ok(mut self, age: Duration) -> Self {
        self.keep_ok = age;
        self
    }

    /// How long a run that failed, was tried again or was lost with its
    /// worker stays. Default: 90 days.
    #[must_use]
    pub fn keep_failures(mut self, age: Duration) -> Self {
        self.keep_failures = age;
        self
    }

    /// Which runs to record. A job type's own [`Job::HISTORY`] can only make
    /// it stricter.
    ///
    /// [`Job::HISTORY`]: super::Job::HISTORY
    #[must_use]
    pub fn mode(mut self, mode: HistoryMode) -> Self {
        self.mode = mode;
        self
    }

    fn keeps(&self, outcome: RunOutcome) -> Duration {
        match outcome {
            RunOutcome::Ok => self.keep_ok,
            RunOutcome::Retry | RunOutcome::Failed | RunOutcome::Lost => self.keep_failures,
        }
    }
}

impl HistoryMode {
    fn records(self, outcome: RunOutcome) -> bool {
        match self {
            Self::All => true,
            Self::FailuresOnly => outcome != RunOutcome::Ok,
            Self::Never => false,
        }
    }
}

/// How one run of a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RunOutcome {
    /// The job returned `Ok`.
    Ok,
    /// It failed and runs again.
    Retry,
    /// It failed for good: the job is in `rustango_jobs_failed`.
    Failed,
    /// Its worker died or was stopped before the job came back.
    Lost,
}

impl RunOutcome {
    /// Every outcome.
    pub const ALL: [Self; 4] = [Self::Ok, Self::Retry, Self::Failed, Self::Lost];

    /// The stored name: `ok`, `retry`, `failed` or `lost`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Retry => "retry",
            Self::Failed => "failed",
            Self::Lost => "lost",
        }
    }

    /// Back from [`Self::as_str`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.as_str() == name)
    }
}

// ------------------------------------------------------------------ table

/// By outcome and end for the clean-up and the summary; by job for its page.
const RUNS_INDEXES: &[BootIndex] = &[
    BootIndex {
        name: "rustango_job_runs_done_idx",
        columns: &["outcome", "finished_at"],
        unique: false,
        partial: None,
    },
    BootIndex {
        name: "rustango_job_runs_job_idx",
        columns: &["job_id"],
        unique: false,
        partial: None,
    },
];

/// `rustango_job_runs` on `kind`'s backend. Names compare byte for byte on
/// MySQL too, as handlers are looked up.
fn runs_table_sql(kind: DialectKind) -> &'static str {
    match kind {
        DialectKind::Postgres => {
            "\
CREATE TABLE IF NOT EXISTS rustango_job_runs (
    id             BIGSERIAL   PRIMARY KEY,
    job_id         BIGINT      NOT NULL,
    job_created_at TIMESTAMPTZ,
    attempt        INTEGER     NOT NULL,
    name           TEXT        NOT NULL,
    queue_name     TEXT,
    source         TEXT,
    outcome        TEXT        NOT NULL,
    due_at         TIMESTAMPTZ,
    started_at     TIMESTAMPTZ NOT NULL,
    finished_at    TIMESTAMPTZ NOT NULL,
    duration_us    BIGINT      NOT NULL,
    error          TEXT,
    worker         TEXT        NOT NULL
)"
        }
        DialectKind::Mysql => {
            "\
CREATE TABLE IF NOT EXISTS `rustango_job_runs` (
    `id`             BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    `job_id`         BIGINT       NOT NULL,
    `job_created_at` DATETIME(6),
    `attempt`        INT          NOT NULL,
    `name`           VARCHAR(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    `queue_name`     VARCHAR(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    `source`         VARCHAR(200) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    `outcome`        VARCHAR(16)  CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    `due_at`         DATETIME(6),
    `started_at`     DATETIME(6)  NOT NULL,
    `finished_at`    DATETIME(6)  NOT NULL,
    `duration_us`    BIGINT       NOT NULL,
    `error`          TEXT         CHARACTER SET utf8mb4,
    `worker`         VARCHAR(255) CHARACTER SET utf8mb4 NOT NULL
)"
        }
        DialectKind::Sqlite => {
            "\
CREATE TABLE IF NOT EXISTS rustango_job_runs (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id         INTEGER NOT NULL,
    job_created_at TEXT,
    attempt        INTEGER NOT NULL,
    name           TEXT    NOT NULL,
    queue_name     TEXT,
    source         TEXT,
    outcome        TEXT    NOT NULL,
    due_at         TEXT,
    started_at     TEXT    NOT NULL,
    finished_at    TEXT    NOT NULL,
    duration_us    INTEGER NOT NULL,
    error          TEXT,
    worker         TEXT    NOT NULL
)"
        }
    }
}

/// `rustango_job_runs` and its indexes.
pub(super) async fn ensure_runs_table(pool: &Pool) -> Result<(), ExecError> {
    crate::sql::run_ddl_idempotent(runs_table_sql(pool.dialect().kind()), pool).await?;
    crate::sql::ensure_indexes(pool, RUNS, RUNS_INDEXES).await
}

// Made with the other job tables, so switching the history on needs no migration.
inventory::submit! {
    crate::migrate::ensure::BootstrapTable {
        table: RUNS,
        holder: crate::migrate::ensure::BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_runs_table(pool)),
        ddl: |d| {
            let table = runs_table_sql(d.kind()).to_owned();
            Ok(super::pg::preview(table, RUNS, RUNS_INDEXES, d))
        },
    }
}

/// Whether the connection's own schema has the table, never another one's.
pub(super) async fn runs_here(pool: &Pool) -> Result<bool, ExecError> {
    Ok(!live_column_types(pool, RUNS).await?.is_empty())
}

// ------------------------------------------------------------------ the ending

/// A recorded run while it goes on: what its history row needs from the claim.
#[derive(Clone, Debug)]
pub(super) struct OpenRun {
    pub(super) job_id: i64,
    pub(super) job_created_at: Option<DateTime<Utc>>,
    pub(super) attempt: i32,
    pub(super) name: String,
    pub(super) queue: Option<String>,
    pub(super) source: Option<String>,
    pub(super) due_at: Option<DateTime<Utc>>,
    pub(super) started_at: DateTime<Utc>,
    pub(super) worker: String,
}

/// One history row, complete.
#[derive(Clone, Debug)]
pub(super) struct EndedRun {
    run: OpenRun,
    outcome: RunOutcome,
    finished_at: DateTime<Utc>,
    took: Duration,
    error: Option<String>,
}

impl OpenRun {
    /// Its row, ended at `finished_at` after the handler worked for `took`.
    pub(super) fn ended(
        self,
        outcome: RunOutcome,
        finished_at: DateTime<Utc>,
        took: Duration,
        error: Option<&str>,
    ) -> EndedRun {
        EndedRun {
            run: self,
            outcome,
            finished_at,
            took,
            error: error.map(|e| crate::migrate::ddl::clip(e, ERROR_MAX_BYTES).to_owned()),
        }
    }

    /// Its row when its worker went, last seen at `last_beat`.
    pub(super) fn lost(self, last_beat: DateTime<Utc>, why: &str) -> EndedRun {
        let finished_at = last_beat.max(self.started_at);
        let took = (finished_at - self.started_at).to_std().unwrap_or_default();
        self.ended(RunOutcome::Lost, finished_at, took, Some(why))
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

impl EndedRun {
    /// `(columns, values)` of its insert, bound from placeholder `first` on.
    /// A NULL is written out: PostgreSQL cannot type one bound as text.
    fn insert_parts(
        &self,
        d: &dyn crate::sql::Dialect,
        first: usize,
    ) -> (String, String, Vec<SqlValue>) {
        let run = &self.run;
        let text = |s: &Option<String>| s.clone().map(SqlValue::String);
        let cells: [(&str, Option<SqlValue>); 13] = [
            ("job_id", Some(SqlValue::I64(run.job_id))),
            ("job_created_at", run.job_created_at.map(SqlValue::DateTime)),
            ("attempt", Some(SqlValue::I32(run.attempt))),
            ("name", Some(SqlValue::String(run.name.clone()))),
            ("queue_name", text(&run.queue)),
            (
                "source",
                text(
                    &run.source
                        .as_deref()
                        .map(|s| clip_chars(s, SOURCE_MAX_CHARS)),
                ),
            ),
            (
                "outcome",
                Some(SqlValue::String(self.outcome.as_str().to_owned())),
            ),
            ("due_at", run.due_at.map(SqlValue::DateTime)),
            ("started_at", Some(SqlValue::DateTime(run.started_at))),
            ("finished_at", Some(SqlValue::DateTime(self.finished_at))),
            (
                "duration_us",
                Some(SqlValue::I64(
                    i64::try_from(self.took.as_micros()).unwrap_or(i64::MAX),
                )),
            ),
            ("error", text(&self.error)),
            (
                "worker",
                Some(SqlValue::String(clip_chars(&run.worker, WORKER_MAX_CHARS))),
            ),
        ];
        let mut binds = Vec::with_capacity(cells.len());
        let (mut cols, mut vals) = (Vec::new(), Vec::new());
        for (col, value) in cells {
            cols.push(col);
            vals.push(match value {
                Some(v) => {
                    binds.push(v);
                    d.placeholder(first + binds.len() - 1)
                }
                None => "NULL".to_owned(),
            });
        }
        (cols.join(", "), vals.join(", "), binds)
    }
}

/// One statement of an ending, with its binds.
#[derive(Clone)]
pub(crate) struct Change {
    pub(crate) sql: String,
    pub(crate) binds: Vec<SqlValue>,
}

/// The longest a write waits for the history: its table may be locked by a
/// maintenance command. MySQL counts lock waits in whole seconds.
const HISTORY_LIMIT: Duration = Duration::from_secs(1);
/// How long a database's history rests after such a wait.
const HISTORY_PAUSE: Duration = Duration::from_secs(60);

/// End a run: change the job's row by `change`, every statement under the
/// lease check, and add `row` only when each changed one. `false`: the lease
/// is gone, and nothing is written.
///
/// A failed history part costs one more try of the change alone; a locked
/// history [`HISTORY_LIMIT`] before it, once per [`HISTORY_PAUSE`].
pub(super) async fn end_run(
    pool: &Pool,
    shape: &TableShape,
    change: &[Change],
    row: Option<&EndedRun>,
) -> Result<bool, ExecError> {
    let Some(row) = row.filter(|_| !shape.history_rests()) else {
        return change_only(pool, change).await;
    };
    let (blocked, error) = match with_history(pool, change, row).await {
        Ok(held) => return Ok(held),
        Err(Failed::Job(e)) => return Err(e),
        Err(Failed::History { blocked, error }) => (blocked, error),
    };
    if blocked {
        shape.rest_history(HISTORY_PAUSE);
        tracing::warn!(
            target: "rustango::jobs::runs", id = row.run.job_id, error,
            "the run history of this database is locked; jobs go on without it for a minute"
        );
    } else if shape.first_history_warning() {
        tracing::warn!(
            target: "rustango::jobs::runs", id = row.run.job_id, error,
            "the run history of this database was not written; jobs go on without it"
        );
    }
    // The server may have committed the first try after the client gave up.
    Ok(change_only(pool, change).await? || is_written(pool, row).await)
}

/// Why a write with history failed.
enum Failed {
    /// Before the history's part, by a wait the change alone would repeat.
    Job(ExecError),
    History {
        /// Another session holds the history's table.
        blocked: bool,
        error: String,
    },
}

/// The change without a history row.
async fn change_only(pool: &Pool, change: &[Change]) -> Result<bool, ExecError> {
    if let [one] = change {
        let changed = crate::sql::raw_execute_pool(&one.sql, one.binds.clone(), pool).await?;
        return Ok(changed > 0);
    }
    in_one_transaction(pool, change, None)
        .await
        .map_err(|e| e.0)
}

/// The change and its history row, both or none.
async fn with_history(pool: &Pool, change: &[Change], row: &EndedRun) -> Result<bool, Failed> {
    let d = pool.dialect();
    match change {
        // One round trip: the row comes only from a change that met the job.
        // An open block needs the savepoint of the other branch.
        [one] if d.kind() == DialectKind::Postgres && !crate::sql::in_atomic(pool) => {
            let (cols, vals, more) = row.insert_parts(d, one.binds.len() + 1);
            // The server may run it after this client gave up: the attempt
            // keeps it off a later run of the same job on the same worker.
            let sql = format!(
                "WITH ended AS ({} AND attempt = {} RETURNING 1) \
                 INSERT INTO {RUNS} ({cols}) SELECT {vals} FROM ended",
                one.sql, row.run.attempt
            );
            let mut binds = one.binds.clone();
            binds.extend(more);
            // Not on the history's time. Dropped part way, it is discarded.
            let mut conn = pool.acquire().await.map_err(Failed::Job)?;
            let write = crate::sql::raw_execute_on(&sql, binds, &mut conn);
            match tokio::time::timeout(HISTORY_LIMIT, write).await {
                Ok(Ok(changed)) => Ok(changed > 0),
                Ok(Err(e)) => Err(Failed::History {
                    blocked: false,
                    error: e.to_string(),
                }),
                Err(_) => Err(Failed::History {
                    blocked: true,
                    error: format!("it took over {HISTORY_LIMIT:?}"),
                }),
            }
        }
        _ => in_one_transaction(pool, change, Some(row))
            .await
            .map_err(|(e, in_history)| {
                if !in_history && e.is_transient() && !e.is_deadlock() {
                    return Failed::Job(e);
                }
                Failed::History {
                    blocked: in_history && e.is_lock_wait(),
                    error: e.to_string(),
                }
            }),
    }
}

/// The change and the row in one transaction; an error says whether the
/// history's own statement failed. The server ends its lock waits, so the
/// transaction never outlives this call.
async fn in_one_transaction(
    pool: &Pool,
    change: &[Change],
    row: Option<&EndedRun>,
) -> Result<bool, (ExecError, bool)> {
    let d = pool.dialect();
    let kind = d.kind();
    let change = change.to_vec();
    let insert = row.map(|row| {
        let (cols, vals, binds) = row.insert_parts(d, 1);
        // MariaDB ignores `SET_VAR` and takes `SET STATEMENT` instead.
        let (maria, hint) = match kind {
            DialectKind::Mysql => {
                let secs = HISTORY_LIMIT.as_secs();
                let mut maria = String::new();
                crate::sql::mysql::ByServer {
                    mysql: "",
                    mariadb: &format!(
                        "SET STATEMENT lock_wait_timeout={secs}, innodb_lock_wait_timeout={secs} FOR"
                    ),
                }
                .write(&mut maria);
                maria.push(' ');
                (
                    maria,
                    format!("/*+ SET_VAR(lock_wait_timeout={secs}) SET_VAR(innodb_lock_wait_timeout={secs}) */ "),
                )
            }
            DialectKind::Postgres | DialectKind::Sqlite => (String::new(), String::new()),
        };
        let sql = format!("{maria}INSERT {hint}INTO {RUNS} ({cols}) VALUES ({vals})");
        Change { sql, binds }
    });
    let in_history = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let at = std::sync::Arc::clone(&in_history);
    let done = crate::sql::atomic(pool, move |tx| {
        Box::pin(async move {
            let history = |on| at.store(on, std::sync::atomic::Ordering::Relaxed);
            let mut tx = tx.lock().await?;
            // Before the change locks the job's row; the insert then never waits.
            if insert.is_some() && kind == DialectKind::Postgres {
                history(true);
                let lock = format!("LOCK TABLE {RUNS} IN ROW EXCLUSIVE MODE NOWAIT");
                crate::sql::raw_execute_tx(&lock, Vec::new(), &mut tx).await?;
                history(false);
            }
            for (n, one) in change.into_iter().enumerate() {
                if crate::sql::raw_execute_tx(&one.sql, one.binds, &mut tx).await? == 0 {
                    // Lost between two statements: roll the first back.
                    return if n == 0 {
                        Ok(false)
                    } else {
                        Err(ExecError::AtomicAborted)
                    };
                }
            }
            if let Some(insert) = insert {
                history(true);
                crate::sql::raw_execute_tx(&insert.sql, insert.binds, &mut tx).await?;
                history(false);
            }
            Ok(true)
        })
    })
    .await;
    match done {
        Err(ExecError::AtomicAborted) => Ok(false),
        done => done.map_err(|e| (e, in_history.load(std::sync::atomic::Ordering::Relaxed))),
    }
}

/// Whether `row` is in the history: then the run ended with it, and the
/// change that found no job came second. A read that fails counts as no.
async fn is_written(pool: &Pool, row: &EndedRun) -> bool {
    let d = pool.dialect();
    let run = &row.run;
    let sql = format!(
        "SELECT COUNT(*) FROM {RUNS} WHERE job_id = {} AND attempt = {} AND worker = {} \
         AND outcome = '{}' AND started_at = {}",
        d.placeholder(1),
        d.placeholder(2),
        d.placeholder(3),
        row.outcome.as_str(),
        d.placeholder(4),
    );
    let binds = vec![
        SqlValue::I64(run.job_id),
        SqlValue::I32(run.attempt),
        SqlValue::String(clip_chars(&run.worker, WORKER_MAX_CHARS)),
        SqlValue::DateTime(run.started_at),
    ];
    let read = crate::sql::raw_query_pool::<(i64,)>(&sql, binds, pool);
    let found = tokio::time::timeout(HISTORY_LIMIT, read).await;
    matches!(found, Ok(Ok(rows)) if rows.first().is_some_and(|r| r.0 > 0))
}

// ------------------------------------------------------------------ claims

/// What a claim writes to `rustango_jobs.started_at`: a value there says
/// that this run is recorded.
#[derive(Clone)]
pub(super) enum Stamp {
    /// The table has no such column.
    Absent,
    /// NULL: not recorded.
    Clear,
    /// The database's time, but NULL for these job types.
    Now { except: super::pg::Skip },
}

impl Stamp {
    /// Not recorded, on a table with or without the column.
    pub(super) fn of_off(has_column: bool) -> Self {
        if has_column {
            Self::Clear
        } else {
            Self::Absent
        }
    }

    /// The `, started_at = …` of the claim's `SET`, its names bound from
    /// placeholder `first` on.
    pub(super) fn set(&self, d: &dyn crate::sql::Dialect, now: &str, first: usize) -> String {
        match self {
            Self::Absent => String::new(),
            Self::Clear => CLEAR_START.to_owned(),
            Self::Now { except } => match except.any_of(d, first) {
                None => format!(", started_at = {now}"),
                // Only a type's own mode, so usually no names and no CASE.
                Some(never) => {
                    format!(", started_at = CASE WHEN {never} THEN NULL ELSE {now} END")
                }
            },
        }
    }

    pub(super) fn names(&self) -> &[String] {
        match self {
            Self::Now { except } => except.names(),
            Self::Absent | Self::Clear => &[],
        }
    }

    /// The claim reads the start back.
    pub(super) fn records(&self) -> bool {
        matches!(self, Self::Now { .. })
    }
}

/// Clears the start wherever a row is unlocked, so a later claim of an older
/// worker never leaves a stale one.
pub(super) const CLEAR_START: &str = ", started_at = NULL";

/// [`CLEAR_START`] on a table with the column.
pub(super) fn clear_start(has: bool) -> &'static str {
    if has {
        CLEAR_START
    } else {
        ""
    }
}

pub(super) fn records(queue: HistoryMode, job: HistoryMode, outcome: RunOutcome) -> bool {
    // The later variant is the stricter one.
    queue.max(job).records(outcome)
}

// ------------------------------------------------------------------ clean-up

/// When a queue's clean-up runs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    /// The first sweep after the start.
    pub(crate) first: Duration,
    pub(crate) every: Duration,
    /// The most time one sweep takes.
    pub(crate) limit: Duration,
    /// The wait after a sweep that hit its limit.
    pub(crate) again: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(10),
            every: Duration::from_secs(3600),
            limit: Duration::from_secs(20),
            again: Duration::from_secs(10),
        }
    }
}

/// How a clean-up ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clean {
    Done,
    /// It ran out of time with old rows left.
    More,
    Failed,
}

/// A database's place in the clean-up plan.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Turns {
    /// Sweeps that failed in a row.
    failed: u32,
}

impl Turns {
    /// The wait after a sweep: soon after a failure, then ever longer, so
    /// one bad statement never costs an hour nor a lasting one a flood.
    pub(crate) fn after(&mut self, clean: Clean, pace: &Pace) -> Duration {
        self.failed = match clean {
            Clean::Failed => self.failed.saturating_add(1),
            Clean::Done | Clean::More => 0,
        };
        match clean {
            Clean::Done => pace.every,
            Clean::More => pace.again,
            Clean::Failed => {
                let wait = pace.again * 2_u32.saturating_pow(self.failed.min(16));
                wait.min(pace.every.max(pace.again))
            }
        }
    }
}

/// A queue's history and clean-up settings.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Retention {
    pub(crate) runs: Option<RunHistory>,
    /// The age at which dead jobs go; `None` keeps them.
    pub(crate) dead: Option<Duration>,
    pub(crate) pace: Pace,
}

/// Rows one clean-up statement deletes.
const BATCH: usize = 500;
/// The pause between two batches, so jobs get their turn.
const PAUSE: Duration = Duration::from_millis(20);

/// The table and rows one clean-up looks at.
struct Old<'a> {
    table: &'static str,
    /// The indexed time a row's age counts from.
    at: &'static str,
    outcome: Option<RunOutcome>,
    queue: QueueFilter<'a>,
}

/// What a clean-up did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Swept {
    pub(super) deleted: u64,
    /// It stopped at its time limit with old rows left.
    pub(super) more: bool,
}

/// `keep` ago by this host's clock; `None` before any stored time.
fn cutoff_of(keep: Duration) -> Option<DateTime<Utc>> {
    let age = chrono::Duration::from_std(keep).ok()?;
    local_now().checked_sub_signed(age)
}

/// Delete the rows of `table`, a crate's own table with an `id` and an index
/// on `at`, that are as old as `cutoff` or older; `true` when `limit` ended it
/// first. For crates that keep records beside the job tables.
///
/// # Errors
/// [`JobError::TableMissing`] when the connection's own schema lacks it.
#[doc(hidden)]
pub async fn delete_older(
    pool: &Pool,
    table: &'static str,
    at: &'static str,
    cutoff: DateTime<Utc>,
    limit: Duration,
) -> Result<bool, JobError> {
    super::pg::own_table(pool, table).await?;
    let old = Old {
        table,
        at,
        outcome: None,
        queue: QueueFilter::All,
    };
    let until = Instant::now() + limit;
    let swept = purge(pool, &old, Some(cutoff), Some(until)).await;
    swept.map(|s| s.more).map_err(JobError::Store)
}

/// Delete `old`'s rows of `cutoff` or before, a batch at a time by key: a
/// delete by time would lock its index before the row, and MySQL deadlocks
/// that with a retry or an insert.
async fn purge(
    pool: &Pool,
    old: &Old<'_>,
    cutoff: Option<DateTime<Utc>>,
    until: Option<Instant>,
) -> Result<Swept, ExecError> {
    let mut done = Swept::default();
    let Some(cutoff) = cutoff else {
        return Ok(done);
    };
    let d = pool.dialect();
    let (table, at) = (old.table, old.at);
    let mut from: Option<DateTime<Utc>> = None;
    loop {
        let mut binds = vec![SqlValue::DateTime(cutoff)];
        let mut sql = format!(
            "SELECT id, {at} FROM {table} WHERE {at} <= {}",
            d.placeholder(1)
        );
        if let Some(outcome) = old.outcome {
            binds.push(SqlValue::String(outcome.as_str().to_owned()));
            sql.push_str(&format!(" AND outcome = {}", d.placeholder(binds.len())));
        }
        // Not again over rows another queue keeps longer.
        if let Some(from) = from {
            binds.push(SqlValue::DateTime(from));
            sql.push_str(&format!(" AND {at} >= {}", d.placeholder(binds.len())));
        }
        sql.push_str(&old.queue.and(&d.placeholder(binds.len() + 1)));
        binds.extend(old.queue.name().map(|n| SqlValue::String(n.to_owned())));
        sql.push_str(&format!(" ORDER BY {at} LIMIT {BATCH}"));
        let rows: Vec<(i64, DateTime<Utc>)> = crate::sql::raw_query_pool(&sql, binds, pool).await?;
        let Some(last) = rows.last() else {
            return Ok(done);
        };
        from = Some(last.1);
        let mut ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
        // One lock order, so two processes cleaning up at once never deadlock.
        ids.sort_unstable();
        let sql = format!(
            "DELETE FROM {table} WHERE id IN ({})",
            super::pg::id_marks(d, ids.len())
        );
        let binds = ids.iter().copied().map(SqlValue::I64).collect();
        done.deleted += crate::sql::raw_execute_pool(&sql, binds, pool).await?;
        if rows.len() < BATCH {
            return Ok(done);
        }
        if until.is_some_and(|t| Instant::now() >= t) {
            done.more = true;
            return Ok(done);
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// Delete the dead jobs of `queue` that died `keep` ago or earlier.
pub(super) async fn purge_dead(
    pool: &Pool,
    queue: QueueFilter<'_>,
    keep: Duration,
    until: Option<Instant>,
) -> Result<Swept, ExecError> {
    let old = Old {
        table: "rustango_jobs_failed",
        at: "failed_at",
        outcome: None,
        queue,
    };
    purge(pool, &old, cutoff_of(keep), until).await
}

/// Delete the history of `queue` by `history`'s ages, one outcome after the other.
pub(super) async fn purge_history(
    pool: &Pool,
    queue: QueueFilter<'_>,
    history: &RunHistory,
    until: Option<Instant>,
) -> Result<Swept, ExecError> {
    let mut done = Swept::default();
    for outcome in RunOutcome::ALL {
        let old = Old {
            table: RUNS,
            at: "finished_at",
            outcome: Some(outcome),
            queue,
        };
        let swept = purge(pool, &old, cutoff_of(history.keeps(outcome)), until).await?;
        done.deleted += swept.deleted;
        done.more |= swept.more;
    }
    Ok(done)
}

impl Retention {
    /// The queue's own mode; the claim and the endings read it.
    pub(super) fn mode(&self) -> HistoryMode {
        self.runs.map_or(HistoryMode::Never, |h| h.mode)
    }

    pub(super) fn cleans(&self) -> bool {
        self.runs.is_some() || self.dead.is_some()
    }

    /// One clean-up of `queues` on `pool` in `limit`. A failure is logged and
    /// skips nothing else.
    pub(super) async fn sweep(
        &self,
        pool: &Pool,
        shape: &TableShape,
        queues: &[Option<&str>],
        limit: Duration,
    ) -> Clean {
        let until = Instant::now() + limit;
        let mut clean = Clean::Done;
        for queue in queues {
            for what in [What::Runs, What::DeadJobs] {
                // A sweep keeps its own time; this ends a statement that hangs.
                let limit = until.saturating_duration_since(Instant::now()) + SWEEP_STATEMENT;
                let sweep = self.sweep_queue(pool, shape, *queue, what, until);
                let error = match tokio::time::timeout(limit, sweep).await {
                    Ok(Ok(swept)) => {
                        if swept.deleted > 0 {
                            tracing::info!(
                                target: "rustango::jobs::runs", queue, ?what,
                                deleted = swept.deleted, "deleted old rows"
                            );
                        }
                        if swept.more && clean == Clean::Done {
                            clean = Clean::More;
                        }
                        continue;
                    }
                    Ok(Err(e)) => e.to_string(),
                    Err(_) => "it took too long".to_owned(),
                };
                clean = Clean::Failed;
                tracing::warn!(
                    target: "rustango::jobs::runs", queue, ?what, error,
                    "cleaning up old job rows failed; the next sweep tries again"
                );
            }
        }
        clean
    }

    async fn sweep_queue(
        &self,
        pool: &Pool,
        shape: &TableShape,
        queue: Option<&str>,
        what: What,
        until: Instant,
    ) -> Result<Swept, JobError> {
        let filter = |columns: Columns| {
            QueueFilter::of(queue, columns).map_err(|e| JobError::Queue(e.to_owned()))
        };
        let swept = match (what, &self.runs, self.dead) {
            (What::Runs, Some(history), _) => {
                let columns = shape.get(pool).await?;
                if !(columns.started_at && shape.has_runs(pool).await) {
                    if !runs_here(pool).await.map_err(JobError::Store)? {
                        return Ok(Swept::default());
                    }
                    // Migrated while this process runs: record from now on.
                    if super::pg::has_start(pool).await? {
                        shape.forget();
                    }
                }
                purge_history(pool, filter(columns)?, history, Some(until)).await
            }
            (What::DeadJobs, _, Some(keep)) => {
                let columns = shape.get(pool).await?;
                purge_dead(pool, filter(columns.of_dead())?, keep, Some(until)).await
            }
            (What::Runs, None, _) | (What::DeadJobs, _, None) => return Ok(Swept::default()),
        };
        swept.map_err(JobError::Store)
    }
}

/// The two tables a clean-up looks after.
#[derive(Clone, Copy, Debug)]
enum What {
    Runs,
    DeadJobs,
}

/// The most time a clean-up waits for one statement.
const SWEEP_STATEMENT: Duration = Duration::from_secs(5);

/// A single-database queue's clean-up timer.
pub(super) async fn clean_loop(
    pool: Pool,
    retention: Retention,
    shape: TableShape,
    queue: Option<std::sync::Arc<str>>,
    mut stop: super::StopSignal,
) {
    let pace = retention.pace;
    let mut turns = Turns::default();
    let mut wait = super::pg::jitter(pace.first);
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = stop.wait() => return,
        }
        let clean = retention
            .sweep(&pool, &shape, &[queue.as_deref()], pace.limit)
            .await;
        wait = super::pg::jitter(turns.after(clean, &pace));
    }
}
