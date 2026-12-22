//! Reading the run history: a page of runs, a summary per type, the newest
//! run of a job.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::pg::own_table;
use super::runs::{RunOutcome, RunRow, RUNS};
use super::{JobError, JobId};
use crate::core::aggregates::{count_all, max, sum};
use crate::core::{
    AggregateQuery, Assignment, DistinctMode, Filter, Model as _, Op, OrderClause, SelectQuery,
    SqlValue, UpdateQuery, WhereExpr,
};
use crate::sql::{ExecError, Pool};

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

    /// Its condition; `None` when nothing matches.
    fn condition(&self) -> Option<WhereExpr> {
        let mut and = Vec::new();
        if let Some(before) = self.before {
            and.push(is("id", Op::Lt, SqlValue::I64(before)));
        }
        if let Some(jobs) = &self.jobs {
            let one = |id: &JobId| {
                let (row, created) = id.row_key()?;
                let row = is("job_id", Op::Eq, SqlValue::I64(row));
                Some(match created {
                    Some(at) => WhereExpr::And(vec![
                        row,
                        is("job_created_at", Op::Eq, SqlValue::DateTime(at)),
                    ]),
                    None => row,
                })
            };
            let any: Vec<WhereExpr> = jobs.iter().filter_map(one).collect();
            if any.is_empty() {
                return None;
            }
            and.push(WhereExpr::Or(any));
        }
        if let Some(name) = &self.name {
            and.push(is("name", Op::Eq, SqlValue::String(name.clone())));
        }
        match self.outcome {
            Some(outcome) => and.push(ended(outcome)),
            // Names the index of the times.
            None if self.since.is_some() => and.push(any_outcome()),
            None => {}
        }
        if let Some(since) = self.since {
            and.push(is("finished_at", Op::Gte, SqlValue::DateTime(since)));
        }
        if let Some(until) = self.until {
            and.push(is("finished_at", Op::Lt, SqlValue::DateTime(until)));
        }
        Some(WhereExpr::And(and))
    }
}

fn is(column: &'static str, op: Op, value: SqlValue) -> WhereExpr {
    Filter::new(column, op, value).into()
}

fn ended(outcome: RunOutcome) -> WhereExpr {
    is(
        "outcome",
        Op::Eq,
        SqlValue::String(outcome.as_str().to_owned()),
    )
}

/// Every outcome, spelled out so a time range can use `(outcome, finished_at)`.
/// Not `Op::In`: MySQL gets that list as one JSON value and leaves the index.
fn any_outcome() -> WhereExpr {
    WhereExpr::Or(RunOutcome::ALL.map(ended).to_vec())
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

fn micros(us: i64) -> Duration {
    Duration::from_micros(u64::try_from(us).unwrap_or(0))
}

/// `None` for an outcome a later release wrote.
fn run_of(row: RunRow) -> Option<JobRun> {
    Some(JobRun {
        id: row.id.into_inner()?,
        job: JobId::of_row(row.job_id, row.job_created_at),
        attempt: u32::try_from(row.attempt).unwrap_or(0),
        name: row.name,
        queue: row.queue_name,
        source: row.source,
        outcome: RunOutcome::from_name(&row.outcome)?,
        due_at: row.due_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
        duration: micros(row.duration_us),
        error: row.error,
        worker: row.worker,
    })
}

/// The runs `matching`, newest first.
fn newest(matching: WhereExpr) -> SelectQuery {
    let mut read = SelectQuery::new(RunRow::SCHEMA).where_clause(matching);
    read.order_by = vec![OrderClause::new("id", true).into()];
    read
}

/// The runs with these history ids, newest first.
#[cfg(feature = "admin")]
pub(crate) fn by_ids(ids: &[i64]) -> SelectQuery {
    let ids = ids.iter().copied().map(SqlValue::I64).collect();
    newest(is("id", Op::In, SqlValue::List(ids)))
}

pub(crate) fn runs_of_rows(rows: Vec<RunRow>) -> Vec<JobRun> {
    rows.into_iter().filter_map(run_of).collect()
}

/// [`DatabaseJobQueue::runs`], on a table known to be there.
///
/// [`DatabaseJobQueue::runs`]: super::DatabaseJobQueue::runs
pub(crate) async fn page(pool: &Pool, filter: &RunFilter) -> Result<RunPage, ExecError> {
    let Some(condition) = filter.condition() else {
        return Ok(RunPage::default());
    };
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let mut read = newest(condition);
    read.limit = i64::try_from(limit + 1).ok();
    let mut rows: Vec<RunRow> = crate::sql::select_rows_pool(&read, pool).await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows
        .last()
        .filter(|_| more)
        .and_then(|r| r.id.get().copied());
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
        let keys: Vec<SqlValue> = batch
            .iter()
            .filter_map(|id| Some(SqlValue::I64(id.row_key()?.0)))
            .collect();
        if keys.is_empty() {
            continue;
        }
        let rows = crate::sql::select_rows_pool(&last_per_job(keys), pool).await?;
        for run in runs_of_rows(rows) {
            // A recreated job table reuses row ids; the time tells them apart.
            if let Some(id) = batch.iter().find(|id| run.job == ***id) {
                found.insert((*id).clone(), run);
            }
        }
    }
    Ok(found)
}

/// The newest run of each job with one of these row ids.
fn last_per_job(keys: Vec<SqlValue>) -> SelectQuery {
    let mut last =
        SelectQuery::new(RunRow::SCHEMA).where_clause(is("job_id", Op::In, SqlValue::List(keys)));
    last.distinct = Some(DistinctMode::On(vec!["job_id", "job_created_at"]));
    last.order_by = [("job_id", false), ("job_created_at", false), ("id", true)]
        .map(|(column, desc)| OrderClause::new(column, desc).into())
        .to_vec();
    last
}

pub(crate) type SummaryCells = (String, i64, i64, i64, i64, DateTime<Utc>);

/// The summary per type of the runs `of`, by name.
pub(crate) fn summary_query(of: SelectQuery) -> AggregateQuery {
    let cells = vec![
        (
            "ok".into(),
            count_all().filter(ended(RunOutcome::Ok)).build(),
        ),
        ("runs".into(), count_all().build()),
        ("total_us".into(), sum(RunRow::duration_us).build()),
        ("longest_us".into(), max(RunRow::duration_us).build()),
        ("last_run".into(), max(RunRow::finished_at).build()),
    ];
    let mut query = AggregateQuery::over_select(of, cells);
    query.group_by = vec!["name"];
    query.order_by = vec![OrderClause::new("name", false).into()];
    query
}

/// The newest `n` runs, with what [`summary_query`] reads of them.
#[cfg(feature = "admin")]
pub(crate) fn latest(n: usize) -> SelectQuery {
    let mut latest = newest(WhereExpr::And(Vec::new())).projection(vec![
        "name",
        "outcome",
        "duration_us",
        "finished_at",
    ]);
    latest.limit = i64::try_from(n).ok();
    latest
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
    let recent = WhereExpr::And(vec![
        any_outcome(),
        is("finished_at", Op::Gte, SqlValue::DateTime(since)),
    ]);
    let of = SelectQuery::new(RunRow::SCHEMA).where_clause(recent);
    let rows: Vec<SummaryCells> = crate::sql::fetch_aggregate_pool(&summary_query(of), pool)
        .await
        .map_err(JobError::Store)?;
    Ok(rows.into_iter().map(summary_of).collect())
}

/// Blanks the errors of the runs of the job `(row id, enqueue time)`.
pub(crate) fn forget((row, created): (i64, Option<DateTime<Utc>>)) -> UpdateQuery {
    let queued = match created {
        Some(at) => is("job_created_at", Op::Eq, SqlValue::DateTime(at)),
        None => is("job_created_at", Op::IsNull, SqlValue::Bool(true)),
    };
    UpdateQuery::new(
        RunRow::SCHEMA,
        vec![Assignment::new("error", SqlValue::Null)],
        WhereExpr::And(vec![
            is("job_id", Op::Eq, SqlValue::I64(row)),
            queued,
            is("error", Op::IsNull, SqlValue::Bool(false)),
        ]),
    )
}

#[cfg(all(
    test,
    feature = "testkit",
    any(feature = "postgres", feature = "mysql")
))]
mod tests {
    use super::*;
    use crate::testkit::matrix::Backend;

    async fn plan(read: &SelectQuery, pool: &Pool) -> String {
        crate::sql::explain_pool(read, crate::sql::ExplainOptions::default(), pool)
            .await
            .expect("plan")
    }

    /// Whether a plan reads `index`; MariaDB's also lists those it could use.
    fn reads(plan: &str, index: &str) -> bool {
        if plan.contains(r#""possible_keys""#) {
            return plan.contains(&format!(r#""key": "{index}""#));
        }
        plan.contains(index)
    }

    /// A time range and the last run of a job read their index, not the table.
    #[tokio::test]
    async fn the_history_is_read_by_index() {
        for backend in [Backend::Postgres, Backend::MySql] {
            let Some(pool) = backend.pool().await else {
                continue;
            };
            crate::testkit::matrix::drop_table(&pool, RUNS).await;
            super::super::runs::ensure_runs_table(&pool).await.unwrap();
            let start = DateTime::from_timestamp(1_766_000_000, 0).unwrap();
            let at = |n: i64| SqlValue::DateTime(start + chrono::Duration::seconds(n));
            for batch in 0..10_i64 {
                let rows = (batch * 500..(batch + 1) * 500).map(|n| {
                    vec![
                        SqlValue::I64(n / 2),
                        at(n / 2),
                        SqlValue::I32(1),
                        SqlValue::String("t".into()),
                        SqlValue::String(RunOutcome::ALL[usize::from(n % 9 == 0)].as_str().into()),
                        at(n),
                        at(n),
                        SqlValue::I64(1),
                        SqlValue::String("w".into()),
                    ]
                });
                let columns = vec![
                    "job_id",
                    "job_created_at",
                    "attempt",
                    "name",
                    "outcome",
                    "started_at",
                    "finished_at",
                    "duration_us",
                    "worker",
                ];
                let rows =
                    crate::core::BulkInsertQuery::new(RunRow::SCHEMA, columns, rows.collect());
                crate::sql::bulk_insert_pool(&rows, &pool).await.unwrap();
            }
            let analyze = match backend {
                Backend::Postgres => "ANALYZE rustango_job_runs",
                _ => "ANALYZE TABLE rustango_job_runs",
            };
            crate::sql::raw_execute_pool(analyze, Vec::new(), &pool)
                .await
                .unwrap();

            let since = RunFilter::new().since(start + chrono::Duration::seconds(4_950));
            let recent = SelectQuery::new(RunRow::SCHEMA).where_clause(since.condition().unwrap());
            let got = plan(&recent, &pool).await;
            assert!(reads(&got, "rustango_job_runs_done_idx"), "{got}");
            // The times bound the read too, not the outcome alone.
            let ranged = match backend {
                Backend::Postgres => got.contains("Index Cond: ") && !got.contains("Filter: "),
                _ => got.contains("Index range scan") || got.contains(r#""access_type": "range""#),
            };
            assert!(ranged, "{got}");
            let last = last_per_job(vec![SqlValue::I64(7), SqlValue::I64(9)]);
            let got = plan(&last, &pool).await;
            assert!(reads(&got, "rustango_job_runs_job_idx"), "{got}");
        }
    }
}
