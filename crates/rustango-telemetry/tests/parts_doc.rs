//! The blocks of `docs/telemetry.md` about jobs and tasks that
//! `examples/tour` does not have. `telemetry_doc.rs` compares the texts.

#![cfg(all(feature = "sqlite", feature = "tenancy"))]
#![allow(dead_code)]

use std::sync::Arc;

use axum::Extension;
use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry as _, JobSink as _};
use rustango::manage::Cli;
use rustango_telemetry::task;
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
        let queue = DatabaseJobQueue::new(init.pool().clone());
        queue.register::<SendWelcome>().await;
        Ok(queue)
    })
}

async fn sign_up(Extension(queue): Extension<Arc<DatabaseJobQueue>>) -> Result<(), JobError> {
    queue.dispatch(&SendWelcome { user: 7 }).await
}

async fn resize_all() -> Result<(), std::io::Error> {
    Ok(())
}

async fn in_the_background() {
    tokio::spawn(task("resize_all", resize_all()));
}
