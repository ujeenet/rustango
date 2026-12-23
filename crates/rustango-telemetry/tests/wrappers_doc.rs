//! The blocks of `docs/telemetry.md` about the wrappers that
//! `examples/wrappers` does not have. `telemetry_doc.rs` compares the texts.

#![cfg(all(
    feature = "sqlite",
    feature = "tenancy",
    feature = "jobs",
    feature = "email"
))]
#![allow(dead_code)]

use std::sync::Arc;

use axum::Extension;
use rustango::email::Mailer;
use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry as _, JobSink as _, TenantJobs};
use rustango::manage::Cli;
use rustango::tenancy::extractors::TenantScope;
use rustango_telemetry::{task, traced_mailer, traced_queue, TracedQueue};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SendWelcome {
    user: i64,
}

impl Job for SendWelcome {
    const NAME: &'static str = "send_welcome";

    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

fn with_jobs() -> Cli {
    Cli::new().jobs(|init| async move {
        DatabaseJobQueue::ensure_table(init.pool()).await?;
        let queue = traced_queue(DatabaseJobQueue::new(init.pool().clone()));
        queue.register::<SendWelcome>().await;
        Ok(queue)
    })
}

async fn sign_up(
    Extension(queue): Extension<Arc<TracedQueue<DatabaseJobQueue>>>,
) -> Result<(), JobError> {
    queue.dispatch(&SendWelcome { user: 7 }).await
}

async fn register_for_tenants(jobs: &TenantJobs) {
    traced_queue(jobs.clone()).register::<SendWelcome>().await;
}

async fn sign_up_at_a_tenant(
    Extension(jobs): Extension<TenantJobs>,
    tenant: TenantScope,
) -> Result<(), JobError> {
    traced_queue(jobs.on(&tenant))
        .dispatch(&SendWelcome { user: 7 })
        .await
}

fn with_mailer<M: Mailer>(mailer: M) -> Cli {
    Cli::new().mailer(traced_mailer(Arc::new(mailer)))
}

async fn resize_all() -> Result<(), std::io::Error> {
    Ok(())
}

async fn in_the_background() {
    tokio::spawn(task("resize_all", resize_all()));
}
