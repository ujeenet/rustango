//! The run history of a database queue: one row in `rustango_job_runs` per
//! ended run, written together with the change of the job's own row.
//!
//! It never changes a job's fate: when the history part of a write fails,
//! the job's part runs again alone, at once.
//!
//! The table is a model; only the job's own change comes in as SQL, as the
//! job tables have no model.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::pg::{live_column_types, local_now, Columns, QueueFilter, TableShape};
use super::{HistoryMode, JobError};
use crate::core::{
    Column as _, DeleteQuery, FieldSchema, FieldType, Filter, InsertQuery, Model as _, ModelSchema,
    Op, OrderClause, SelectQuery, SqlValue, WhereExpr,
};
use crate::sql::{Auto, Cancel, CounterPool as _, DialectKind, ExecError, Pool};
use crate::Model;

/// The history's table.
pub(crate) const RUNS: &str = RunRow::SCHEMA.table;

/// The most of an error the history keeps; the full text stays with the job.
const ERROR_MAX_BYTES: usize = 4096;
/// Characters of the source and the worker id: MySQL's column widths.
const SOURCE_MAX_CHARS: usize = 200;
const TEXT_MAX_CHARS: usize = 255;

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

/// One row of the history. Indexed by outcome and end for the clean-up and
/// the summary, by job for its page.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_job_runs",
    app = "jobs",
    access = "never",
    managed = false,
    index("outcome, finished_at", name = "rustango_job_runs_done_idx"),
    index("job_id", name = "rustango_job_runs_job_idx")
)]
pub struct RunRow {
    #[rustango(primary_key)]
    pub(super) id: Auto<i64>,
    #[rustango(verbose_name = "Job", help_text = "The job's row id.")]
    pub(super) job_id: i64,
    #[rustango(
        verbose_name = "Job created at",
        help_text = "When the job was queued."
    )]
    pub(super) job_created_at: Option<DateTime<Utc>>,
    #[rustango(verbose_name = "Attempt", help_text = "Which try it was, from 1.")]
    pub(super) attempt: i32,
    #[rustango(max_length = 255)]
    #[rustango(verbose_name = "Name", help_text = "The job type.")]
    pub(super) name: String,
    #[rustango(max_length = 255)]
    #[rustango(
        verbose_name = "Queue",
        help_text = "The named queue; empty for the default."
    )]
    pub(super) queue_name: Option<String>,
    #[rustango(max_length = 200)]
    #[rustango(verbose_name = "Source", help_text = "Who queued the job.")]
    pub(super) source: Option<String>,
    #[rustango(max_length = 16)]
    #[rustango(
        verbose_name = "Outcome",
        help_text = "`ok`, `retry`, `failed` or `lost`."
    )]
    pub(super) outcome: String,
    #[rustango(
        verbose_name = "Due at",
        help_text = "The earliest time it could start."
    )]
    pub(super) due_at: Option<DateTime<Utc>>,
    #[rustango(verbose_name = "Started at", help_text = "When a worker took it.")]
    pub(super) started_at: DateTime<Utc>,
    #[rustango(verbose_name = "Finished at", help_text = "When it came back.")]
    pub(super) finished_at: DateTime<Utc>,
    #[rustango(
        verbose_name = "Duration",
        help_text = "Microseconds the job's code worked."
    )]
    pub(super) duration_us: i64,
    #[rustango(
        verbose_name = "Error",
        help_text = "Why it did not end well, cut at 4 KB."
    )]
    pub(super) error: Option<String>,
    #[rustango(max_length = 255)]
    #[rustango(verbose_name = "Worker", help_text = "The worker that ran it.")]
    pub(super) worker: String,
}

/// The table as [`ensure_runs_table`] creates it. Names compare by case on
/// MySQL too, as handlers are looked up.
fn bootstrap_snapshot() -> crate::migrate::SchemaSnapshot {
    crate::migrate::SchemaSnapshot::from_models_forced(&[RunRow::SCHEMA])
        .case_sensitive(RUNS, &["name", "queue_name", "source", "outcome"])
}

/// `rustango_job_runs` and its indexes.
pub(super) async fn ensure_runs_table(pool: &Pool) -> Result<(), ExecError> {
    Ok(crate::migrate::apply_idempotent(pool, &bootstrap_snapshot()).await?)
}

// Made with the other job tables, so switching the history on needs no migration.
inventory::submit! {
    crate::migrate::ensure::BootstrapTable {
        table: RUNS,
        holder: crate::migrate::ensure::BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_runs_table(pool)),
        ddl: |d| crate::migrate::ensure::idempotent_ddl(&bootstrap_snapshot(), d),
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
    /// The insert of its row.
    fn insert(&self) -> InsertQuery {
        let run = &self.run;
        let at = |t: DateTime<Utc>| SqlValue::DateTime(t);
        let text = |s: &str, max| SqlValue::String(clip_chars(s, max));
        let or_null = |v: Option<SqlValue>| v.unwrap_or(SqlValue::Null);
        let took = i64::try_from(self.took.as_micros()).unwrap_or(i64::MAX);
        let queue = run.queue.as_deref().map(|q| text(q, TEXT_MAX_CHARS));
        let source = run.source.as_deref().map(|s| text(s, SOURCE_MAX_CHARS));
        let (columns, values) = [
            ("job_id", SqlValue::I64(run.job_id)),
            ("job_created_at", or_null(run.job_created_at.map(at))),
            ("attempt", SqlValue::I32(run.attempt)),
            ("name", text(&run.name, TEXT_MAX_CHARS)),
            ("queue_name", or_null(queue)),
            ("source", or_null(source)),
            (
                "outcome",
                SqlValue::String(self.outcome.as_str().to_owned()),
            ),
            ("due_at", or_null(run.due_at.map(at))),
            ("started_at", at(run.started_at)),
            ("finished_at", at(self.finished_at)),
            ("duration_us", SqlValue::I64(took)),
            ("error", or_null(self.error.clone().map(SqlValue::String))),
            ("worker", text(&run.worker, TEXT_MAX_CHARS)),
        ]
        .into_iter()
        .unzip();
        InsertQuery::new(RunRow::SCHEMA, columns, values)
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
        [one] if d.supports_dml_in_cte() && !crate::sql::in_atomic(pool) => {
            // The server may run it after this client gave up: the attempt
            // keeps it off a later run of the same job on the same worker.
            let gate = format!("{} AND attempt = {}", one.sql, row.run.attempt);
            let write =
                crate::sql::compile_insert_if_changed(d, (&gate, one.binds.clone()), row.insert())
                    .map_err(|e| Failed::History {
                        blocked: false,
                        error: e.to_string(),
                    })?;
            // Not on the history's time. Dropped part way, it is discarded.
            let mut conn = pool.acquire().await.map_err(Failed::Job)?;
            let (sql, binds) = write.into_parts();
            let write = crate::sql::write_on(&mut conn, &sql, binds);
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
    let on_postgres = pool.dialect().kind() == DialectKind::Postgres;
    let change = change.to_vec();
    let insert = row.map(|row| {
        let insert = row.insert();
        if on_postgres {
            insert // the table's lock, taken first, bounds the wait
        } else {
            insert.table_lock_wait(HISTORY_LIMIT)
        }
    });
    /// Another worker took the job between two statements.
    struct Lost;
    let in_history = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let at = std::sync::Arc::clone(&in_history);
    let done = crate::sql::atomic(pool, move |tx| {
        Box::pin(async move {
            let history = |on| at.store(on, std::sync::atomic::Ordering::Relaxed);
            let mut tx = tx.lock().await?;
            // Before the change locks the job's row; the insert then never waits.
            if insert.is_some() && on_postgres {
                history(true);
                crate::sql::lock_for_insert_tx(RunRow::SCHEMA, &mut tx).await?;
                history(false);
            }
            for (n, one) in change.into_iter().enumerate() {
                if crate::sql::raw_execute_tx(&one.sql, one.binds, &mut tx).await? == 0 {
                    // Lost between two statements: roll the first back.
                    return if n == 0 {
                        Ok(false)
                    } else {
                        Err(Cancel::With(Lost))
                    };
                }
            }
            if let Some(insert) = insert {
                history(true);
                crate::sql::insert_tx(&insert, &mut tx).await?;
                history(false);
            }
            Ok(true)
        })
    })
    .await;
    match done {
        Ok(changed) => Ok(changed),
        Err(Cancel::With(Lost)) => Ok(false),
        Err(Cancel::Db(e)) => Err((e, in_history.load(std::sync::atomic::Ordering::Relaxed))),
    }
}

/// Whether `row` is in the history: then the run ended with it, and the
/// change that found no job came second. A read that fails counts as no.
async fn is_written(pool: &Pool, row: &EndedRun) -> bool {
    let run = &row.run;
    let read = RunRow::objects()
        .where_(RunRow::job_id.eq(run.job_id))
        .where_(RunRow::attempt.eq(run.attempt))
        .where_(RunRow::worker.eq(clip_chars(&run.worker, TEXT_MAX_CHARS)))
        .where_(RunRow::outcome.eq(row.outcome.as_str().to_owned()))
        .where_(RunRow::started_at.eq(run.started_at))
        .count(pool);
    let found = tokio::time::timeout(HISTORY_LIMIT, read).await;
    matches!(found, Ok(Ok(n)) if n > 0)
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
    model: &'static ModelSchema,
    /// The indexed time a row's age counts from.
    at: &'static str,
    outcome: Option<RunOutcome>,
    queue: QueueFilter<'a>,
}

/// What a clean-up reads of `rustango_jobs_failed`, which has no model.
static DEAD_JOBS: ModelSchema = {
    const ID: FieldSchema = {
        let mut id = FieldSchema::new("id", "id", FieldType::I64);
        id.primary_key = true;
        id
    };
    const QUEUE: FieldSchema = {
        let mut queue = FieldSchema::new("queue_name", "queue_name", FieldType::String);
        queue.nullable = true;
        queue
    };
    let mut dead = ModelSchema::new("DeadJob", "rustango_jobs_failed");
    dead.fields = &[
        ID,
        FieldSchema::new("failed_at", "failed_at", FieldType::DateTime),
        QUEUE,
    ];
    dead
};

impl Old<'_> {
    /// The next rows to delete, oldest first, from `from` on.
    fn next(&self, cutoff: DateTime<Utc>, from: Option<DateTime<Utc>>) -> SelectQuery {
        let filter = |column, op, value| WhereExpr::from(Filter::new(column, op, value));
        let mut all = vec![filter(self.at, Op::Lte, SqlValue::DateTime(cutoff))];
        if let Some(outcome) = self.outcome {
            let name = SqlValue::String(outcome.as_str().to_owned());
            all.push(filter("outcome", Op::Eq, name));
        }
        // Not again over rows another queue keeps longer.
        if let Some(from) = from {
            all.push(filter(self.at, Op::Gte, SqlValue::DateTime(from)));
        }
        match self.queue {
            QueueFilter::All => {}
            QueueFilter::Unnamed => {
                all.push(filter("queue_name", Op::IsNull, SqlValue::Bool(true)));
            }
            QueueFilter::Named(name) => {
                let name = SqlValue::String(name.to_owned());
                all.push(filter("queue_name", Op::Eq, name));
            }
        }
        let mut next = SelectQuery::new(self.model)
            .where_clause(WhereExpr::And(all))
            .projection(vec!["id", self.at]);
        next.order_by = vec![OrderClause {
            column: self.at,
            desc: false,
        }
        .into()];
        next.limit = Some(BATCH as i64);
        next
    }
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

/// Delete the rows of `model`, a crate's own with an `id` and an index on
/// `at`, that are as old as `cutoff` or older; `true` when `limit` ended it
/// first. For crates that keep records beside the job tables.
///
/// # Errors
/// [`JobError::TableMissing`] when the connection's own schema lacks it.
#[doc(hidden)]
pub async fn delete_older(
    pool: &Pool,
    model: &'static ModelSchema,
    at: &'static str,
    cutoff: DateTime<Utc>,
    limit: Duration,
) -> Result<bool, JobError> {
    super::pg::own_table(pool, model.table).await?;
    let old = Old {
        model,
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
    let mut from: Option<DateTime<Utc>> = None;
    loop {
        let next = old.next(cutoff, from);
        let rows: Vec<(i64, DateTime<Utc>)> = crate::sql::select_rows_pool(&next, pool).await?;
        let Some(last) = rows.last() else {
            return Ok(done);
        };
        from = Some(last.1);
        let mut ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
        // One lock order, so two processes cleaning up at once never deadlock.
        ids.sort_unstable();
        let ids = ids.into_iter().map(SqlValue::I64).collect();
        let delete = DeleteQuery::by_pk_in(old.model, "id", ids);
        done.deleted += crate::sql::delete_pool(&delete, pool).await?;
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
        model: &DEAD_JOBS,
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
            model: RunRow::SCHEMA,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ended() -> EndedRun {
        let at = DateTime::from_timestamp(1_700_000_000, 0).expect("a time");
        let run = OpenRun {
            job_id: 7,
            job_created_at: None,
            attempt: 2,
            name: "n".repeat(300),
            queue: None,
            source: Some("s".repeat(300)),
            due_at: Some(at),
            started_at: at,
            worker: "w".repeat(300),
        };
        run.ended(RunOutcome::Failed, at, Duration::from_micros(5), Some("no"))
    }

    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    fn table(d: &dyn crate::sql::Dialect) -> Vec<String> {
        crate::migrate::ensure::idempotent_ddl(&bootstrap_snapshot(), d).expect("renders")
    }

    /// A text longer than its column is cut, so no row is refused for it.
    #[test]
    fn a_row_always_fits_its_columns() {
        ended().insert().validate().expect("fits");
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_names_compare_by_case_and_can_be_indexed() {
        let ddl = table(&crate::sql::MySql);
        for (column, size) in [
            ("name", 255),
            ("queue_name", 255),
            ("source", 200),
            ("outcome", 16),
        ] {
            let typed = format!(
                "`{column}` {}",
                crate::sql::Dialect::cs_text_type(&crate::sql::MySql, size)
            );
            assert!(ddl[0].contains(&typed), "{typed}: {}", ddl[0]);
        }
        assert_eq!(ddl.len(), 3, "the table and two indexes: {ddl:#?}");
    }

    /// A transaction the database ended is an error, not a job another
    /// worker took.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_aborted_block_is_not_a_lost_job() {
        use crate::sql::{sqlx, TxConn};
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        let pool = Pool::Sqlite(sqlite);
        let p = pool.clone();
        let block: Result<(), ExecError> = crate::sql::atomic(&pool, move |tx| {
            Box::pin(async move {
                let mut guard = tx.lock().await?;
                #[allow(irrefutable_let_patterns)] // SQLite-only builds
                if let TxConn::Sqlite(t) = guard.conn() {
                    // Stands in for SQLite rolling back on its own (a full disk).
                    sqlx::raw_sql("ROLLBACK").execute(&mut **t).await?;
                }
                drop(guard);
                let change = Change {
                    sql: "SELECT 1".into(),
                    binds: Vec::new(),
                };
                let ended = in_one_transaction(&p, &[change], None).await;
                assert!(
                    matches!(ended, Err((ExecError::AtomicAborted, false))),
                    "{ended:?}"
                );
                Ok(())
            })
        })
        .await;
        assert!(matches!(block, Err(ExecError::AtomicAborted)), "{block:?}");
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_stores_text_and_integers() {
        let ddl = table(&crate::sql::Sqlite);
        assert!(!ddl[0].contains("VARCHAR"), "{}", ddl[0]);
    }

    /// The change and its row are one statement, the change's binds first.
    #[cfg(feature = "postgres")]
    #[test]
    fn postgres_ends_a_run_in_one_statement() {
        let change = "DELETE FROM rustango_jobs WHERE id = $1";
        let gate = (change, vec![SqlValue::I64(7)]);
        let insert = ended().insert();
        let columns = insert.columns.len();
        let stmt = crate::sql::compile_insert_if_changed(&crate::sql::Postgres, gate, insert)
            .expect("compiles");
        assert_eq!(stmt.params().len(), columns + 1);
        let sql = &stmt.sql;
        assert!(
            sql.starts_with(
                "WITH \"_rustango_gate\" AS (DELETE FROM rustango_jobs WHERE id = $1 RETURNING 1) \
                 INSERT INTO \"rustango_job_runs\" (\"job_id\", "
            ),
            "{sql}"
        );
        assert!(sql.contains(") SELECT $2, $3::TIMESTAMPTZ, $4, "), "{sql}");
        assert!(sql.ends_with(" FROM \"_rustango_gate\""), "{sql}");
    }
}
