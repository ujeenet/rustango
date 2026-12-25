//! Standalone worker, multi-tenant: runs every active tenant's jobs.
//!
//! Scaffolded by `manage make:worker CommerceWorker`, then filled in.
//! `TenantJobs` is the same one the server runs, so the worker and the
//! server cannot disagree about which job types exist. A tenant
//! provisioned later gets workers without a restart.
//!
//! The soak runs one beside each web process on PostgreSQL and MySQL, so
//! two processes compete for the same rows, and kills it in the middle.

use std::sync::Arc;

use platform_commerce_saas::commerce::job_pool;
use platform_commerce_saas::Db;
use rustango::tenancy::TenantPools;

// As in the server: `init()` sets up the logs, and traces the jobs.
#[rustango::main(logging = false)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let _telemetry = rustango_telemetry::init()?;

    let url = rustango::env::database_url_from_env()
        .map_err(|e| format!("{e}. Set it in your shell, or copy '.env.example' to '.env'."))?;

    // `TenantPools` needs the typed pool; `Db` is whichever backend this
    // build selected, fixed at compile time.
    let typed = rustango::sql::DbPool::<Db>::connect(&url).await?;
    // The server's sizing, read from the library so the two cannot disagree.
    let pools = Arc::new(
        TenantPools::<Db>::new(typed).config(platform_commerce_saas::pool_config_from_env()),
    );

    let running = job_pool::tenant_jobs().await.start(pools).await?;
    tracing::info!("worker running every active tenant's jobs");

    // SIGINT *and* SIGTERM: `docker stop` sends the latter.
    rustango::server::shutdown::shutdown_signal().await;

    tracing::info!("signal received, draining every tenant's jobs");
    running.shutdown().await;
    Ok(())
}
