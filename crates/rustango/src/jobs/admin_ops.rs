//! What the admin's Jobs page reads and changes in one database's job tables.
//!
//! The shape of the tables is read on every call, never cached: one tenant
//! admin router serves every tenant.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::pg::{local_now, whole_micros, Carried, CARRIED};
use super::run_list::{self, JobRun, RunFilter, RunSummary};
use super::runs::{RunOutcome, RunRow};
use super::tables::{
    self, as_text, carried_columns, exactly, filter, is, is_null, matching, not_null, null_of,
    order, FAILED, JOBS,
};
use super::JobId;
use crate::core::{
    case, funcs, DeleteQuery, Expr, FieldType, LockMode, Model as _, ModelSchema, Op, OrderItem,
    RowChange, SelectQuery, SqlValue, WhereExpr, F,
};
use crate::sql::{Cancel, DialectKind, ExecError, Pool, PoolTx};

/// The live table: waiting and running jobs.
pub(crate) const LIVE: &str = JOBS.table;
/// The dead table.
pub(crate) const DEAD: &str = FAILED.table;

/// Rows on one page.
pub(crate) const PAGE_SIZE: usize = 50;
/// Rows a filtered page reads in index order before it filters.
pub(crate) const WINDOW: usize = 2_000;
/// Characters of an error the list shows.
const ERROR_PREVIEW: usize = 200;
/// The newest runs the history's summary counts.
pub(crate) const SUMMARY_RUNS: usize = 10_000;
/// The most of a plain payload the detail page shows.
pub(crate) const PAYLOAD_SHOWN: usize = 64 * 1024;
/// A list statement's time limit, so a bad plan cannot hold up workers.
const LIST_TIME_LIMIT: Duration = Duration::from_secs(5);

/// A codename of the Jobs page, under the table `rustango_jobs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobsPerm {
    /// The list and detail pages, errors and sizes.
    View,
    /// A plain payload on the detail page.
    ViewPayload,
    /// Retry a dead job, cancel a waiting one.
    Manage,
    /// Delete a dead job, or a live one out of attempts.
    Delete,
}

impl JobsPerm {
    /// Seeded per tenant and listed for staff roles.
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(dead_code)
    )]
    pub(crate) const ALL: [Self; 4] = [Self::View, Self::ViewPayload, Self::Manage, Self::Delete];

    /// The action part of `rustango_jobs.<action>`.
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::ViewPayload => "view_payload",
            Self::Manage => "manage",
            Self::Delete => "delete",
        }
    }

    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(dead_code)
    )]
    pub(crate) fn codename(self) -> String {
        format!("{LIVE}.{}", self.action())
    }

    /// The name `rustango_permissions` lists it under.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::View => "Can view background jobs",
            Self::ViewPayload => "Can view background job payloads",
            Self::Manage => "Can retry and cancel background jobs",
            Self::Delete => "Can delete background jobs",
        }
    }

    /// Changes rows, so a read-only admin never allows it.
    pub(crate) fn writes(self) -> bool {
        matches!(self, Self::Manage | Self::Delete)
    }

    /// Admin staff may hold it; like audit cleanup, the rest stay with superusers.
    pub(crate) fn staff_may(self) -> bool {
        matches!(self, Self::View | Self::Manage)
    }
}

/// Job types the page may not cancel or delete, such as a scheduler's own
/// clock. Retry stays allowed.
///
/// ```
/// rustango::inventory::submit! { rustango::jobs::ProtectedJob::new("app:clock") }
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub struct ProtectedJob(&'static str);

impl ProtectedJob {
    /// Protect the job type named `name` (its `Job::NAME`).
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }
}

inventory::collect!(ProtectedJob);

/// Whether the page may not cancel or delete jobs of type `name`.
pub(crate) fn is_protected(name: &str) -> bool {
    inventory::iter::<ProtectedJob>
        .into_iter()
        .any(|p| p.0 == name)
}

/// The columns of the job tables in this database.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    live: HashMap<String, String>,
    dead: HashMap<String, String>,
    /// `rustango_job_runs` is there.
    pub(crate) runs: bool,
}

impl Shape {
    /// `None` when the connection's own schema lacks one of the two queue
    /// tables: one catalog read when the first is missing. Never another
    /// schema's tables.
    pub(crate) async fn read(pool: &Pool) -> Result<Option<Self>, ExecError> {
        let live = crate::sql::column_types(pool, LIVE).await?;
        if live.is_empty() {
            return Ok(None);
        }
        let dead = crate::sql::column_types(pool, DEAD).await?;
        if dead.is_empty() {
            return Ok(None);
        }
        let runs = super::runs::runs_here(pool).await?;
        Ok(Some(Self { live, dead, runs }))
    }

    fn has(&self, view: JobsView, col: &str) -> bool {
        match view {
            JobsView::Dead => self.dead.contains_key(col),
            JobsView::Waiting | JobsView::Running => self.live.contains_key(col),
            // Made whole in one release.
            JobsView::History => true,
        }
    }

    /// The views this database has a table for.
    fn views(&self) -> impl Iterator<Item = JobsView> + '_ {
        let there = |v: &JobsView| self.runs || *v != JobsView::History;
        JobsView::ALL.into_iter().filter(there)
    }

    /// `col` of `view`'s table, or a typed NULL when the table lacks it.
    fn col_or_null(&self, view: JobsView, col: &'static str, ty: FieldType) -> Expr {
        if self.has(view, col) {
            F(col).into()
        } else {
            null_of(ty)
        }
    }

    /// When a live row's run began, or a typed NULL.
    fn started_or_null(&self, view: JobsView) -> Expr {
        match view {
            JobsView::Dead => null_of(FieldType::DateTime),
            _ => self.col_or_null(view, "started_at", FieldType::DateTime),
        }
    }

    /// `col` as text, or a typed NULL.
    fn text_or_null(&self, view: JobsView, col: &'static str) -> Expr {
        if self.has(view, col) {
            as_text(F(col).into())
        } else {
            null_of(FieldType::String)
        }
    }
}

/// Where a job stands, each with its table and an index for its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobsView {
    /// Live, unlocked: the pickup index on `run_at`.
    Waiting,
    /// Live, locked: the index on `locked_at`.
    Running,
    /// In the dead table: the index on `failed_at`.
    Dead,
    /// The ended runs, not jobs: by their own id.
    History,
}

impl JobsView {
    pub(crate) const ALL: [Self; 4] = [Self::Waiting, Self::Running, Self::Dead, Self::History];

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Dead => "dead",
            Self::History => "history",
        }
    }

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.slug() == slug)
    }

    fn table(self) -> &'static ModelSchema {
        match self {
            Self::Waiting | Self::Running => &JOBS,
            Self::Dead => &FAILED,
            Self::History => RunRow::SCHEMA,
        }
    }

    /// The time each row shows, and jobs are ordered by.
    fn at(self) -> &'static str {
        match self {
            Self::Waiting => "run_at",
            Self::Running => "locked_at",
            Self::Dead => "failed_at",
            Self::History => "finished_at",
        }
    }

    fn state(self) -> WhereExpr {
        match self {
            Self::Waiting => is_null("locked_at"),
            Self::Running => not_null("locked_at"),
            Self::Dead => not_null("failed_at"),
            // Every run: it reads by its own id.
            Self::History => not_null("id"),
        }
    }

    /// Newest first for what is over, next due (or longest held) first otherwise.
    fn descending(self) -> bool {
        matches!(self, Self::Dead | Self::History)
    }

    fn job_id(self) -> &'static str {
        match self {
            Self::Waiting | Self::Running => "id",
            Self::Dead | Self::History => "job_id",
        }
    }

    fn attempts(self) -> &'static str {
        match self {
            Self::Waiting | Self::Running | Self::History => "attempt",
            Self::Dead => "attempts",
        }
    }

    fn error(self) -> &'static str {
        match self {
            Self::Waiting | Self::Running => "last_error",
            Self::Dead | Self::History => "error",
        }
    }

    fn order(self) -> Vec<OrderItem> {
        let desc = self.descending();
        if self == Self::History {
            return order([("id", desc)]);
        }
        order([(self.at(), desc), ("id", desc)])
    }
}

/// Where the next page starts: the last row's time and own id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cursor {
    at: DateTime<Utc>,
    id: i64,
}

impl Cursor {
    /// `<µs>_<id>`, for the page's `after` parameter.
    pub(crate) fn encode(self) -> String {
        format!("{}_{}", self.at.timestamp_micros(), self.id)
    }

    pub(crate) fn decode(text: &str) -> Option<Self> {
        let (micros, id) = text.split_once('_')?;
        Some(Self {
            at: DateTime::from_timestamp_micros(micros.parse().ok()?)?,
            id: id.parse().ok()?,
        })
    }

    /// `a >= ? AND (a > ? OR id > ?)` (mirrored when descending): the range
    /// uses the time's index, `id` only breaks ties.
    fn after(self, view: JobsView) -> Vec<WhereExpr> {
        if view == JobsView::History {
            return vec![filter("id", Op::Lt, self.id)];
        }
        let (wide, strict) = if view.descending() {
            (Op::Lte, Op::Lt)
        } else {
            (Op::Gte, Op::Gt)
        };
        let at = view.at();
        vec![
            filter(at, wide, self.at),
            WhereExpr::Or(vec![
                filter(at, strict, self.at),
                filter("id", strict, self.id),
            ]),
        ]
    }
}

/// One list request.
#[derive(Clone, Debug)]
pub(crate) struct ListQuery {
    pub(crate) view: JobsView,
    pub(crate) after: Option<Cursor>,
    /// Exact job type.
    pub(crate) name: Option<String>,
    /// Exact queue name.
    pub(crate) queue: Option<String>,
    /// How a run ended, for [`JobsView::History`] only.
    pub(crate) outcome: Option<RunOutcome>,
}

impl ListQuery {
    pub(crate) fn filtered(&self) -> bool {
        self.name.is_some() || self.queue.is_some() || self.outcome.is_some()
    }
}

/// One row of the list.
#[derive(Clone, Debug)]
pub(crate) struct ListRow {
    pub(crate) job: JobId,
    pub(crate) name: String,
    pub(crate) queue: Option<String>,
    pub(crate) attempts: i32,
    pub(crate) max_attempts: Option<i32>,
    pub(crate) at: DateTime<Utc>,
    /// When its run began, when the history records it.
    pub(crate) started_at: Option<DateTime<Utc>>,
    /// The first characters of the error.
    pub(crate) error: Option<String>,
}

impl ListRow {
    /// A live row whose attempts are spent: the next claim buries it.
    pub(crate) fn out_of_attempts(&self) -> bool {
        self.max_attempts.is_some_and(|max| self.attempts >= max)
    }
}

/// A page of the list.
#[derive(Debug)]
pub(crate) struct ListPage {
    /// Jobs; for [`JobsView::History`] none, but `runs`.
    pub(crate) rows: Vec<ListRow>,
    pub(crate) runs: Vec<JobRun>,
    /// Only for [`JobsView::History`].
    pub(crate) summary: Option<HistorySummary>,
    pub(crate) next: Option<Cursor>,
    /// A filter read all [`WINDOW`] rows before the page filled.
    pub(crate) window_full: bool,
    /// Rows in each state, up to the cap; with a filter, matches in the window.
    pub(crate) counts: Vec<(JobsView, crate::sql::row_total::RowTotal)>,
    pub(crate) matched: Option<usize>,
}

/// What stands above the history.
#[derive(Debug)]
pub(crate) struct HistorySummary {
    /// Per type, over the newest [`SUMMARY_RUNS`] runs.
    pub(crate) types: Vec<RunSummary>,
    /// When the oldest waiting job was or is due: stopped workers write no
    /// runs, so a quiet history alone proves nothing.
    pub(crate) oldest_due: Option<DateTime<Utc>>,
}

/// One page of `q`, read-only and time-limited.
pub(crate) async fn list(
    pool: &Pool,
    shape: &Shape,
    q: &ListQuery,
    cap: crate::sql::row_total::CountCap,
) -> Result<ListPage, ExecError> {
    // PG: a read-only transaction with a statement limit. MySQL and MariaDB
    // take the limit in each statement; SQLite has none.
    if pool.dialect().kind() == DialectKind::Postgres && !crate::sql::in_block(pool) {
        let (shape, q) = (shape.clone(), q.clone());
        let opts = crate::sql::AtomicOptions::new().read_only_within(LIST_TIME_LIMIT);
        return crate::sql::atomic_with(pool, opts, move |tx| {
            Box::pin(async move {
                let mut tx = tx.lock().await?;
                list_on(Reader::Tx(&mut tx), &shape, &q, cap).await
            })
        })
        .await;
    }
    list_on(Reader::Pool(pool), shape, q, cap).await
}

/// Where a list reads: PG's guarded transaction, else the pool.
enum Reader<'a, 't> {
    Pool(&'a Pool),
    Tx(&'a mut PoolTx<'t>),
}

impl Reader<'_, '_> {
    /// The rows `read` finds, under the list's time limit.
    async fn rows<T>(&mut self, mut read: SelectQuery) -> Result<Vec<T>, ExecError>
    where
        T: crate::sql::MaybePgFromRow
            + crate::sql::MaybeMyFromRow
            + crate::sql::MaybeSqliteFromRow
            + Send
            + Unpin,
    {
        read.run_time_limit = Some(LIST_TIME_LIMIT);
        match self {
            Self::Pool(pool) => crate::sql::select_rows_on(&read, *pool).await,
            Self::Tx(tx) => crate::sql::select_rows_on(&read, &mut **tx).await,
        }
    }

    /// How many rows `of` finds, up to `cap`, under the same limit.
    async fn count(
        &mut self,
        mut of: SelectQuery,
        cap: crate::sql::row_total::CountCap,
    ) -> Result<crate::sql::row_total::RowTotal, ExecError> {
        of.run_time_limit = Some(LIST_TIME_LIMIT);
        let counted = cap.bounded(of.computed(Vec::new()));
        let n = match self {
            Self::Pool(pool) => crate::sql::count_rows_on(*pool, &counted).await?,
            Self::Tx(tx) => crate::sql::count_rows_on(&mut **tx, &counted).await?,
        };
        Ok(cap.total(n))
    }

    async fn runs(&mut self, read: SelectQuery) -> Result<Vec<JobRun>, ExecError> {
        let rows: Vec<RunRow> = self.rows(read).await?;
        Ok(run_list::runs_of_rows(rows))
    }

    /// The summary per type of the runs `of`, under the same limit.
    async fn summary(&mut self, mut of: SelectQuery) -> Result<Vec<RunSummary>, ExecError> {
        of.run_time_limit = Some(LIST_TIME_LIMIT);
        let query = run_list::summary_query(of);
        let types: Vec<run_list::SummaryCells> = match self {
            Self::Pool(pool) => crate::sql::fetch_aggregate_rows_on(&query, *pool).await?,
            Self::Tx(tx) => crate::sql::fetch_aggregate_rows_on(&query, &mut **tx).await?,
        };
        Ok(types.into_iter().map(run_list::summary_of).collect())
    }
}

/// The light read of the list: own id, time, type, queue and a run's outcome,
/// in index order.
fn window(shape: &Shape, q: &ListQuery, limit: usize) -> SelectQuery {
    let view = q.view;
    let mut all = vec![view.state()];
    all.extend(q.after.into_iter().flat_map(|c| c.after(view)));
    let outcome = if view == JobsView::History {
        F("outcome").into()
    } else {
        null_of(FieldType::String)
    };
    let mut window = matching(view.table(), all).computed(vec![
        F("id").into(),
        F(view.at()).into(),
        F("name").into(),
        shape.col_or_null(view, "queue_name", FieldType::String),
        outcome,
    ]);
    window.order_by = view.order();
    window.limit = i64::try_from(limit).ok();
    window
}

async fn list_on(
    mut on: Reader<'_, '_>,
    shape: &Shape,
    q: &ListQuery,
    cap: crate::sql::row_total::CountCap,
) -> Result<ListPage, ExecError> {
    let view = q.view;
    let filtered = q.filtered();
    let limit = if filtered { WINDOW } else { PAGE_SIZE + 1 };
    type Light = (i64, DateTime<Utc>, String, Option<String>, Option<String>);
    let window: Vec<Light> = on.rows(window(shape, q, limit)).await?;
    let read = window.len();
    // Exact, as a handler is looked up; MySQL's collation would not be.
    let hits: Vec<&Light> = window
        .iter()
        .filter(|(_, _, name, queue, outcome)| {
            q.name.as_deref().is_none_or(|n| n == name)
                && q.outcome
                    .is_none_or(|o| Some(o.as_str()) == outcome.as_deref())
                && q.queue
                    .as_deref()
                    .is_none_or(|w| Some(w) == queue.as_deref())
        })
        .collect();
    let matched = filtered.then_some(hits.len());
    let shown: Vec<i64> = hits.iter().take(PAGE_SIZE).map(|r| r.0).collect();
    let cursor_of = |r: &Light| Cursor { at: r.1, id: r.0 };
    let (next, window_full) = if hits.len() > PAGE_SIZE {
        (hits.get(PAGE_SIZE - 1).map(|r| cursor_of(r)), false)
    } else if filtered && read == WINDOW {
        (window.last().map(cursor_of), true)
    } else {
        (None, false)
    };
    let mut runs = Vec::new();
    if view == JobsView::History && !shown.is_empty() {
        runs = on.runs(run_list::by_ids(&shown)).await?;
    }
    let rows = if shown.is_empty() || view == JobsView::History {
        Vec::new()
    } else {
        let ids = shown.iter().copied().map(SqlValue::I64).collect();
        let shown = filter("id", Op::In, SqlValue::List(ids));
        let preview = i32::try_from(ERROR_PREVIEW).unwrap_or(i32::MAX);
        let mut full = matching(view.table(), vec![shown]).computed(vec![
            F("id").into(),
            F(view.job_id()).into(),
            F("created_at").into(),
            F("name").into(),
            shape.col_or_null(view, "queue_name", FieldType::String),
            F(view.attempts()).into(),
            shape.col_or_null(view, "max_attempts", FieldType::I32),
            F(view.at()).into(),
            shape.started_or_null(view),
            funcs::substr(F(view.error()), 1, preview),
        ]);
        full.order_by = view.order();
        type Full = (
            i64,
            i64,
            Option<DateTime<Utc>>,
            String,
            Option<String>,
            i32,
            Option<i32>,
            DateTime<Utc>,
            Option<DateTime<Utc>>,
            Option<String>,
        );
        let full: Vec<Full> = on.rows(full).await?;
        full.into_iter()
            .map(
                |(_, job, created, name, queue, attempts, max, at, started_at, error)| ListRow {
                    job: JobId::of_row(job, created),
                    name,
                    queue,
                    attempts,
                    max_attempts: max,
                    at,
                    started_at,
                    error,
                },
            )
            .collect()
    };
    let mut counts = Vec::with_capacity(JobsView::ALL.len());
    for v in shape.views() {
        let all = matching(v.table(), vec![v.state()]);
        counts.push((v, on.count(all, cap).await?));
    }
    let summary = if view == JobsView::History {
        Some(history_summary(&mut on).await?)
    } else {
        None
    };
    Ok(ListPage {
        rows,
        runs,
        summary,
        next,
        window_full,
        counts,
        matched,
    })
}

async fn history_summary(on: &mut Reader<'_, '_>) -> Result<HistorySummary, ExecError> {
    let types = on.summary(run_list::latest(SUMMARY_RUNS)).await?;
    let waiting = JobsView::Waiting;
    let mut first = matching(waiting.table(), vec![waiting.state()]).projection(vec!["run_at"]);
    first.order_by = waiting.order();
    first.limit = Some(1);
    let oldest: Vec<(DateTime<Utc>,)> = on.rows(first).await?;
    Ok(HistorySummary {
        types,
        oldest_due: oldest.first().map(|r| r.0),
    })
}

/// The newest runs of the job `key` names, up to a page's most; `true` when
/// it has more.
pub(crate) async fn runs_of(
    pool: &Pool,
    shape: &Shape,
    key: Key,
) -> Result<(Vec<JobRun>, bool), ExecError> {
    if !shape.runs {
        return Ok((Vec::new(), false));
    }
    let filter = RunFilter::new()
        .job(&JobId::of_row(key.0, key.1))
        .limit(run_list::MAX_LIMIT);
    let page = run_list::page(pool, &filter).await?;
    Ok((page.runs, page.next.is_some()))
}

/// Where a looked-up job stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    Waiting,
    Running,
    Dead,
}

/// One job, for the detail page and before an action.
#[derive(Clone, Debug)]
pub(crate) struct JobDetail {
    pub(crate) job: JobId,
    pub(crate) found: Found,
    pub(crate) name: String,
    pub(crate) queue: Option<String>,
    pub(crate) unique_key: Option<String>,
    pub(crate) attempts: i32,
    pub(crate) max_attempts: Option<i32>,
    pub(crate) created_at: Option<DateTime<Utc>>,
    pub(crate) run_at: Option<DateTime<Utc>>,
    pub(crate) locked_at: Option<DateTime<Utc>>,
    pub(crate) locked_by: Option<String>,
    /// When its run began, when the history records it.
    pub(crate) started_at: Option<DateTime<Utc>>,
    pub(crate) failed_at: Option<DateTime<Utc>>,
    pub(crate) error: Option<String>,
    /// The stored payload as text; a sealed one stays sealed.
    pub(crate) payload: String,
    /// The enqueuer's context as text.
    pub(crate) context: Option<String>,
    /// Its own row's primary key: the dead row's, not the job's.
    pub(crate) row: i64,
}

impl JobDetail {
    /// Live and out of attempts: the next claim buries it.
    pub(crate) fn out_of_attempts(&self) -> bool {
        self.found != Found::Dead && self.max_attempts.is_some_and(|max| self.attempts >= max)
    }

    /// Dead, or spent and not held by a live worker: a lock older than
    /// `cutoff` ([`lease_cutoff`]) is one a worker lost.
    pub(crate) fn deletable(&self, cutoff: DateTime<Utc>) -> bool {
        self.found == Found::Dead
            || (self.out_of_attempts() && self.locked_at.is_none_or(|at| at <= cutoff))
    }
}

/// Locks taken before this, by the database's clock, belong to lost workers.
pub(crate) async fn lease_cutoff(pool: &Pool) -> Result<DateTime<Utc>, ExecError> {
    let age = chrono::Duration::from_std(super::pg::DEFAULT_RECLAIM_AFTER)
        .unwrap_or_else(|_| chrono::Duration::zero());
    Ok(super::pg::db_now(pool).await? - age)
}

/// The rows of `key`'s job, by the column that holds its id.
fn of_key(id_col: &'static str, key: Key) -> Vec<WhereExpr> {
    let queued = match key.1 {
        Some(at) => is("created_at", at),
        None => is_null("created_at"),
    };
    vec![is(id_col, key.0), queued]
}

/// A job's row id and enqueue time, from [`JobId::parse`].
pub(crate) type Key = (i64, Option<DateTime<Utc>>);

/// The job `key` names: the live table first, then the dead one by `job_id`.
/// An old dead row with no enqueue time is found by `job_id` alone.
pub(crate) async fn detail(
    pool: &Pool,
    shape: &Shape,
    key: Key,
) -> Result<Option<JobDetail>, ExecError> {
    type Row = (
        i64,
        Option<DateTime<Utc>>,
        String,
        String,
        i32,
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<String>,
        Option<DateTime<Utc>>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        Option<DateTime<Utc>>,
    );
    let views: &[JobsView] = if key.1.is_some() {
        &[JobsView::Waiting, JobsView::Dead]
    } else {
        // Live rows always have an enqueue time.
        &[JobsView::Dead]
    };
    for &view in views {
        let dead = view == JobsView::Dead;
        // A column only one of the two tables has.
        let only = |here: bool, col: &'static str, ty| {
            if here {
                F(col).into()
            } else {
                null_of(ty)
            }
        };
        let job = matching(view.table(), of_key(view.job_id(), key)).computed(vec![
            F(view.job_id()).into(),
            F("created_at").into(),
            F("name").into(),
            as_text(F("payload").into()),
            F(view.attempts()).into(),
            shape.col_or_null(view, "max_attempts", FieldType::I32),
            only(!dead, "run_at", FieldType::DateTime),
            only(!dead, "locked_at", FieldType::DateTime),
            only(!dead, "locked_by", FieldType::String),
            only(dead, "failed_at", FieldType::DateTime),
            F(view.error()).into(),
            shape.text_or_null(view, "context"),
            shape.col_or_null(view, "queue_name", FieldType::String),
            shape.col_or_null(view, "unique_key", FieldType::String),
            F("id").into(),
            shape.started_or_null(view),
        ]);
        let found: Vec<Row> = crate::sql::select_rows_on(&job, pool).await?;
        if let Some(r) = found.into_iter().next() {
            let found = match (dead, r.7.is_some()) {
                (true, _) => Found::Dead,
                (false, true) => Found::Running,
                (false, false) => Found::Waiting,
            };
            return Ok(Some(JobDetail {
                job: JobId::of_row(r.0, r.1),
                found,
                name: r.2,
                payload: r.3,
                attempts: r.4,
                max_attempts: r.5,
                created_at: r.1,
                run_at: r.6,
                locked_at: r.7,
                locked_by: r.8,
                failed_at: r.9,
                error: r.10,
                context: r.11,
                queue: r.12,
                unique_key: r.13,
                row: r.14,
                started_at: r.15,
            }));
        }
    }
    Ok(None)
}

/// What a cancel did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cancelled {
    Done,
    /// A worker claimed it first.
    Started,
    Gone,
}

/// Drop a waiting job of any queue. A claim racing it wins or loses whole:
/// PG rechecks the row, MySQL's claim holds its row lock, SQLite has one writer.
pub(crate) async fn cancel(pool: &Pool, key: Key) -> Result<Cancelled, ExecError> {
    if key.1.is_none() {
        return Ok(Cancelled::Gone);
    }
    let mut waiting = of_key("id", key);
    waiting.push(is_null("locked_at"));
    let waiting = DeleteQuery::new(&JOBS, WhereExpr::And(waiting));
    if crate::sql::delete_pool(&waiting, pool).await? > 0 {
        return Ok(Cancelled::Done);
    }
    let still = matching(&JOBS, of_key("id", key)).projection(vec!["id"]);
    let still: Vec<(i64,)> = crate::sql::select_rows_on(&still, pool).await?;
    Ok(if still.is_empty() {
        Cancelled::Gone
    } else {
        Cancelled::Started
    })
}

/// Delete `job` while [`JobDetail::deletable`] still holds, and blank its
/// errors in the history with it. `false` when no such row is there.
pub(crate) async fn delete(
    pool: &Pool,
    shape: &Shape,
    key: Key,
    job: &JobDetail,
    cutoff: DateTime<Utc>,
) -> Result<bool, ExecError> {
    let row = is("id", job.row);
    let gone = if job.found == Found::Dead {
        DeleteQuery::new(&FAILED, row)
    } else {
        let spent = WhereExpr::ExprCompare {
            lhs: F("attempt").into(),
            op: Op::Gte,
            rhs: F("max_attempts").into(),
        };
        let unheld = WhereExpr::Or(vec![
            is_null("locked_at"),
            filter("locked_at", Op::Lte, cutoff),
        ]);
        DeleteQuery::new(&JOBS, WhereExpr::And(vec![row, spent, unheld]))
    };
    if !shape.runs {
        return Ok(crate::sql::delete_pool(&gone, pool).await? > 0);
    }
    let blank = run_list::forget(key);
    crate::sql::atomic(pool, move |tx| {
        Box::pin(async move {
            let mut tx = tx.lock().await?;
            if crate::sql::delete_tx(&gone, &mut tx).await? == 0 {
                return Ok(false);
            }
            crate::sql::update_tx(&blank, &mut tx).await?;
            Ok(true)
        })
    })
    .await
}

/// What a retry did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Retried {
    /// Waiting again under its own id, with this many more runs.
    Done { max_attempts: i32 },
    /// Someone else retried, deleted or purged it.
    Gone,
    /// A dead row with no enqueue time: dispatch a new job.
    NoEnqueueTime,
    /// The dead row holds a value the live table has no column for.
    Stranded(&'static str),
    /// PostgreSQL: the id is above what the live table's sequence handed out.
    IdAhead,
    /// A waiting or running job holds its unique key.
    UniqueTaken(JobId),
    /// A live row already has its id.
    IdTaken,
}

/// Move a dead job back to the live table under its own id and enqueue
/// time, so its `JobId` and links stay valid. Attempts are kept, so a
/// handler's `(id, attempt)` fence holds; it gets its original runs again,
/// kept in `budget` as `max_attempts` rises.
pub(crate) async fn retry(pool: &Pool, shape: &Shape, key: Key) -> Result<Retried, ExecError> {
    let Some(created) = key.1 else {
        return Ok(Retried::NoEnqueueTime);
    };
    // Optional columns both tables have are copied; one only the dead table
    // has must be empty, or the job would run without its queue, key or limit.
    let stranded: Vec<&'static str> = CARRIED
        .iter()
        .copied()
        .filter(|c| shape.dead.contains_key(*c) && !shape.live.contains_key(*c))
        .collect();
    let keeps_budget = shape.live.contains_key("budget");
    // Read after the lock, not filtered on: a row purged meanwhile is gone.
    let mut arms: Vec<(&'static str, &'static str)> = stranded.iter().map(|c| (*c, *c)).collect();
    // The next retry would take the raised `max_attempts` for the budget.
    if !keeps_budget && shape.dead.contains_key("max_attempts") {
        arms.push(("max_attempts", "budget"));
    }
    let filled = if arms.is_empty() {
        null_of(FieldType::String)
    } else {
        arms.iter()
            .fold(case(), |filled, (col, named)| {
                filled.when(not_null(col), *named)
            })
            .build()
    };
    let check = matching(&FAILED, of_key("job_id", (key.0, Some(created)))).projection(vec!["id"]);
    // Locked by primary key only: a lock taken through the `job_id` index
    // deadlocks a purge on MySQL, which locks the row before its index entries.
    let read = matching(&FAILED, Vec::new()).computed(vec![
        F("id").into(),
        F("attempts").into(),
        shape.col_or_null(JobsView::Dead, "max_attempts", FieldType::I32),
        shape.col_or_null(JobsView::Dead, "budget", FieldType::I32),
        F("name").into(),
        shape.col_or_null(JobsView::Dead, "unique_key", FieldType::String),
        filled,
    ]);
    let carried = Carried::of(&shape.dead, &shape.live).without("budget");
    // No gap locks on MySQL, so a retry never holds up a `bury`.
    let opts = crate::sql::AtomicOptions::new().isolation(crate::sql::Isolation::ReadCommitted);
    let outcome = crate::sql::atomic_with(pool, opts, move |tx| {
        Box::pin(async move {
            let mut tx = tx.lock().await?;
            type Dead = (
                i64,
                i32,
                Option<i32>,
                Option<i32>,
                String,
                Option<String>,
                Option<String>,
            );
            let there: Vec<(i64,)> = crate::sql::select_rows_on(&check, &mut *tx).await?;
            let dead: Vec<Dead> = match there.first() {
                Some(&(id,)) => {
                    let mut read = read.where_clause(is("id", id));
                    read.lock_mode = Some(LockMode {
                        silent_on_sqlite: true,
                        ..LockMode::default()
                    });
                    crate::sql::select_rows_on(&read, &mut *tx).await?
                }
                None => Vec::new(),
            };
            let Some((dead_id, attempts, max, budget, name, unique, filled)) =
                dead.into_iter().next()
            else {
                return Ok(Retried::Gone);
            };
            if let Some(col) = filled.and_then(|f| CARRIED.into_iter().find(|c| *c == f)) {
                return Ok(Retried::Stranded(col));
            }
            // It only rises, so an id at or below it stays below it.
            let last = crate::sql::last_generated_id_tx(LIVE, "id", &mut tx).await?;
            if last.is_some_and(|last| last.is_none_or(|last| key.0 > last)) {
                return Ok(Retried::IdAhead);
            }
            // Old rows kept no budget: one more run.
            let budget = budget.or(max).unwrap_or(1).max(1);
            let max_attempts = attempts.saturating_add(budget);
            let mut columns: Vec<(&'static str, Expr)> = vec![
                ("id", F("job_id").into()),
                ("name", F("name").into()),
                ("payload", F("payload").into()),
                ("attempt", F("attempts").into()),
                ("max_attempts", max_attempts.into()),
                ("run_at", whole_micros(local_now()).into()),
                ("created_at", F("created_at").into()),
                ("last_error", F("error").into()),
            ];
            columns.extend(carried_columns(carried));
            if keeps_budget {
                columns.push(("budget", budget.into()));
            }
            let dead = matching(&FAILED, vec![is("id", dead_id)]);
            let back = RowChange::Copy(tables::copy(dead, &JOBS, columns));
            match crate::sql::change_on(&back, &mut *tx).await {
                Err(e) if e.is_unique_violation() => {
                    // Rolls back, and carries the dead row's unique key out.
                    return Err(Cancel::With((name, unique)));
                }
                other => other?,
            };
            let gone = DeleteQuery::new(&FAILED, is("id", dead_id));
            crate::sql::delete_tx(&gone, &mut tx).await?;
            Ok(Retried::Done { max_attempts })
        })
    })
    .await;
    match outcome {
        Ok(retried) => Ok(retried),
        Err(Cancel::With((name, unique))) => holder(pool, &name, unique).await,
        Err(Cancel::Db(e)) => Err(e),
    }
}

/// After a refused insert: the job that holds the unique key, else the id is taken.
async fn holder(pool: &Pool, name: &str, unique: Option<String>) -> Result<Retried, ExecError> {
    let Some(key) = unique else {
        return Ok(Retried::IdTaken);
    };
    let held = vec![exactly("name", name), is("unique_key", key)];
    let holder = matching(&JOBS, held).projection(vec!["id", "created_at"]);
    let holder: Vec<(i64, DateTime<Utc>)> = crate::sql::select_rows_on(&holder, pool).await?;
    // No holder: the id itself clashed (MySQL reports both as one error).
    Ok(holder
        .into_iter()
        .next()
        .map_or(Retried::IdTaken, |(id, at)| {
            Retried::UniqueTaken(JobId::of_row(id, Some(at)))
        }))
}

/// How the detail page shows a payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PayloadView {
    /// Never opened: its key id and size.
    Sealed { key_id: String, bytes: usize },
    /// Pretty JSON, cut at [`PAYLOAD_SHOWN`].
    Plain { json: String, cut: bool },
    /// The user may not see it: only its size.
    Hidden { bytes: usize },
}

impl PayloadView {
    /// What `stored` shows to a user who `may_view` plain payloads.
    pub(crate) fn of(stored: &str, may_view: bool) -> Self {
        let value: serde_json::Value =
            serde_json::from_str(stored).unwrap_or(serde_json::Value::Null);
        if let Some(key_id) = super::sealed::sealed_key_id(&value) {
            return Self::Sealed {
                key_id: key_id.to_owned(),
                bytes: stored.len(),
            };
        }
        if !may_view {
            return Self::Hidden {
                bytes: stored.len(),
            };
        }
        let pretty = serde_json::to_string_pretty(&value).unwrap_or_else(|_| stored.to_owned());
        let shown = crate::migrate::ddl::clip(&pretty, PAYLOAD_SHOWN);
        Self::Plain {
            cut: shown.len() < pretty.len(),
            json: shown.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialects() -> [(&'static str, &'static dyn crate::sql::Dialect); 3] {
        [
            ("pg", &crate::sql::Postgres),
            ("mysql", &crate::sql::MySql),
            ("sqlite", &crate::sql::Sqlite),
        ]
    }

    fn shape() -> Shape {
        let cols = |names: &[&str]| {
            names
                .iter()
                .map(|n| ((*n).to_owned(), "text".to_owned()))
                .collect()
        };
        Shape {
            live: cols(&["id", "queue_name", "max_attempts"]),
            dead: cols(&["id", "queue_name"]),
            runs: true,
        }
    }

    /// The list's first read as SQL without its quotes, with its binds.
    fn window_sql(
        d: &dyn crate::sql::Dialect,
        shape: &Shape,
        q: &ListQuery,
        limit: usize,
    ) -> (String, Vec<SqlValue>) {
        let mut read = window(shape, q, limit);
        read.run_time_limit = Some(LIST_TIME_LIMIT);
        let stmt = d.compile_select(&read).expect("compiles");
        (stmt.sql.replace(['"', '`'], ""), stmt.params().to_vec())
    }

    /// How a read under the list's time limit starts.
    fn select(d: &dyn crate::sql::Dialect) -> String {
        let mut one = matching(&JOBS, Vec::new()).computed(Vec::new());
        one.run_time_limit = Some(LIST_TIME_LIMIT);
        let sql = d.compile_select(&one).expect("compiles").sql;
        sql.split_once(" 1 FROM ")
            .expect("a bare read")
            .0
            .to_owned()
    }

    #[test]
    fn a_cursor_round_trips_and_rejects_garbage() {
        let c = Cursor {
            at: DateTime::from_timestamp_micros(1_766_000_000_123_456).unwrap(),
            id: 42,
        };
        assert_eq!(Cursor::decode(&c.encode()), Some(c));
        for bad in ["", "x_1", "1_x", "12", "1_2_3"] {
            assert_eq!(Cursor::decode(bad), None, "{bad}");
        }
    }

    /// Placeholders in text order on every backend: the cursor's three, and
    /// the filters never reach the SQL.
    #[test]
    fn the_window_binds_in_text_order_with_filters_set() {
        let after = Cursor {
            at: DateTime::from_timestamp_micros(1_000_000).unwrap(),
            id: 7,
        };
        for view in JobsView::ALL {
            let q = ListQuery {
                view,
                after: Some(after),
                name: Some("send".into()),
                queue: Some("mail".into()),
                outcome: None,
            };
            for (name, d) in dialects() {
                let (sql, binds) = window_sql(d, &shape(), &q, WINDOW);
                if view == JobsView::History {
                    // By its own key: the id alone.
                    assert!(matches!(binds[..], [SqlValue::I64(7)]), "{name}: {sql}");
                    let at = d.placeholder(1);
                    assert!(sql.contains(&format!(" AND id < {at} ORDER BY id DESC LIMIT")));
                    assert!(!sql.contains("send") && !sql.contains("mail"), "{sql}");
                    continue;
                }
                assert_eq!(binds.len(), 3, "{name}: {sql}");
                assert!(matches!(binds[2], SqlValue::I64(7)), "{name}");
                assert!(
                    !sql.contains("send") && !sql.contains("mail"),
                    "{name}: {sql}"
                );
                if name == "pg" {
                    let (a, b, c) = (sql.find("$1"), sql.find("$2"), sql.find("$3"));
                    assert!(a < b && b < c && a.is_some(), "{sql}");
                } else {
                    assert_eq!(sql.matches('?').count(), 3, "{name}: {sql}");
                }
                let at = view.at();
                let (wide, strict) = if view == JobsView::Dead {
                    ("<=", "<")
                } else {
                    (">=", ">")
                };
                assert!(sql.contains(&format!("{at} {wide} ")), "{name}: {sql}");
                assert!(sql.contains(&format!("OR id {strict} ")), "{name}: {sql}");
                assert!(sql.contains(&format!("LIMIT {WINDOW}")), "{name}: {sql}");
                assert_eq!(sql.contains("MAX_EXECUTION_TIME"), name == "mysql", "{sql}");
            }
        }
    }

    #[test]
    fn job_ids_parse_only_as_written() {
        let at = DateTime::from_timestamp_micros(1_766_000_000_000_001).unwrap();
        let id = JobId::of_row(12, Some(at));
        assert_eq!(JobId::parse(id.as_str()), Some((12, Some(at))));
        assert_eq!(JobId::parse("12"), Some((12, None)));
        for bad in [
            "", "x", "-1", "0", "012", "12-", "12-x", "12-01", "1e3", " 12",
        ] {
            assert_eq!(JobId::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_sealed_payload_shows_its_key_and_size_and_is_never_opened() {
        let stored = r#"{"$rustango_sealed":1,"kid":"k1","ct":"c2VjcmV0LWNpcGhlcnRleHQ="}"#;
        let before = super::super::sealed::opened_here();
        for may in [true, false] {
            let view = PayloadView::of(stored, may);
            assert_eq!(
                view,
                PayloadView::Sealed {
                    key_id: "k1".into(),
                    bytes: stored.len()
                }
            );
            assert!(!format!("{view:?}").contains("c2VjcmV0"));
        }
        assert_eq!(super::super::sealed::opened_here(), before);
    }

    #[test]
    fn a_plain_payload_is_hidden_without_the_codename_and_cut_when_long() {
        assert_eq!(
            PayloadView::of(r#"{"a":1}"#, false),
            PayloadView::Hidden { bytes: 7 }
        );
        let big = format!(r#"{{"a":"{}"}}"#, "x".repeat(PAYLOAD_SHOWN));
        match PayloadView::of(&big, true) {
            PayloadView::Plain { json, cut } => assert!(cut && json.len() <= PAYLOAD_SHOWN),
            other => panic!("{other:?}"),
        }
    }

    /// Written by hand or compiled, a read carries one same limit; a derived
    /// table hands its own on to the whole statement.
    #[test]
    fn every_history_read_carries_the_time_limit() {
        let mut latest = run_list::latest(10);
        latest.run_time_limit = Some(LIST_TIME_LIMIT);
        let mut one = run_list::by_ids(&[1]);
        one.run_time_limit = Some(Duration::from_micros(1_500));
        for (name, d) in dialects() {
            let lead = select(d);
            let summary = d.compile_aggregate(&run_list::summary_query(latest.clone()));
            let summary = summary.unwrap().sql;
            assert!(summary.starts_with(&format!("{lead} ")), "{summary}");
            let one = d.compile_select(&one).unwrap().sql;
            if name == "mysql" {
                assert_eq!(
                    lead,
                    "/*!80000  */ /*M! SET STATEMENT max_statement_time=5.000000 FOR */ \
                     SELECT /*+ MAX_EXECUTION_TIME(5000) */"
                );
                assert!(one.contains(" max_statement_time=0.001500 FOR "), "{one}");
                assert!(one.contains(" MAX_EXECUTION_TIME(2) "), "{one}");
                assert_eq!(summary.matches("MAX_EXECUTION_TIME").count(), 1);
            } else {
                assert!(lead == "SELECT" && !one.contains("/*"), "{one}");
            }
        }
    }

    /// A list read gives up by itself when the history does not answer.
    #[cfg(all(feature = "mysql", feature = "testkit"))]
    #[tokio::test]
    async fn a_history_read_stops_at_its_time_limit() {
        let Some(pool) = crate::testkit::matrix::Backend::MySql.pool().await else {
            return;
        };
        super::super::pg::PgJobQueue::ensure_table(&pool)
            .await
            .unwrap();
        let mut holder = pool.acquire().await.unwrap();
        holder.close_on_drop();
        #[allow(irrefutable_let_patterns)] // MySQL-only builds
        if let crate::sql::PooledConn::Mysql(c) = holder.conn() {
            // Unprepared: MySQL refuses it as a prepared statement.
            sqlx::raw_sql("LOCK TABLES rustango_job_runs WRITE")
                .execute(&mut **c)
                .await
                .unwrap();
        }
        let q = ListQuery {
            view: JobsView::History,
            after: None,
            name: None,
            queue: None,
            outcome: None,
        };
        let shape = shape();
        let (mut one, mut two) = (Reader::Pool(&pool), Reader::Pool(&pool));
        let reads = async {
            tokio::join!(
                async {
                    let cap = crate::sql::row_total::CountCap::new(100);
                    list(&pool, &shape, &q, cap).await.map(drop)
                },
                async { one.runs(run_list::by_ids(&[1])).await.map(drop) },
                async { two.summary(run_list::latest(10)).await.map(drop) },
            )
        };
        let done = tokio::time::timeout(LIST_TIME_LIMIT * 4, reads).await;
        drop(holder);
        let (list, runs, summary) = done.expect("each read stops by itself");
        for stopped in [list, runs, summary] {
            let e = stopped.expect_err("the table was locked").to_string();
            assert!(e.contains("execution was interrupted"), "{e}");
        }
    }

    /// Every list read walks its index on a big table, and the boot index
    /// builds while dead jobs keep arriving.
    #[cfg(all(feature = "postgres", feature = "testkit"))]
    #[tokio::test]
    #[ignore = "a million rows: run by hand against PostgreSQL"]
    async fn a_million_rows_are_read_by_index() {
        let Some(pool) = crate::testkit::matrix::Backend::Postgres.pool().await else {
            return;
        };
        for t in [LIVE, DEAD, super::super::runs::RUNS] {
            crate::testkit::matrix::drop_table(&pool, t).await;
        }
        super::super::pg::PgJobQueue::ensure_table(&pool)
            .await
            .unwrap();
        let fill = [
            "INSERT INTO rustango_jobs_failed (job_id, name, payload, attempts, error, created_at, failed_at) \
             SELECT n, 'big:' || (n % 50), '{}'::jsonb, 1, 'e', now(), now() - n * interval '1 second' \
             FROM generate_series(1, 1000000) n",
            "INSERT INTO rustango_jobs (name, payload, max_attempts, run_at, created_at, locked_at, locked_by, limit_key, limit_max) \
             SELECT 'big:' || (n % 50), '{}'::jsonb, 5, now() + n * interval '1 second', now(), \
             CASE WHEN n % 100 = 0 THEN now() END, CASE WHEN n % 100 = 0 THEN 'w' END, \
             CASE WHEN n % 3 = 0 THEN 'k' || (n % 7) END, CASE WHEN n % 3 = 0 THEN 2 END \
             FROM generate_series(1, 1000000) n",
            "INSERT INTO rustango_job_runs (job_id, attempt, name, outcome, started_at, finished_at, duration_us, worker) \
             SELECT n, 1, 'big:' || (n % 50), 'ok', now(), now(), 5, 'w' FROM generate_series(1, 1000000) n",
            "ANALYZE rustango_job_runs",
            "ANALYZE rustango_jobs",
            "ANALYZE rustango_jobs_failed",
        ];
        for sql in fill {
            crate::sql::raw_execute_pool(sql, Vec::new(), &pool)
                .await
                .unwrap();
        }
        let d = pool.dialect();
        let cursor = Cursor {
            at: Utc::now(),
            id: 500_000,
        };
        for view in JobsView::ALL {
            for name in [None, Some("big:7".to_owned())] {
                let q = ListQuery {
                    view,
                    after: Some(cursor),
                    name,
                    queue: None,
                    outcome: None,
                };
                let (sql, binds) = window_sql(d, &shape(), &q, WINDOW);
                let plan: Vec<(String,)> =
                    crate::sql::raw_query_pool(&format!("EXPLAIN {sql}"), binds, &pool)
                        .await
                        .unwrap();
                let plan: Vec<String> = plan.into_iter().map(|r| r.0).collect();
                let plan = plan.join("\n");
                eprintln!("{view:?}:\n{plan}");
                let index = match view {
                    JobsView::Waiting => "rustango_jobs_pickup_idx",
                    JobsView::Running => "rustango_jobs_locked_idx",
                    JobsView::Dead => "rustango_jobs_failed_at_idx",
                    JobsView::History => "rustango_job_runs_pkey",
                };
                assert!(plan.contains(index), "{view:?}: {plan}");
                assert!(!plan.contains("Seq Scan"), "{view:?}: {plan}");
            }
        }
        let by_job: Vec<(String,)> = crate::sql::raw_query_pool(
            "EXPLAIN SELECT id FROM rustango_jobs_failed WHERE job_id = 5",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap();
        assert!(
            by_job
                .iter()
                .any(|r| r.0.contains("rustango_jobs_failed_job_idx")),
            "{by_job:?}"
        );
        // A concurrent build lets a burial through while it runs.
        crate::sql::raw_execute_pool("DROP INDEX rustango_jobs_failed_job_idx", Vec::new(), &pool)
            .await
            .unwrap();
        let build = tokio::spawn({
            let pool = pool.clone();
            async move { super::super::pg::PgJobQueue::ensure_table(&pool).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let start = std::time::Instant::now();
        crate::sql::raw_execute_pool(
            "INSERT INTO rustango_jobs_failed (job_id, name, payload, attempts, error, failed_at) \
             VALUES (2000001, 'big:x', '{}'::jsonb, 1, 'e', now())",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        build.await.unwrap().unwrap();
    }

    #[test]
    fn staff_never_hold_delete_or_payloads() {
        let staff: Vec<_> = JobsPerm::ALL
            .into_iter()
            .filter(|p| p.staff_may())
            .collect();
        assert_eq!(staff, [JobsPerm::View, JobsPerm::Manage]);
        assert_eq!(JobsPerm::View.codename(), "rustango_jobs.view");
    }
}
