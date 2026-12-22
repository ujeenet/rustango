//! `manage schedules sync`: the crate's migrations into the project.

use std::path::Path;

use rustango::manage::{CommandContext, CommandError};
use rustango::migrate::library::{Library, LibraryError, SyncReport};

/// The crate's engine v2 chain, app `sched`.
pub const MIGRATIONS: &[(&str, &str)] =
    rustango::embed_migrations!("migrations_v2/sched/migrations");

rustango::register_library!(MIGRATIONS);

/// Write the crate's migrations into the project around the migrations dir
/// `dir`, as `<project>/sched/migrations`. Commit them, then migrate.
///
/// # Errors
/// As [`Library::sync`].
pub fn sync_migrations(dir: &Path) -> Result<SyncReport, LibraryError> {
    Library::new(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        MIGRATIONS,
    )?
    .sync(dir)
}

const USAGE: &str = "usage: manage schedules sync [<migrations dir>]";

#[allow(clippy::unused_async)] // `register_command!` takes an async fn.
async fn command(mut ctx: CommandContext, args: Vec<String>) -> Result<(), CommandError> {
    let dir = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["sync"] => "migrations",
        ["sync", dir] if !dir.starts_with('-') => dir,
        _ => return Err(USAGE.into()),
    };
    let report = sync_migrations(Path::new(dir))?;
    let out = ctx.stdout();
    for path in &report.written {
        writeln!(out, "Wrote {}", path.display())?;
    }
    if report.marker_only {
        writeln!(out, "This project is on engine v1, and these files are for engine v2: run `dbmigrate adopt`, then sync again.")?;
        writeln!(
            out,
            "On MariaDB stay on engine v1: `makemigrations`, then `migrate` make the tables."
        )?;
    } else if report.written.is_empty() {
        writeln!(out, "{} is up to date.", report.folder.display())?;
    } else {
        writeln!(out, "Commit the files, then run `dbmigrate apply`.")?;
    }
    Ok(())
}

rustango::register_command!(
    "schedules",
    "Write the schedule tables' migrations into the project: `schedules sync`",
    command
);
