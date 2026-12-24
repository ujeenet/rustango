//! The shops, their admin, the job workers and the command `setup`.

// Making a tenant is one deep future; the default limit (128) is too low.
#![recursion_limit = "256"]

use rustango::config::Settings;
use warehouse_store::{api, commands, jobs, shop, tables};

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
    let mailer = rustango::email::from_settings(&Settings::load_from_env()?.mail)?;
    rustango::manage::Cli::new()
        .tenancy()
        .api(shop::pages()?.merge(api::api()?))
        .with_static("/static", "static")
        .with_csrf()
        .with_health()
        .tenant_jobs(jobs::workers(mailer).await?)
        .with_settings_from_env()
        .command(
            "setup",
            "Make the three shops and their users",
            commands::setup,
        )
        .run()
        .await
}
