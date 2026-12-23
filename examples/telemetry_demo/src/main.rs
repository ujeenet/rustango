//! One binary, three jobs: the site (no arguments), the small `prices`
//! service, and the commands `setup` and `traffic`.

// Making a tenant is one deep future; the default limit (128) is too low.
#![recursion_limit = "256"]

use rustango_telemetry::Setup;
use telemetry_demo::{commands, jobs, prices, urls};

// `logging = false`: `init()` below sets up the logs.
#[rustango::main(logging = false)]
async fn main() -> std::process::ExitCode {
    if let Err(e) = run().await {
        eprintln!("Error: {e}");
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();

    // The second service has no database, so it starts before `Cli`.
    if std::env::args().nth(1).as_deref() == Some("prices") {
        // Only the site can reach it, so it joins the site's traces.
        let _telemetry = Setup::new().trust_callers(prices::CALLERS).init()?;
        return prices::serve().await;
    }

    // Keep the name: the value sends what is left when `run` ends.
    let _telemetry = rustango_telemetry::init()?;
    let jobs = jobs::workers().await;
    let site = urls::api()?.layer(axum::Extension(jobs.clone()));
    let mut cli = rustango::manage::Cli::new()
        .tenancy()
        .api(rustango_telemetry::trace(site));
    // The site only queues jobs. A process of its own runs them.
    if std::env::args().nth(1).as_deref() == Some("run-workers") {
        cli = cli.tenant_jobs(jobs);
    }
    cli.with_health()
        .with_settings_from_env()
        .command(
            "setup",
            "Make the two tenants and their articles",
            commands::setup,
        )
        .command(
            "traffic",
            "Visit the pages, again and again",
            commands::traffic,
        )
        .run()
        .await
}
