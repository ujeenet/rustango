//! Reading the run history: a page of runs, a summary per type, the newest
//! run of a job. Raw SQL like the rest of `jobs/`.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::pg::{id_marks, own_table};
use super::runs::{Change, RunOutcome, RUNS};
use super::{JobError, JobId};
use crate::core::{FieldType, SqlValue};
use crate::sql::{Dialect, ExecError, Pool};

/// Runs on a page when the filter does not say.
const DEFAULT_LIMIT: usize = 50;
/// The most runs of one page.
pub(crate) const MAX_LIMIT: usize = 500;

/// One run of a job that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct JobRun {
    /// Its row in the history; higher is newer.
    pub id: i64,
    /// The job; a job that was tried three times has three runs.
    pub job: JobId,
    /// Which try it was, from 1.
    pub attempt: u32,
    /// The job type: its `NAME`.
    pub name: String,
    /// The named queue; `None` for the default one.
    pub queue: Option<String>,
    /// Who queued it, as in the audit log.
    pub source: Option<String>,
    /// How it ended.
    pub outcome: RunOutcome,
    /// When it could start at the earliest.
    pub due_at: Option<DateTime<Utc>>,
    /// When a worker took it, by the database's clock.
    pub started_at: DateTime<Utc>,
    /// When it came back; for a lost run, when its worker was last seen.
    pub finished_at: DateTime<Utc>,
    /// How long the job's own code worked.
    pub duration: Duration,
    /// Why it did not end well, cut at 4 KB.
    pub error: Option<String>,
    /// The worker that ran it.
    pub worker: String,
}

impl JobRun {
    /// How long it waited for a worker. Two clocks can be involved, so a
    /// negative wait counts as none.
    #[must_use]
    pub fn waited(&self) -> Option<Duration> {
        let wait = self.started_at - self.due_at?;
        Some(wait.to_std().unwrap_or_default())
    }
}

/// Which runs [`DatabaseJobQueue::runs`] returns; every condition must hold.
///
/// Runs are found from the newest on. On a big history name a job, or an
/// outcome with a time: a rare type alone reads far back.
///
/// ```
/// use rustango::jobs::{RunFilter, RunOutcome};
///
/// let filter = RunFilter::new()
///     .job_type("send_invoice")
///     .outcome(RunOutcome::Failed)
///     .since(chrono::Utc::now() - chrono::Duration::days(1));
/// ```
///
/// [`DatabaseJobQueue::runs`]: super::DatabaseJobQueue::runs
#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    name: Option<String>,
    outcome: Option<RunOutcome>,
    /// `None`: any job. Ids no database queue gave out match nothing.
    jobs: Option<Vec<JobId>>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    before: Option<i64>,
    limit: Option<usize>,
}

impl RunFilter {
    /// Every run.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs of this job type (its `NAME`).
    #[must_use]
    pub fn job_type(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Runs that ended this way.
    #[must_use]
    pub fn outcome(mut self, outcome: RunOutcome) -> Self {
        self.outcome = Some(outcome);
        self
    }

    /// Runs of this job; call it again for one more job.
    #[must_use]
    pub fn job(mut self, id: &JobId) -> Self {
        self.jobs.get_or_insert_default().push(id.clone());
        self
    }

    /// Runs that finished at `at` or later.
    #[must_use]
    pub fn since(mut self, at: DateTime<Utc>) -> Self {
        self.since = Some(at);
        self
    }

    /// Runs that finished before `at`.
    #[must_use]
    pub fn until(mut self, at: DateTime<Utc>) -> Self {
        self.until = Some(at);
        self
    }

    /// The page after one that ended with [`RunPage::next`].
    #[must_use]
    pub fn before(mut self, next: i64) -> Self {
        self.before = Some(next);
        self
    }

    /// Runs per page: 50 by default, 500 at most.
    #[must_use]
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Its condition, bound from placeholder 1 on; `None` when nothing matches.
    fn condition(&self, d: &dyn Dialect) -> Option<(String, Vec<SqlValue>)> {
        let mut binds = Vec::new();
        let mut and = Vec::new();
        let mut bind = |value: SqlValue| {
            binds.push(value);
            d.placeholder(binds.len())
        };
        if let Some(before) = self.before {
            and.push(format!("id < {}", bind(SqlValue::I64(before))));
        }
        if let Some(jobs) = &self.jobs {
            let one = |id: &JobId| {
                let (row, created) = id.row_key()?;
                let row = format!("job_id = {}", bind(SqlValue::I64(row)));
                Some(match created {
                    Some(at) => {
                        let at = bind(SqlValue::DateTime(at));
                        format!("({row} AND job_created_at = {at})")
                    }
                    None => row,
                })
            };
            let any: Vec<String> = jobs.iter().filter_map(one).collect();
            if any.is_empty() {
                return None;
            }
            and.push(format!("({})", any.join(" OR ")));
        }
        if let Some(name) = &self.name {
            and.push(format!("name = {}", bind(SqlValue::String(name.clone()))));
        }
        match self.outcome {
            Some(outcome) => and.push(format!("outcome = '{}'", outcome.as_str())),
            // Names the index of the times.
            None if self.since.is_some() => and.push(any_outcome()),
            None => {}
        }
        if let Some(since) = self.since {
            let at = bind(SqlValue::DateTime(since));
            and.push(format!("finished_at >= {at}"));
        }
        if let Some(until) = self.until {
            let at = bind(SqlValue::DateTime(until));
            and.push(format!("finished_at < {at}"));
        }
        let sql = if and.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", and.join(" AND "))
        };
        Some((sql, binds))
    }
}

/// Every outcome, spelled out so a time range can use `(outcome, finished_at)`.
fn any_outcome() -> String {
    let names = RunOutcome::ALL.map(|o| format!("'{}'", o.as_str()));
    format!("outcome IN ({})", names.join(", "))
}

/// A page of runs, newest first.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct RunPage {
    /// The runs of this page.
    pub runs: Vec<JobRun>,
    /// Pass it to [`RunFilter::before`] for the next page; `None` on the last.
    pub next: Option<i64>,
}

/// What one job type did in a period.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RunSummary {
    /// The job type: its `NAME`.
    pub name: String,
    /// Runs that ended well.
    pub ok: u64,
    /// The others: tried again, failed for good, or lost with their worker.
    pub failed: u64,
    /// The average execution time of all of them.
    pub average: Duration,
    /// The longest one.
    pub longest: Duration,
    /// When the last one finished.
    pub last_run: DateTime<Utc>,
}

type RunCells = (
    i64,
    i64,
    Option<DateTime<Utc>>,
    i32,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<DateTime<Utc>>,
    DateTime<Utc>,
    DateTime<Utc>,
    i64,
    Option<String>,
    String,
);

const RUN_COLUMNS: &str = "id, job_id, job_created_at, attempt, name, queue_name, source, \
                           outcome, due_at, started_at, finished_at, duration_us, error, worker";

fn micros(us: i64) -> Duration {
    Duration::from_micros(u64::try_from(us).unwrap_or(0))
}

/// `None` for an outcome a later release wrote.
fn run_of(cells: RunCells) -> Option<JobRun> {
    let (id, row, created, attempt, name, queue, source, outcome, due_at, started_at, ..) = cells;
    let (finished_at, us, error, worker) = (cells.10, cells.11, cells.12, cells.13);
    Some(JobRun {
        id,
        job: JobId::of_row(row, created),
        attempt: u32::try_from(attempt).unwrap_or(0),
        name,
        queue,
        source,
        outcome: RunOutcome::from_name(&outcome)?,
        due_at,
        started_at,
        finished_at,
        duration: micros(us),
        error,
        worker,
    })
}

/// The read of the runs with these history ids, newest first, with its binds;
/// `select` as the caller starts its statements.
#[cfg(feature = "admin")]
pub(crate) fn by_id_sql(d: &dyn Dialect, select: &str, ids: &[i64]) -> (String, Vec<SqlValue>) {
    let marks = id_marks(d, ids.len());
    (
        format!("{select} {RUN_COLUMNS} FROM {RUNS} WHERE id IN ({marks}) ORDER BY id DESC"),
        ids.iter().copied().map(SqlValue::I64).collect(),
    )
}

pub(crate) fn runs_of_rows(rows: Vec<RunCells>) -> Vec<JobRun> {
    rows.into_iter().filter_map(run_of).collect()
}

/// [`DatabaseJobQueue::runs`], on a table known to be there.
///
/// [`DatabaseJobQueue::runs`]: super::DatabaseJobQueue::runs
pub(crate) async fn page(pool: &Pool, filter: &RunFilter) -> Result<RunPage, ExecError> {
    let Some((condition, binds)) = filter.condition(pool.dialect()) else {
        return Ok(RunPage::default());
    };
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM {RUNS}{condition} ORDER BY id DESC LIMIT {}",
        limit + 1
    );
    let mut rows: Vec<RunCells> = crate::sql::raw_query_pool(&sql, binds, pool).await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows.last().filter(|_| more).map(|r| r.0);
    Ok(RunPage {
        runs: runs_of_rows(rows),
        next,
    })
}

/// [`DatabaseJobQueue::last_runs`], on a table known to be there.
///
/// [`DatabaseJobQueue::last_runs`]: super::DatabaseJobQueue::last_runs
pub(super) async fn last_of(
    pool: &Pool,
    ids: &[&JobId],
) -> Result<HashMap<JobId, JobRun>, ExecError> {
    let mut found = HashMap::new();
    for batch in ids.chunks(MAX_LIMIT) {
        let keys: Vec<i64> = batch
            .iter()
            .filter_map(|id| Some(id.row_key()?.0))
            .collect();
        if keys.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM {RUNS} WHERE id IN (SELECT MAX(id) FROM {RUNS} \
             WHERE job_id IN ({}) GROUP BY job_id, job_created_at)",
            id_marks(pool.dialect(), keys.len())
        );
        let binds = keys.into_iter().map(SqlValue::I64).collect();
        let rows: Vec<RunCells> = crate::sql::raw_query_pool(&sql, binds, pool).await?;
        for run in runs_of_rows(rows) {
            // A recreated job table reuses row ids; the time tells them apart.
            if let Some(id) = batch.iter().find(|id| run.job == ***id) {
                found.insert((*id).clone(), run);
            }
        }
    }
    Ok(found)
}

pub(crate) type SummaryCells = (String, i64, i64, i64, i64, DateTime<Utc>);

/// The summary per type of the runs in `from`, by name.
pub(crate) fn summary_sql(d: &dyn Dialect, select: &str, from: &str) -> String {
    format!(
        "{select} name, COUNT(CASE WHEN outcome = 'ok' THEN 1 END), COUNT(*), \
         CAST(SUM(duration_us) AS {int}), MAX(duration_us), MAX(finished_at) \
         FROM {from} GROUP BY name ORDER BY name",
        int = d.cast_type(FieldType::I64).unwrap_or("BIGINT"),
    )
}

pub(crate) fn summary_of((name, ok, all, sum, longest, last_run): SummaryCells) -> RunSummary {
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    RunSummary {
        name,
        ok: count(ok),
        failed: count(all - ok),
        average: micros(sum / all.max(1)),
        longest: micros(longest),
        last_run,
    }
}

/// [`DatabaseJobQueue::run_summary`].
///
/// [`DatabaseJobQueue::run_summary`]: super::DatabaseJobQueue::run_summary
pub(super) async fn summary(
    pool: &Pool,
    since: DateTime<Utc>,
) -> Result<Vec<RunSummary>, JobError> {
    own_table(pool, RUNS).await?;
    let d = pool.dialect();
    let from = format!(
        "{RUNS} WHERE {} AND finished_at >= {}",
        any_outcome(),
        d.placeholder(1)
    );
    let sql = summary_sql(d, "SELECT", &from);
    let rows: Vec<SummaryCells> =
        crate::sql::raw_query_pool(&sql, vec![SqlValue::DateTime(since)], pool)
            .await
            .map_err(JobError::Store)?;
    Ok(rows.into_iter().map(summary_of).collect())
}

/// Blanks the errors of the runs of the job `(row id, enqueue time)`.
pub(crate) fn forget(d: &dyn Dialect, (row, created): (i64, Option<DateTime<Utc>>)) -> Change {
    let mut binds = vec![SqlValue::I64(row)];
    let at = match created {
        Some(at) => {
            binds.push(SqlValue::DateTime(at));
            format!("= {}", d.placeholder(2))
        }
        None => "IS NULL".to_owned(),
    };
    Change {
        sql: format!(
            "UPDATE {RUNS} SET error = NULL WHERE job_id = {} AND job_created_at {at} \
             AND error IS NOT NULL",
            d.placeholder(1)
        ),
        binds,
    }
}
