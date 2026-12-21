//! Writes the crate's own migrations, from its models:
//! `cargo run --example manage --features sqlite,postgres,mysql -- dbmigrate make --app sched`
//! in the crate's folder, with `DATABASE_URL=sqlite::memory:`.

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Names the crate, so the linker keeps its models.
    let _ = rustango_schedules::Schedules::new();
    rustango::manage::Cli::new()
        .migrations_dir("migrations_v2/migrations")
        .run()
        .await?;
    Ok(())
}
