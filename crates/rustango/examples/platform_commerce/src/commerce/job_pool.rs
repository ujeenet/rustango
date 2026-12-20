//! Which pool a job runs on: the one registered at boot.
//!
//! Not a twin: the SaaS app takes the pool from the tenant's worker.

use std::sync::OnceLock;

use rustango::jobs::{JobCtx, JobError};
use rustango::sql::Pool;

static POOL: OnceLock<Pool> = OnceLock::new();

/// Make the pool reachable from a job's `run_with`. Call once at boot.
pub fn register_pool(pool: Pool) {
    tracing::info!(dialect = pool.dialect().name(), "job pool registered");
    let _ = POOL.set(pool);
}

/// The registered pool.
pub fn pool_of(_payload_tenant: &str, _ctx: &JobCtx) -> Result<Pool, JobError> {
    POOL.get()
        .cloned()
        .ok_or_else(|| JobError::Fatal("no job pool registered".into()))
}
