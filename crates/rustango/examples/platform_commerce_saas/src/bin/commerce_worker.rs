//! Standalone worker, multi-tenant: runs every active tenant's jobs.
//!
//! Scaffolded by `manage make:worker CommerceWorker`, then filled in.
//! `TenantJobs` is the same one the server runs, so the worker and the
//! server cannot disagree about which job types exist. A tenant
//! provisioned later gets workers without a restart.
//!
//! Not wired into the soak's compose fleet today: the SaaS instances
//! run their workers in-process. It exists because a reader who wants a
//! separate worker tier needs to see how little the split takes.

use std::sync::Arc;

use platform_commerce_saas::commerce::job_pool;
use platform_commerce_saas::Db;
use rustango::tenancy::TenantPools;

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = dotenvy::dotenv();

    let url = std::env::var("DATABASE_URL").map_err(|_| {
        "missing env var 'DATABASE_URL'. Set it in your shell, or copy '.env.example' to '.env'."
    })?;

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
