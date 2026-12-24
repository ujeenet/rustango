//! Which pool a job runs on: the one of the tenant whose worker runs it.
//!
//! Not a twin: the single-tenant app keeps one registered pool here.

use std::num::NonZeroUsize;
use std::time::Duration;

use rustango::jobs::{JobCtx, JobError, QueueLimits, QueueName, RunHistory, TenantJobs};
use rustango::sql::Pool;

use super::jobs;

/// The queue for slow work, apart from the one without a name.
///
/// # Panics
/// Never: the name is valid.
#[must_use]
pub fn bulk() -> QueueName {
    QueueName::new("bulk").expect("a valid queue name")
}

/// The tenant workers, with every job type and the dead-letter log.
///
/// Built here so the server and the standalone worker run the same set.
/// Another process's dispatch is found within `idle_poll_max`; the
/// server's own dispatches wake their tenant at once.
pub async fn tenant_jobs() -> TenantJobs {
    let at_most = |n| NonZeroUsize::new(n).unwrap_or(NonZeroUsize::MIN);
    let workers = jobs::workers();
    let tj = TenantJobs::new()
        .workers(at_most(workers))
        .per_tenant(at_most(2))
        // One slow job per tenant, on half of the workers.
        .queue(QueueLimits::new(bulk()).workers(at_most(workers / 2)))
        .reclaim_stuck_after(jobs::reclaim_after())
        .run_history(RunHistory::new())
        .idle_poll_max(Duration::from_secs(5));
    jobs::register_all(&tj).await;
    tj.on_dead_letter(|dl| async move {
        let tenant = dl.tenant.as_ref().map(|t| t.slug.clone());
        jobs::log_dead_letter(tenant.as_deref(), &dl);
    })
    .await;
    tj
}

/// The tenant worker's pool, if the payload names that same tenant.
///
/// Fatal on a mismatch: a payload for another tenant does not become
/// right by retrying, and writing it here would be a cross-tenant write.
pub fn pool_of(payload_tenant: &str, ctx: &JobCtx) -> Result<Pool, JobError> {
    let worker = ctx
        .tenant()
        .ok_or_else(|| JobError::Fatal("not a tenant worker".into()))?;
    if worker.slug().slug != payload_tenant {
        return Err(JobError::Fatal(format!(
            "payload is for tenant `{payload_tenant}`, worker is `{}`",
            worker.slug().slug
        )));
    }
    Ok(worker.pool().clone())
}
