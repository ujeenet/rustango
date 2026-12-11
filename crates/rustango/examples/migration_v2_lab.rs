//! Runs the public migration CLI against a disposable runbook project.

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
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::new().migrate_on_boot(true).with_health();
    if std::env::var("MIGRATION_V2_LAB_TENANCY").as_deref() == Ok("1") {
        cli.tenancy().run().await
    } else {
        cli.run().await
    }
}
