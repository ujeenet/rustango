//! The background jobs. Each works in the tenant that queued it.

use std::collections::HashMap;
use std::time::Duration;

use rust_decimal::prelude::FromPrimitive as _;
use rust_decimal::Decimal;
use rustango::core::{Column as _, FieldSchema, SqlValue};
use rustango::jobs::{
    Dispatch, Job, JobCtx, JobError, JobRegistry as _, RunHistory, TenantJobs, UniqueKey,
};
use rustango::prelude::*;
use rustango::sql::{atomic, ExecError, ForeignKey, Pool};
use rustango_dynmodels::aggregates::{avg, count_all, sum};
use rustango_dynmodels::{DynModel, DynModelError, RefreshSummary};
use rustango_schedules::{Schedule, Schedules};
use serde::{Deserialize, Serialize};
use serde_json::Map;

use crate::models::{CsvImport, Status, Summary, SummaryLine};
use crate::tables;

/// Lines saved in one transaction.
const BATCH: usize = 200;
/// A summary with more groups than this is refused.
const MAX_GROUPS: i64 = 1000;
/// Bad lines named on the page; the others are only counted.
const MAX_PROBLEMS: usize = 20;

type Failure = Box<dyn std::error::Error + Send + Sync>;

macro_rules! tenant_job {
    ($(#[$doc:meta])* $job:ident $name:literal { $($field:ident: $ty:ty),* } => $work:expr) => {
        $(#[$doc])*
        #[derive(Serialize, Deserialize)]
        pub struct $job { $(pub $field: $ty),* }

        impl Job for $job {
            const NAME: &'static str = $name;

            async fn run(&self) -> Result<(), JobError> {
                Err(JobError::Fatal("it needs a tenant".into()))
            }

            async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
                let tenant = ctx.tenant().ok_or_else(|| JobError::Fatal("not a tenant job".into()))?;
                $work(self, ctx, tenant.pool()).await
            }
        }
    };
}

tenant_job!(
    /// Reads the lines of one [`CsvImport`] into its table.
    ImportCsv "import_csv" { import: i64 } => |job: &Self, _, pool| import(job.import, pool)
);
tenant_job!(
    /// Counts and adds up one [`Summary`].
    BuildSummary "build_summary" { summary: i64 } => |job: &Self, _, pool| build(job.summary, pool)
);
tenant_job!(
    /// Queues a [`BuildSummary`] for every summary of the tenant.
    RefreshSummaries "refresh_summaries" {} => |_: &Self, ctx, pool| refresh(ctx, pool)
);

/// The queue of every tenant, the daily summaries, and the admin page
/// "Warehouse", whose imports and refreshes run in that queue.
///
/// # Errors
/// A schedule or a page the crates refuse.
pub async fn workers() -> Result<TenantJobs, Box<dyn std::error::Error>> {
    let jobs = TenantJobs::new()
        .run_history(RunHistory::new())
        // The job of a killed process starts again after a minute.
        .reclaim_stuck_after(Duration::from_secs(60));
    jobs.register::<ImportCsv>().await;
    jobs.register::<BuildSummary>().await;
    jobs.register::<RefreshSummaries>().await;
    let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
    let schedules = Schedules::new()
        .task::<RefreshSummaries>()
        .task::<RefreshSummary>()
        .seed("daily-summaries", nightly, &RefreshSummaries {});
    let console = tables::console()?.schedules(&schedules);
    console.jobs(&jobs).await;
    console.install()?;
    schedules.install_tenant(&jobs).await?;
    Ok(jobs)
}

/// A second try cannot help a missing table or a wrong column.
fn retry(e: Failure) -> JobError {
    match e.downcast_ref::<ExecError>() {
        Some(_) => JobError::Retryable(e.to_string()),
        None => JobError::Fatal(e.to_string()),
    }
}

async fn import(id: i64, pool: &Pool) -> Result<(), JobError> {
    loop {
        match import_batch(id, pool).await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(e) => {
                CsvImport::objects()
                    .where_(CsvImport::id.eq(id))
                    .update()
                    .set("status", Status::Failed.as_str())
                    .set("problems", e.to_string())
                    .execute(pool)
                    .await
                    .map_err(JobError::Store)?;
                return Err(retry(e));
            }
        }
    }
}

/// The next lines, and how far it got, in one transaction: a killed job
/// saves neither, and a second run waits for the lock and goes on from there.
/// `false` when nothing is left.
async fn import_batch(id: i64, pool: &Pool) -> Result<bool, Failure> {
    let p = pool.clone();
    atomic(pool, move |_tx| {
        Box::pin(async move {
            let row = CsvImport::objects()
                .where_(CsvImport::id.eq(id))
                .select_for_update()
                .first(&p)
                .await?;
            let Some(mut row) = row.filter(|r| r.status != Status::Done) else {
                return Ok(false);
            };
            if row.done_lines == 0 {
                row.problems.clear();
            }
            let table = tables::open(&row.target, &p).await?;
            let mut reader = csv::Reader::from_reader(row.csv.as_bytes());
            let columns = header(&table, reader.headers()?)?;
            let skip = usize::try_from(row.done_lines)?;
            let mut read = 0;
            for line in reader.records().skip(skip).take(BATCH) {
                read += 1;
                row.done_lines += 1;
                let number = line
                    .as_ref()
                    .ok()
                    .and_then(|l| l.position())
                    .map(|p| p.line());
                if let Err(why) = insert_line(&table, &columns, line, &p).await {
                    row.bad_lines += 1;
                    if row.problems.lines().count() < MAX_PROBLEMS {
                        let place = number.map(|n| format!("Line {n}: ")).unwrap_or_default();
                        row.problems += &format!("{place}{why}\n");
                    }
                }
            }
            row.status = if read < BATCH {
                Status::Done
            } else {
                Status::Running
            };
            row.save(&p).await?;
            Ok(row.status == Status::Running)
        })
    })
    .await
}

/// The table's column for each name in the first line.
fn header(
    table: &DynModel,
    names: &csv::StringRecord,
) -> Result<Vec<&'static FieldSchema>, Failure> {
    names
        .iter()
        .map(|name| {
            let name = name.trim();
            table
                .columns()
                .find(|c| c.name == name)
                .ok_or_else(|| format!("the table has no column `{name}`").into())
        })
        .collect()
}

async fn insert_line(
    table: &DynModel,
    columns: &[&FieldSchema],
    line: csv::Result<csv::StringRecord>,
    pool: &Pool,
) -> Result<(), Failure> {
    let line = line?;
    let mut values = Map::new();
    for (column, text) in columns.iter().zip(&line) {
        values.insert(
            column.name.to_owned(),
            table.value_from_text(column.name, text)?,
        );
    }
    table.insert(&values, pool).await?;
    Ok(())
}

async fn build(id: i64, pool: &Pool) -> Result<(), JobError> {
    let Some(mut summary) = Summary::objects()
        .where_(Summary::id.eq(id))
        .first(pool)
        .await
        .map_err(JobError::Store)?
    else {
        return Ok(());
    };
    let built = replace_lines(&summary, pool).await;
    summary.problem = built
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    if built.is_ok() {
        summary.built_at = Some(chrono::Utc::now());
    }
    summary.save(pool).await.map_err(JobError::Store)?;
    built.map_err(retry)
}

async fn replace_lines(summary: &Summary, pool: &Pool) -> Result<(), Failure> {
    let id = summary.id.require()?;
    let table = tables::open(&summary.source, pool).await?;
    let mut lines = totals(&table, summary, pool)
        .await?
        .into_iter()
        .map(|group| line(id, &summary.group_column, group))
        .collect::<Result<Vec<_>, _>>()?;
    let p = pool.clone();
    atomic(pool, move |_tx| {
        Box::pin(async move {
            SummaryLine::objects()
                .where_(SummaryLine::summary.eq(id))
                .delete_on(&p)
                .await?;
            SummaryLine::bulk_insert(&mut lines, &p).await?;
            Ok::<_, ExecError>(())
        })
    })
    .await?;
    Ok(())
}

async fn totals(
    table: &DynModel,
    summary: &Summary,
    pool: &Pool,
) -> Result<Vec<HashMap<String, SqlValue>>, Failure> {
    let groups = table
        .objects()
        .values(&[&summary.group_column])
        .annotate("wh_rows", count_all())
        .annotate("wh_total", sum(&summary.value_column))
        .annotate("wh_average", avg(&summary.value_column))
        .order_by(&[(&summary.group_column, false)])
        .limit(MAX_GROUPS + 1)
        .fetch(pool)
        .await
        .map_err(|e: DynModelError| e.to_string())?;
    if i64::try_from(groups.len())? > MAX_GROUPS {
        return Err(format!(
            "`{}` has more than {MAX_GROUPS} values",
            summary.group_column
        )
        .into());
    }
    Ok(groups)
}

fn line(
    summary: i64,
    column: &str,
    mut group: HashMap<String, SqlValue>,
) -> Result<SummaryLine, Failure> {
    let mut take = |name: &str| group.remove(name).unwrap_or(SqlValue::Null);
    Ok(SummaryLine {
        id: Auto::Unset,
        summary: ForeignKey::new(summary),
        group_value: words(take(column)),
        row_count: match take("wh_rows") {
            SqlValue::I64(n) => n,
            other => return Err(format!("no count but {other:?}").into()),
        },
        total: match take("wh_total") {
            SqlValue::I64(n) => Some(n.into()),
            SqlValue::Decimal(d) => Some(d),
            SqlValue::F64(f) => Decimal::from_f64(f),
            _ => None,
        },
        average: match take("wh_average") {
            SqlValue::F64(f) => Some(f),
            _ => None,
        },
    })
}

/// A group's value as text; `None` for NULL.
fn words(value: SqlValue) -> Option<String> {
    Some(match value {
        SqlValue::Null => return None,
        SqlValue::String(s) => s,
        SqlValue::I64(n) => n.to_string(),
        SqlValue::F64(n) => n.to_string(),
        SqlValue::Bool(b) => if b { "yes" } else { "no" }.to_owned(),
        SqlValue::Date(d) => d.to_string(),
        SqlValue::DateTime(d) => d.to_rfc3339(),
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::Uuid(u) => u.to_string(),
        other => format!("{other:?}"),
    })
}

async fn refresh(ctx: &JobCtx, pool: &Pool) -> Result<(), JobError> {
    let all = Summary::objects()
        .fetch(pool)
        .await
        .map_err(JobError::Store)?;
    for summary in all {
        let summary = summary
            .id
            .require()
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        ctx.enqueue(
            &BuildSummary { summary },
            Dispatch::now().unique(key("wh_summary", summary)?),
        )
        .await?;
    }
    Ok(())
}

/// One waiting or running job for each row, however often someone clicks.
///
/// # Errors
/// Never for these names; the type asks for it.
pub fn key(what: &str, id: i64) -> Result<UniqueKey, JobError> {
    UniqueKey::new(format!("{what}:{id}"))
}
