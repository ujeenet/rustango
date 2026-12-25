//! Which pool a job runs on: the one registered at boot.
//!
//! Not a twin: the SaaS app takes the pool from the tenant's worker.

use std::sync::OnceLock;
use std::time::Duration;

use rustango::jobs::{DatabaseJobQueue, JobCtx, JobError, JobRegistry as _, RunHistory};
use rustango::sql::Pool;

use super::jobs;
use super::schedules::{self, MinuteTick};

static POOL: OnceLock<Pool> = OnceLock::new();

/// Make the pool reachable from a job's `run_with`. Call once at boot.
pub fn register_pool(pool: Pool) {
    tracing::info!(dialect = pool.dialect().name(), "job pool registered");
    let _ = POOL.set(pool);
}

/// The queue the server and the worker both use, so they cannot disagree on
/// the job types, the history or when a dead worker's jobs are taken over.
///
/// # Errors
/// A job or schedule table that cannot be made or read.
pub async fn queue(pool: &Pool) -> Result<DatabaseJobQueue, Box<dyn std::error::Error>> {
    // The job handlers find the pool here.
    register_pool(pool.clone());
    DatabaseJobQueue::ensure_table(pool).await?;
    let queue = DatabaseJobQueue::with_workers(pool.clone(), jobs::workers())
        .poll_interval(Duration::from_millis(250))
        .reclaim_stuck_after(jobs::reclaim_after())
        .run_history(RunHistory::new());
    jobs::register_all(&queue).await;
    queue.register::<MinuteTick>().await;
    // Without it the queue logs a dead job as any other failure.
    queue
        .on_dead_letter(|dl| async move { jobs::log_dead_letter(None, &dl) })
        .await;
    schedules::schedules().install(&queue).await?;
    Ok(queue)
}

/// The registered pool.
pub fn pool_of(_payload_tenant: &str, _ctx: &JobCtx) -> Result<Pool, JobError> {
    POOL.get()
        .cloned()
        .ok_or_else(|| JobError::Fatal("no job pool registered".into()))
}
