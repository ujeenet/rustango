//! Standalone worker: drains the job queue, serves no HTTP.
//!
//! Scaffolded by `manage make:worker CommerceWorker`, then filled in —
//! the template leaves the `register` calls as a comment on purpose,
//! because only the app knows its job types.
//!
//! **Filling them in is not optional.** A database-queue worker that
//! picks up a row whose `NAME` is not registered *in this process* logs
//! and returns without unlocking the row. The row is then stranded
//! until a `reclaim_stuck_jobs` sweep frees it — whereupon it is
//! picked up and stranded again — and it never appears in
//! `pending_count()`. The queue looks empty and drains nothing.
//!
//! Run beside the web process, or as its own container. The soak does
//! the latter for Postgres and MySQL, which is the only way to get two
//! processes competing for the same rows: `rustango_jobs` is claimed
//! with three different per-dialect strategies, and a single-process
//! queue exercises none of that contention.

use std::sync::Arc;

use platform_commerce::commerce::{job_pool, jobs};
use rustango::jobs::JobQueue as _;
use rustango::sql::Pool;

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();

    let url = rustango::env::database_url_from_env()
        .map_err(|e| format!("{e}. Set it in your shell, or copy '.env.example' to '.env'."))?;
    let pool = Pool::connect(&url).await?;

    // Every type the server can dispatch. See the module doc. A started
    // queue takes over the jobs of a killed worker itself.
    let queue = Arc::new(job_pool::queue(&pool).await?);

    queue.start().await;
    tracing::info!(
        registered = ?jobs::registered_job_names(),
        "worker draining"
    );

    // SIGINT *and* SIGTERM. `tokio::signal::ctrl_c()` alone is
    // SIGINT-only, so under `docker stop` the drain below never runs and
    // in-flight jobs are lost with nothing logged (#1409).
    rustango::server::shutdown::shutdown_signal().await;

    tracing::info!("signal received, draining in-flight jobs");
    queue.shutdown().await;
    Ok(())
}
