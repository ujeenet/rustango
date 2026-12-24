//! What happened to the jobs: the numbers the soak balances after a crash.
//!
//! **Twin file**, identical in `platform_commerce_saas`. Reads only, over
//! the job tables, the run history and `ShipmentEvent`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::response::Json;
use rustango::core::SqlValue;
use rustango::jobs::{DatabaseJobQueue, Job, JobId, RunFilter, RunOutcome};
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::RustangoError;
use serde::Deserialize;
use serde_json::{json, Value};

use super::jobs::{FatalProbe, FlakyPaymentCapture};
use super::models::ShipmentEvent;

/// Pages of history one ledger reads at most (500 runs each).
const MAX_PAGES: usize = 100;

/// `rustango-schedules` always keeps its next tick queued: never work left over.
const CLOCK: &str = "sched:clock";

/// A queued or running job, in rustango's own table.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_jobs",
    app = "commerce",
    access = "never",
    managed = false
)]
pub struct LiveJob {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub name: String,
    pub attempt: i32,
    pub locked_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A dead job, in rustango's own table.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_jobs_failed",
    app = "commerce",
    access = "never",
    managed = false
)]
pub struct DeadJob {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub job_id: i64,
    pub name: String,
    pub payload: Value,
    pub attempts: i32,
    pub failed_at: chrono::DateTime<chrono::Utc>,
}

/// From when the ledger counts, in seconds since 1970; all of it without.
#[derive(Deserialize)]
pub struct Since {
    #[serde(default)]
    pub since: i64,
}

/// Jobs waiting for a worker; a running job is not one of them.
pub async fn waiting(pool: &Pool) -> Result<i64, RustangoError> {
    Ok(LiveJob::objects()
        .exclude("name", CLOCK)
        .filter("locked_at__isnull", true)
        .count(pool)
        .await?)
}

/// Counts of waiting, running and dead jobs, and every dead job whose
/// `attempts` differs from its rows in the run history.
pub async fn ledger(pool: &Pool, from: Since) -> Result<Json<Value>, RustangoError> {
    let now = chrono::Utc::now();
    let since = chrono::DateTime::from_timestamp(from.since, 0).unwrap_or(now);
    let live = LiveJob::objects()
        .exclude("name", CLOCK)
        .fetch(pool)
        .await?;
    let running: Vec<Value> = live
        .iter()
        .filter_map(|j| {
            let locked = j.locked_at?;
            Some(json!({
                "id": j.id.get(), "name": j.name,
                "locked_secs": (now - locked).num_seconds(),
            }))
        })
        .collect();

    // `<row id>-<time>`: the dead table keeps the row id.
    let mut runs: HashMap<i64, i32> = HashMap::new();
    let mut lost = 0_u64;
    let mut complete = true;
    for outcome in [RunOutcome::Retry, RunOutcome::Failed, RunOutcome::Lost] {
        let mut filter = RunFilter::new().outcome(outcome).since(since).limit(500);
        for page_no in 0.. {
            if page_no == MAX_PAGES {
                complete = false;
                break;
            }
            let page = DatabaseJobQueue::runs(pool, &filter).await?;
            for run in &page.runs {
                let row = run.job.as_str().split('-').next().unwrap_or_default();
                if let Ok(row) = row.parse() {
                    *runs.entry(row).or_default() += 1;
                }
                lost += u64::from(outcome == RunOutcome::Lost);
            }
            let Some(next) = page.next else { break };
            filter = filter.before(next);
        }
    }

    let mut dead: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut unbalanced = Vec::new();
    let died = DeadJob::objects().filter("failed_at__gte", since);
    for job in died.fetch(pool).await? {
        let recorded = runs.get(&job.job_id).copied().unwrap_or(0);
        if recorded != job.attempts {
            unbalanced.push(json!({
                "job": job.job_id, "name": job.name, "attempts": job.attempts,
                "runs": recorded, "failed_at": job.failed_at.timestamp(),
            }));
        }
        let order = job.payload.get("order_id").and_then(Value::as_i64);
        dead.entry(job.name).or_default().push(order.unwrap_or(0));
    }
    Ok(Json(json!({
        "waiting": live.len() - running.len(),
        "running": running,
        "dead": dead,
        "lost_runs": lost,
        "history_complete": complete,
        "unbalanced": unbalanced,
    })))
}

/// The orders the driver got a 202 for, 500 at most.
#[derive(Deserialize)]
pub struct Confirmed {
    pub orders: Vec<i64>,
}

/// Which of these orders lack what their jobs should have written, and
/// whether any row names another tenant.
pub async fn verify(
    pool: &Pool,
    tenant: &str,
    fail_ratio_pct: u8,
    body: Confirmed,
) -> Result<Json<Value>, RustangoError> {
    let ids = body.orders.iter().copied().map(SqlValue::I64).collect();
    let events = ShipmentEvent::objects()
        .filter("order_id__in", SqlValue::List(ids))
        .fetch(pool)
        .await?;
    let mut confirmed: HashMap<i64, u32> = HashMap::new();
    let mut captured: BTreeSet<i64> = BTreeSet::new();
    let mut foreign = 0_u32;
    for e in &events {
        foreign += u32::from(e.tenant_slug != tenant);
        let order = *e.order_id.key();
        match e.kind.as_str() {
            "confirmed" => *confirmed.entry(order).or_default() += 1,
            "captured" => {
                captured.insert(order);
            }
            _ => {}
        }
    }
    let fails = |id: &i64| FlakyPaymentCapture::always_fails(*id, fail_ratio_pct);
    let all = &body.orders;
    let pick =
        |f: &dyn Fn(&i64) -> bool| -> Vec<i64> { all.iter().copied().filter(|id| f(id)).collect() };
    Ok(Json(json!({
        "unconfirmed": pick(&|id| !confirmed.contains_key(id)),
        "uncaptured": pick(&|id| !fails(id) && !captured.contains(id)),
        "captured_but_must_fail": pick(&|id| fails(id) && captured.contains(id)),
        // At least once: a worker killed after its write runs the job again.
        "repeated": confirmed.values().filter(|n| **n > 1).count(),
        "foreign": foreign,
        // The orders whose jobs must be in the dead table.
        "must_die": {
            FlakyPaymentCapture::NAME: pick(&fails),
            FatalProbe::NAME: pick(&|id| id % 50 == 0),
        },
    })))
}

/// Job ids, as `enqueue` gave them out.
#[derive(Deserialize)]
pub struct Ids {
    pub ids: Vec<String>,
}

/// The newest run of each job: when it was due, started and ended, in ms.
pub async fn last_runs(pool: &Pool, body: Ids) -> Result<Json<Value>, RustangoError> {
    let ids: Vec<JobId> = body.ids.into_iter().map(JobId::from).collect();
    let runs = DatabaseJobQueue::last_runs(pool, &ids).await?;
    let out: serde_json::Map<String, Value> = runs
        .into_iter()
        .map(|(id, r)| {
            let run = json!({
                "outcome": r.outcome.as_str(),
                "attempt": r.attempt,
                "due_ms": r.due_at.map(|t| t.timestamp_millis()),
                "started_ms": r.started_at.timestamp_millis(),
                "finished_ms": r.finished_at.timestamp_millis(),
                "worker": r.worker,
            });
            (id.as_str().to_owned(), run)
        })
        .collect();
    Ok(Json(Value::Object(out)))
}

/// How many slow jobs to queue, how long each works, and on which queue.
#[derive(Deserialize)]
pub struct Slow {
    pub count: u32,
    pub millis: u64,
    #[serde(default)]
    pub queue: Option<String>,
}
