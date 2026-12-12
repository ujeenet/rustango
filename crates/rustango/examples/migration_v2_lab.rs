//! Runs the public migration CLI against a disposable runbook project.
//! `tests/migrate_v2_k8s_tri.rs` runs [`lab`] as its replicas.

use rustango::manage::Cli;

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "qa_items")]
pub struct QaItem {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 64)]
    pub label: String,
    pub amount: i64,
    pub score: i64,
}

#[rustango::main]
async fn main() -> std::process::ExitCode {
    lab(std::env::args().skip(1).collect()).await
}

/// The CLI on `args`, with `config/` settings (`[migrate] boot` and the
/// rest), and the exit code a deploy reads.
pub async fn lab(args: Vec<String>) -> std::process::ExitCode {
    let cli = Cli::new().with_settings_from_env().with_health();
    let run = if std::env::var("MIGRATION_V2_LAB_TENANCY").as_deref() == Ok("1") {
        cli.tenancy().run_with_args(args).await
    } else {
        cli.run_with_args(args).await
    };
    match run {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            rustango::manage::exit_code(&*e)
        }
    }
}
