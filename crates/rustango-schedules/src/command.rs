//! `manage schedules sync`: the crate's migrations into the project.

use std::path::Path;

use rustango::manage::{ArgError, ArgSpec, CommandContext, CommandError};
use rustango::migrate::library::{Library, LibraryError, SyncReport};
use rustango::sql::Pool;

/// The crate's engine v2 chain, app `sched`.
pub const MIGRATIONS: &[(&str, &str)] =
    rustango::embed_migrations!("migrations_v2/sched/migrations");

rustango::register_library!(MIGRATIONS);

/// Write the crate's migrations into the project around the migrations dir
/// `dir`, as `<project>/sched/migrations`. Commit them, then migrate. They
/// are engine v2 files: when the server behind `pool` has only engine v1
/// (MariaDB), none is written and `makemigrations` makes the tables.
///
/// # Errors
/// As [`Library::sync_on`].
pub async fn sync_migrations(dir: &Path, pool: &Pool) -> Result<SyncReport, LibraryError> {
    Library::new(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        MIGRATIONS,
    )?
    .sync_on(dir, pool)
    .await
}

const USAGE: &str = "schedules sync [<migrations dir>]";

async fn command(mut ctx: CommandContext, args: Vec<String>) -> Result<(), CommandError> {
    let args = ArgSpec::new(USAGE).positionals(2).parse(&args)?;
    if args.required(0)? != "sync" {
        return Err(ArgError::new(format!("usage: {USAGE}")).into());
    }
    let dir = args.positional(1).unwrap_or("migrations");
    let report = sync_migrations(Path::new(dir), ctx.pool()).await?;
    let out = ctx.stdout();
    for path in &report.written {
        writeln!(out, "Wrote {}", path.display())?;
    }
    if report.server_v1_only {
        writeln!(
            out,
            "This server does not run engine v2, so there are no files to write: \
             run `makemigrations`, then `migrate` to make the tables."
        )?;
    } else if report.marker_only {
        writeln!(out, "This project is on engine v1, and these files are for engine v2: run `dbmigrate adopt`, then sync again.")?;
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
