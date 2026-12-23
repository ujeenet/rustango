//! The background job.

use std::time::Duration;

use rustango::jobs::{Job, JobCtx, JobError, JobRegistry as _, TenantJobs};
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango_telemetry::traced_queue;
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;

use crate::models::Comment;

/// Tells the readers of an article that there is news. Sends no real mail.
#[derive(Serialize, Deserialize)]
pub struct SendNewsletter {
    pub article: i64,
}

impl Job for SendNewsletter {
    const NAME: &'static str = "send_newsletter";

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls the handler below".into()))
    }
}

/// The queue of every tenant, with what a worker does for each job.
pub async fn workers() -> TenantJobs {
    let jobs = TenantJobs::new();
    // Each run has a trace of its own, with a link to the request that sent it.
    let traced = traced_queue(jobs.clone());
    traced
        .register_with(|job: SendNewsletter, ctx: JobCtx| async move {
            let tenant = ctx
                .tenant()
                .ok_or_else(|| JobError::Fatal("not a tenant job".into()))?;
            let span = tracing::info_span!(
                "send_newsletter",
                tenant = %tenant.slug().slug,
                attempt = ctx.attempt()
            );
            send(&job, tenant.pool()).instrument(span).await
        })
        .await;
    jobs
}

async fn send(job: &SendNewsletter, pool: &Pool) -> Result<(), JobError> {
    let readers = Comment::objects()
        .where_(Comment::article.eq(job.article))
        .count(pool)
        .instrument(tracing::info_span!("count_readers"))
        .await
        .map_err(|e| JobError::Retryable(e.to_string()))?;
    // Stands in for the mail server.
    tokio::time::sleep(Duration::from_millis(120))
        .instrument(tracing::info_span!("send_mails", readers))
        .await;
    Ok(())
}
