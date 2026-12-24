//! The site, the job workers and the command `setup`.

// Making a tenant is one deep future; the default limit (128) is too low.
#![recursion_limit = "256"]

use warehouse_console::{commands, jobs, tables, urls};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[rustango::main]
async fn main() -> std::process::ExitCode {
    if let Err(e) = run().await {
        eprintln!("Error: {e}");
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    tables::console()?.install()?;
    rustango::manage::Cli::new()
        .tenancy()
        .api(urls::api()?)
        .with_health()
        .tenant_jobs(jobs::workers().await?)
        .with_settings_from_env()
        .command(
            "setup",
            "Make the three tenants and their users",
            commands::setup,
        )
        .run()
        .await
}
