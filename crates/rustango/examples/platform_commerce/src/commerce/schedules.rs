//! A job that starts every minute (`rustango-schedules`).
//!
//! Only the single-database app has it. The web process and each worker
//! install it, and still every minute starts one job.

use std::time::Duration;

use axum::response::Json;
use rustango::jobs::{Job, JobError};
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::RustangoError;
use rustango_schedules::{Outcome, Schedule, ScheduleRun, Schedules};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The shortest interval the crate takes.
const EVERY: Duration = Duration::from_secs(60);

/// What the schedule starts.
#[derive(Serialize, Deserialize)]
pub struct MinuteTick {}

impl Job for MinuteTick {
    const NAME: &'static str = "commerce:minute_tick";

    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// The schedules every process installs on its queue.
#[must_use]
pub fn schedules() -> Schedules {
    Schedules::new().task::<MinuteTick>().seed(
        "minute-tick",
        Schedule::every(EVERY),
        &MinuteTick {},
    )
}

/// Every due time and what became of it, oldest first.
pub async fn slots(pool: &Pool) -> Result<Json<Value>, RustangoError> {
    let rows = ScheduleRun::objects()
        .order_by(&[("id", false)])
        .fetch(pool)
        .await?;
    let slots: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "due": r.due_at.timestamp(),
                "queued": r.queued_at.timestamp(),
                "started": matches!(r.outcome, Outcome::Started),
                "outcome": format!("{:?}", r.outcome),
                "job": r.job_id,
            })
        })
        .collect();
    Ok(Json(
        json!({ "every_secs": EVERY.as_secs(), "slots": slots }),
    ))
}
