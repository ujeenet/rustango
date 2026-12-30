//! The `manage` command runner for rustango projects.
//!
//! [`run`] takes `argv` and dispatches to the right migration
//! function. Users drop a tiny `src/bin/manage.rs` binary into their
//! own project that imports their `#[derive(Model)]` structs (so
//! `inventory` registers them) and forwards argv to this runner:
//!
//! ```ignore
//! use rustango::sql::PgPool;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Bring user models into this binary so inventory sees them.
//!     use my_app::models::*;
//!
//!     let pool = PgPool::connect(&rustango::env::database_url_from_env()?).await?;
//!     let dir: &std::path::Path = "./migrations".as_ref();
//!     rustango::manage::migrate::run(&pool, dir, std::env::args().skip(1)).await?;
//!     Ok(())
//! }
//! ```
//!
//! UX: `cargo run -- migrate`,
//! `cargo run -- makemigrations [name]`, etc. The
//! framework owns the dispatcher; the user owns the entrypoint
//! (which must compile in their models). The split exists because
//! Rust links models per binary.
//!
//! ## Subcommands
//!
//! | command | what it does |
//! |---------|--------------|
//! | `makemigrations [name]` | Diff registry vs latest snapshot; write next file. |
//! | `makemigrations --empty <name>` | Write an empty scaffold for hand-authored data migrations. |
//! | `migrate` | Apply every pending migration. |
//! | `migrate <target>` | Forward-or-back to `<target>`. `zero` wipes everything. |
//! | `migrate --fake <name>` | Record `<name>` as applied without running it. |
//! | `downgrade [N]` | Step back N applied migrations (default 1); `--accept-data-loss` past a drop. |
//! | `showmigrations` / `status` | List migrations with `[X]`/`[ ]` applied marker. |
//! | `--help` / `-h` / `help` | Print usage. |

use std::io::Write;
use std::path::Path;

use crate::core::inventory;
use crate::sql::Pool;

use crate::migrate::ensure::{bootstrap_tables, BootstrapHolder};
use crate::migrate::file::{self, Migration, Operation};
use crate::migrate::runner;
use crate::migrate::MigrateError;
use crate::sql::connect_diagnosis::redact as redact_url;

#[cfg(feature = "cache")]
mod cache;
mod check;
mod db;
mod deploy_audit;
mod email;
pub(crate) mod fixtures;
mod flush;
mod generate;
mod info;
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
pub(crate) mod jobs;
mod make_views;
mod makemigrations;
mod migrate;
mod prune;
mod show;
mod showmigrations;
mod startapp;
mod template_check;

#[cfg(feature = "cache")]
use cache::*;
pub(crate) use check::*;
use db::*;
pub use deploy_audit::*;
use email::*;
pub(crate) use fixtures::*;
pub(crate) use flush::*;
use generate::*;
use info::*;
use makemigrations::*;
pub(crate) use migrate::*;
use prune::*;
#[cfg(feature = "tenancy")]
pub(crate) use prune::{
    audit_retention, check_prune_names, parse_prune_args, run_prune, PruneStop,
};
use show::*;
pub(crate) use showmigrations::*;
use startapp::*;
#[cfg(feature = "tenancy")]
pub(crate) use startapp::{write_startapp_files, write_startapp_report};
use template_check::*;

use crate::cli_args::{no_args, parse, ArgError, Spec};

pub(crate) use crate::migrate::ensure::{ensure_bootstrap_tables, ensure_tenant_bootstrap_tables};
pub(crate) use crate::migrate::fixture_values::*;
pub(crate) use crate::migrate::handwritten::file_path;
pub use crate::migrate::handwritten::{
    append_data_op, make_data_migration, make_data_migration_in_scope, make_empty,
    make_empty_in_scope,
};

/// Parse argv (no binary name) and dispatch to the right subcommand.
/// All output is written to stdout. Use [`run_with_writer`] when you
/// need to capture the output (tests, structured logging, custom UIs).
///
/// `dir` is the migrations directory (e.g. `./migrations`).
///
/// # Errors
/// Returns whatever the underlying migration function returns, plus
/// [`MigrateError::Validation`] for unknown subcommands or bad argv,
/// or [`MigrateError::Io`] if writing to stdout fails (broken pipe).
pub async fn run(
    pool: &Pool,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
) -> Result<(), MigrateError> {
    let mut stdout = std::io::stdout();
    run_with_writer(pool, dir, args, &mut stdout).await
}

/// Dispatch the verbs that need **no database at all**, before any pool is
/// built. Returns `None` when `args` names a verb that does need one, so the
/// caller falls through to [`run`].
///
/// `Cli::dispatch` must not construct a pool for every verb,
/// including `--help`. `Pool::connect_lazy` doesn't connect, but it *does*
/// validate the URL scheme against the enabled backend features — so a project
/// built for SQLite with a stale `postgres://` in the environment would
/// fail to print its own help text:
///
/// ```text
/// $ DATABASE_URL=postgres://… cargo run --features sqlite -- --help
/// Error: URL scheme `postgres` requires the `postgres` Cargo feature
/// ```
///
/// That bites exactly when help is most wanted — you changed backend and want
/// the verb list. None of these verbs read or write a database, so none of them
/// should care what `DATABASE_URL` says, or whether it is set at all.
/// `dir` is the migrations dir: help lists its project's engine verbs.
///
/// # Errors
/// Whatever the dispatched verb returns.
pub fn run_pool_free<W: Write>(
    args: &[String],
    dir: &Path,
    writer: &mut W,
) -> Option<Result<(), MigrateError>> {
    let cmd = args.first().map_or("", String::as_str);
    let plain = || no_args(&args[1..], cmd).map_err(MigrateError::from);
    let done = match cmd {
        "" | "--help" | "-h" | "help" => print_help(writer, dir).map_err(Into::into),
        "version" | "--version" => plain().and_then(|()| version_cmd(writer)),
        "docs" => plain().and_then(|()| docs_cmd(writer)),
        "db:info" => plain().and_then(|()| db_info_cmd(writer)),
        // Code generators: they read the model registry and write files.
        "startapp" => startapp(&args[1..], writer),
        c if MAKE_VERBS.contains(&c) => make_cmd(c, &args[1..], writer, compiled_feature),
        "showurls" => showurls_cmd(&args[1..], writer),
        "showmodels" => showmodels_cmd(&args[1..], writer),
        "check" if args[1..].iter().any(|a| a == "--settings") => {
            check_settings_cmd(&args[1..], writer)
        }
        "check" if args[1..].iter().any(|a| a == "--templates") => {
            check_templates_cmd(&args[1..], writer)
        }
        _ => return None,
    };
    Some(answer_help(done, writer))
}

/// `--help` on any verb ends well: print the usage it came back with.
fn answer_help<W: Write>(done: Result<(), MigrateError>, w: &mut W) -> Result<(), MigrateError> {
    match done {
        Err(MigrateError::Usage(e)) if e.is_help() => Ok(writeln!(w, "{e}")?),
        done => done,
    }
}

/// Same as [`run`] but writes user-facing output to `writer`. Useful
/// for tests (`Vec<u8>`), captured logs, or piping the dispatcher's
/// output through a custom formatter.
///
/// # Errors
/// As [`run`] — including [`MigrateError::Io`] from any failed
/// `writer.write` (the writer's surface).
pub async fn run_with_writer<W: Write + Send>(
    pool: &Pool,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
    writer: &mut W,
) -> Result<(), MigrateError> {
    run_with_writer_for(
        crate::migrate::v2::cli::Route::<crate::migrate::v2::cli::NoFleet>::Single(pool),
        dir,
        args,
        writer,
        &[crate::cli_verbs::SINGLE_DB_VERBS],
    )
    .await
}

/// [`run_with_writer`], hinting an unknown verb from `verbs`: the tenancy
/// CLI falls through here with its own verbs too, and its fleet as `route`.
pub(crate) async fn run_with_writer_for<W: Write + Send, F: crate::migrate::v2::cli::Fleet>(
    route: crate::migrate::v2::cli::Route<'_, F>,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
    writer: &mut W,
    verbs: &[&[&str]],
) -> Result<(), MigrateError> {
    let mut args: Vec<String> = args.into_iter().collect();
    // `--table-lock-timeout` goes with every verb that migrates.
    let flag = crate::migrate::take_table_lock_flag(&mut args)?;
    let run = Box::pin(dispatch_verb(route, dir, args, &mut *writer, verbs));
    let done = match flag {
        Some(t) => crate::migrate::with_table_lock_timeout(t, run).await,
        None => run.await,
    };
    answer_help(done, writer)
}

/// The verbs that take no arguments.
const NO_ARG_VERBS: &[&str] = &[
    "showmigrations",
    "status",
    "about",
    "docs",
    "version",
    "--version",
    "db:info",
    "createeventstable",
];

async fn dispatch_verb<W: Write + Send, F: crate::migrate::v2::cli::Fleet>(
    route: crate::migrate::v2::cli::Route<'_, F>,
    dir: &Path,
    args: Vec<String>,
    writer: &mut W,
    verbs: &[&[&str]],
) -> Result<(), MigrateError> {
    let cmd = args.first().map_or("", String::as_str);
    if crate::cli_verbs::ENGINE_V1_VERBS.contains(&cmd) {
        crate::cli_verbs::require_v1_for(&args, dir)?;
    }
    let pool = &route.pool();
    // These would ignore a mistyped flag, `createeventstable` even `--help`.
    if NO_ARG_VERBS.contains(&cmd) {
        no_args(&args[1..], cmd)?;
    }

    match cmd {
        "" | "--help" | "-h" | "help" => {
            print_help(writer, dir)?;
            Ok(())
        }
        "makemigrations" => makemigrations(dir, &args[1..], writer),
        "dbmigrate" => {
            crate::migrate::boxed(|| crate::migrate::v2::cli::run(route, dir, &args[1..], writer))
                .await
        }
        "migrate" => crate::migrate::boxed(|| migrate(pool, dir, &args[1..], writer)).await,
        "downgrade" => crate::migrate::boxed(|| downgrade(pool, dir, &args[1..], writer)).await,
        "showmigrations" | "status" => {
            crate::migrate::boxed(|| showmigrations(pool, dir, writer)).await
        }
        "sqlmigrate" => sqlmigrate_cmd(pool, dir, &args[1..], writer),
        "forget-pending" => {
            crate::migrate::boxed(|| forget_pending_cmd(pool, dir, &args[1..], writer)).await
        }
        "startapp" => startapp(&args[1..], writer),
        "add-data-op" => add_data_op_cmd(dir, &args[1..], writer),
        c if MAKE_VERBS.contains(&c) => make_cmd(c, &args[1..], writer, compiled_feature),
        "about" => crate::migrate::boxed(|| about_cmd(pool, writer)).await,
        "check" => crate::migrate::boxed(|| check_cmd(pool, dir, &args[1..], writer)).await,
        "docs" => docs_cmd(writer),
        "version" | "--version" => version_cmd(writer),
        "db:dump" => db_dump_cmd(&args[1..]),
        "db:restore" => db_restore_cmd(&args[1..], writer),
        "db:info" => db_info_cmd(writer),
        "dumpdata" => {
            crate::migrate::boxed(|| dumpdata_cmd(pool, &args[1..], DataScope::All, writer)).await
        }
        "loaddata" => {
            crate::migrate::boxed(|| loaddata_cmd(pool, &args[1..], DataScope::All, writer)).await
        }
        "showurls" => showurls_cmd(&args[1..], writer),
        "showmodels" => showmodels_cmd(&args[1..], writer),
        // Bootstrap an AdminUser row for projects
        // using `admin::Builder::with_session_auth`. Only compiled
        // when the `admin` feature is on; without it, fall through
        // to the unknown-subcommand error.
        #[cfg(feature = "admin")]
        "create-admin" => {
            crate::migrate::boxed(|| crate::admin::create_admin_cmd(pool, &args[1..], writer)).await
        }
        #[cfg(feature = "admin")]
        "reset-password" => {
            crate::migrate::boxed(|| crate::admin::reset_password_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "admin")]
        "change-password" => {
            crate::migrate::boxed(|| crate::admin::change_password_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "admin")]
        "set-admin-active" => {
            crate::migrate::boxed(|| crate::admin::set_admin_active_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "admin-staff")]
        "create-admin-role" => {
            crate::migrate::boxed(|| crate::admin::create_admin_role_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "admin-staff")]
        "grant-admin-role" => {
            crate::migrate::boxed(|| crate::admin::grant_admin_role_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "admin-staff")]
        "revoke-admin-role" => {
            crate::migrate::boxed(|| crate::admin::revoke_admin_role_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "admin-staff")]
        "list-admin-roles" => {
            crate::migrate::boxed(|| crate::admin::list_admin_roles_cmd(pool, &args[1..], writer))
                .await
        }
        #[cfg(feature = "tenancy")]
        "clear-builtin-grants" => {
            crate::migrate::boxed(|| clear_builtin_grants_cmd(pool, &args[1..], writer)).await
        }
        #[cfg(all(feature = "admin", feature = "totp"))]
        "reset-admin-totp" => {
            crate::migrate::boxed(|| crate::admin::reset_admin_totp_cmd(pool, &args[1..], writer))
                .await
        }
        "flush" => {
            crate::migrate::boxed(|| flush_cmd(pool, &args[1..], FlushScope::All, writer)).await
        }
        // Bulk pruning of stale rows from `Prunable` models.
        "prune" => crate::migrate::boxed(|| prune_cmd(pool, &args[1..], writer)).await,
        "audit-cleanup" => {
            crate::migrate::boxed(|| audit_cleanup_cmd(pool, &args[1..], writer)).await
        }
        // Purges expired entries from a DatabaseCache-backed
        // table. Works for any
        // table written by `cache::DatabaseCache`, including the
        // sessions-backend table.
        #[cfg(feature = "cache")]
        verb @ ("clear-cache" | "clearsessions") => {
            crate::migrate::boxed(|| clear_cache_cmd(pool, verb, &args[1..], writer)).await
        }
        // Idempotent `CREATE TABLE IF NOT EXISTS` for DatabaseCache.
        #[cfg(feature = "cache")]
        "createcachetable" | "create-cache-table" => {
            crate::migrate::boxed(|| createcachetable_cmd(pool, &args[1..], writer)).await
        }
        #[cfg(not(feature = "cache"))]
        verb @ ("clear-cache" | "clearsessions" | "createcachetable" | "create-cache-table") => {
            Err(MigrateError::Validation(format!(
                "`{verb}` needs the `cache` feature on rustango"
            )))
        }
        // The table a `ClusterEventBus::table` writes to.
        #[cfg(feature = "sse")]
        "createeventstable" => {
            crate::http::sse::ensure_events_table(pool)
                .await
                .map_err(|e| MigrateError::during("createeventstable", std::io::Error::other(e)))?;
            writeln!(
                writer,
                "createeventstable: ensured table rustango_events exists"
            )?;
            Ok(())
        }
        #[cfg(not(feature = "sse"))]
        "createeventstable" => Err(MigrateError::Validation(
            "`createeventstable` needs the `sse` feature on rustango".to_owned(),
        )),
        "sendtestemail" => crate::migrate::boxed(|| sendtestemail_cmd(&args[1..], writer)).await,
        #[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
        "reseal-jobs" => {
            crate::migrate::boxed(|| jobs::reseal_jobs_cmd(pool, &args[1..], writer)).await
        }
        // `inspectdb` is tri-dialect: PG + MySQL via
        // `information_schema`, SQLite via `PRAGMA table_info` +
        // `sqlite_master`. Dispatch happens inside `inspectdb_cmd`.
        "inspectdb" => {
            crate::migrate::boxed(|| {
                crate::migrate::inspectdb::inspectdb_cmd(pool, &args[1..], writer)
            })
            .await
        }
        other => Err(MigrateError::Validation(crate::cli_verbs::unknown_verb(
            other, verbs,
        ))),
    }
}

/// The `make:*` verbs, the same in a tenancy project's help.
pub(crate) fn print_make_help<W: Write>(w: &mut W) -> std::io::Result<()> {
    writeln!(
        w,
        "  make:viewset <Name> [--model <Model>] [--tenant | --no-tenant]"
    )?;
    writeln!(
        w,
        "    --tenant emits a `ViewSet::for_model(...).tenant_router(...)`"
    )?;
    writeln!(
        w,
        "    shape that resolves a per-request connection via `Tenant`"
    )?;
    writeln!(
        w,
        "    instead of baking a pool at mount time (required for tenancy)."
    )?;
    writeln!(
        w,
        "    Auto-detected from Cargo.toml when the rustango dep enables"
    )?;
    writeln!(
        w,
        "    `tenancy` — pass `--no-tenant` to override the auto-detection."
    )?;
    writeln!(w, "  make:views <Model> [--tenant | --no-tenant]")?;
    writeln!(
        w,
        "    The five HTML pages of a model (list, detail, create, update,"
    )?;
    writeln!(
        w,
        "    delete) with their templates. Writes need a login. Mounts them."
    )?;
    writeln!(w, "  make:api_routes <app> [--tenant]")?;
    writeln!(
        w,
        "    Scaffold src/<app>/api_routes.rs — the per-app composer that"
    )?;
    writeln!(
        w,
        "    merges every viewset's router into a single Router<()>."
    )?;
    writeln!(w, "  make:serializer <Name> [--model <Model>]")?;
    writeln!(w, "  make:form <Name>")?;
    writeln!(w, "  make:job <Name>")?;
    writeln!(w, "  make:scheduled <Name>")?;
    writeln!(w, "  make:worker <Name>")?;
    writeln!(w, "  make:notification <Name>")?;
    writeln!(w, "  make:middleware <Name>")?;
    writeln!(w, "  make:test <Name>")?;
    writeln!(
        w,
        "      Scaffold a single source file with the chosen shape."
    )?;
    writeln!(
        w,
        "      Writes to src/<snake_name>.rs (skips if exists).\n"
    )?;
    Ok(())
}

/// The verbs that act on the one database, or a tenancy project's registry;
/// both helps print them.
pub(crate) fn print_shared_help<W: Write>(w: &mut W) -> std::io::Result<()> {
    writeln!(w, "  about")?;
    writeln!(w, "      Print framework version, registered models/apps,")?;
    writeln!(w, "      and detected backend configuration.\n")?;
    #[cfg(feature = "cache")]
    {
        writeln!(w, "  clear-cache [--table <name>]")?;
        writeln!(w, "      (alias: clearsessions)")?;
        writeln!(
            w,
            "      Purge expired rows from a DatabaseCache-backed table."
        )?;
        writeln!(w, "      Default table: rustango_cache.\n")?;
        writeln!(w, "  createcachetable [--table <name>]")?;
        writeln!(w, "      (alias: create-cache-table)")?;
        writeln!(
            w,
            "      Idempotent CREATE TABLE IF NOT EXISTS for DatabaseCache."
        )?;
        writeln!(w, "      Default table: rustango_cache. Safe to re-run.\n")?;
    }
    #[cfg(feature = "sse")]
    {
        writeln!(w, "  createeventstable")?;
        writeln!(
            w,
            "      Create rustango_events for ClusterEventBus::table. Safe to re-run.\n"
        )?;
    }
    writeln!(
        w,
        "  sendtestemail --to <addr> [--from <addr>] [--subject <text>]"
    )?;
    writeln!(
        w,
        "      Send a test message through the [mail] backend (console / memory /"
    )?;
    writeln!(
        w,
        "      null / smtp). Use to verify SMTP credentials before deploy.\n"
    )?;
    writeln!(w, "  showmodels [--format plain|json] [--app <label>]")?;
    writeln!(
        w,
        "      Print every model registered via #[derive(Model)] + inventory."
    )?;
    writeln!(
        w,
        "      Confirms registration / debugs missing-model surprises.\n"
    )?;
    writeln!(w, "  showurls [--format plain|json]")?;
    writeln!(
        w,
        "      Print every named URL pattern registered via `register_url!`."
    )?;
    writeln!(
        w,
        "      Useful for debugging routing + auditing `{{% url %}}` references.\n"
    )?;
    writeln!(
        w,
        "  db:dump [--out <file>] [--data-only|--schema-only] [--no-owner]"
    )?;
    writeln!(
        w,
        "      Run pg_dump against the app's database. Default: prints SQL to"
    )?;
    writeln!(
        w,
        "      stdout (omit --out to pipe). --data-only / --schema-only"
    )?;
    writeln!(
        w,
        "      mirror pg_dump's flags. --no-owner skips OWNER lines.\n"
    )?;
    writeln!(w, "  db:restore <file> [--clean --yes]")?;
    writeln!(
        w,
        "      Run psql against the app's database with `\\i <file>`, in one transaction. With"
    )?;
    writeln!(
        w,
        "      --clean, prepend a `DROP SCHEMA public CASCADE; CREATE SCHEMA public;`"
    )?;
    writeln!(
        w,
        "      so the restore lands on a clean database; --yes confirms the drop.\n"
    )?;
    writeln!(w, "  db:info")?;
    writeln!(
        w,
        "      Print the resolved DB URL (password redacted), detected"
    )?;
    writeln!(w, "      backend, and which backend Cargo features are")?;
    writeln!(w, "      compiled in. Read-only — does not connect.\n")?;
    writeln!(w, "  inspectdb [--schema <name>] [--table <name>]")?;
    writeln!(
        w,
        "      Connect to the app's database and emit `#[derive(Model)]`"
    )?;
    writeln!(
        w,
        "      source for every base table in `--schema` (default `public`)."
    )?;
    writeln!(w, "      Pipe to a file the user reviews + edits. Adopts")?;
    writeln!(w, "      rustango against an existing database")?;
    writeln!(w, "      without rewriting it.\n")?;
    writeln!(w, "  dbshell")?;
    writeln!(
        w,
        "      Open the database's own client on the app's database.\n"
    )?;
    writeln!(w, "  docs")?;
    writeln!(
        w,
        "      Open docs.rs/rustango in the default browser. Set \
         RUSTANGO_NO_BROWSER to just print the URL.\n"
    )?;
    writeln!(w, "  version | --version")?;
    writeln!(w, "      Print the rustango framework version.\n")?;
    Ok(())
}

/// The help; the migration verbs follow the engine of the project around `dir`.
fn print_help<W: Write>(w: &mut W, dir: &Path) -> std::io::Result<()> {
    writeln!(w, "rustango::manage — migration and admin command runner\n")?;
    writeln!(w, "USAGE:")?;
    writeln!(w, "  manage <COMMAND> [args]\n")?;
    writeln!(w, "COMMANDS:")?;
    if crate::migrate::ProjectEngine::is_v2_project(dir) {
        print_v2_migration_help(w)?;
    } else {
        print_v1_migration_help(w)?;
    }
    writeln!(
        w,
        "  check [--deploy | --settings | --templates [--dir <path>]...]"
    )?;
    writeln!(
        w,
        "      Run system audits — pending migrations, missing models, common"
    )?;
    writeln!(
        w,
        "      misconfigurations. With --deploy: production hardening checks."
    )?;
    writeln!(
        w,
        "      With --settings: where each setting comes from, reading config/\n      for the RUSTANGO_ENV tier (no database)."
    )?;
    writeln!(
        w,
        "      With --templates: load the built-in templates and templates/ (or\n      each --dir); report syntax errors and unknown names (no database)."
    )?;
    writeln!(w, "      Exits non-zero on any error-level finding.\n")?;
    writeln!(w, "  flush [--yes] [--app <label>] [--model <name>]")?;
    writeln!(
        w,
        "      Wipe all rows from registered model tables. Schema + migrations"
    )?;
    writeln!(
        w,
        "      ledger stay intact. Without --yes, prints the planned"
    )?;
    writeln!(w, "      action and exits (no DB write).\n")?;
    writeln!(w, "  prune [--model <name>] [--except <name>] [--pretend]")?;
    writeln!(w, "      Bulk-delete stale rows from every Prunable model.")?;
    writeln!(
        w,
        "      --pretend counts matches without deleting; --model / --except"
    )?;
    writeln!(w, "      narrow the scope (repeatable).\n")?;
    #[cfg(feature = "admin")]
    {
        writeln!(
            w,
            "  create-admin <username> [--password-stdin | --generate] [--superuser]"
        )?;
        writeln!(
            w,
            "      Create an admin user; prompts for the password by default.\n"
        )?;
        writeln!(
            w,
            "  reset-password <username> | change-password <username>"
        )?;
        writeln!(
            w,
            "      Set an admin user's password; change-password checks the old one.\n"
        )?;
        writeln!(w, "  set-admin-active <username> --on|--off")?;
        writeln!(
            w,
            "      Turn an admin user off (ends their sessions) or back on.\n"
        )?;
    }
    #[cfg(feature = "tenancy")]
    {
        writeln!(w, "  clear-builtin-grants")?;
        writeln!(
            w,
            "      Empty the framework grant tables under GrantSource::replace.\n"
        )?;
    }
    #[cfg(feature = "admin-staff")]
    {
        writeln!(
            w,
            "  create-admin-role <name> [--perm <codename>]... | list-admin-roles [--user <username>]"
        )?;
        writeln!(
            w,
            "      Make a staff role with these permissions, or list the roles.\n"
        )?;
        writeln!(
            w,
            "  grant-admin-role <username> <role> | revoke-admin-role <username> <role>"
        )?;
        writeln!(
            w,
            "      Add an admin user to a staff role, or take them out.\n"
        )?;
    }
    #[cfg(all(feature = "admin", feature = "totp"))]
    {
        writeln!(w, "  reset-admin-totp <username>")?;
        writeln!(
            w,
            "      Remove an admin user's two-factor device (lost phone).\n"
        )?;
    }
    writeln!(w, "  audit-cleanup [--days <N> | --keep-last <N>] [--yes]")?;
    writeln!(
        w,
        "      Trim the audit log: entries older than N days, or all but the"
    )?;
    writeln!(
        w,
        "      N newest per row. N <= 0 deletes everything and needs --yes.\n"
    )?;
    #[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
    {
        writeln!(w, "  reseal-jobs [--apply]")?;
        writeln!(
            w,
            "      Re-seal sealed job payloads with the current key (dry run without --apply).\n"
        )?;
    }
    writeln!(w, "  loaddata <fixture.json> [--fail-fast]")?;
    writeln!(
        w,
        "      Insert every row in the JSON fixture. Default skips failing"
    )?;
    writeln!(
        w,
        "      rows with a warning; --fail-fast aborts on the first failure.\n"
    )?;
    writeln!(
        w,
        "  dumpdata [--model <name>] [--exclude <name>] [--indent <N>] [--output <file>]"
    )?;
    writeln!(w, "      Export every registered model's rows as a JSON")?;
    writeln!(
        w,
        "      fixture (`[{{\"model\": \"app.Model\", \"pk\": N, \"fields\": {{...}}}}]`)."
    )?;
    writeln!(
        w,
        "      --model limits to a single model; pass multiple times for a set.\n"
    )?;
    writeln!(
        w,
        "  (To bootstrap a new project from scratch, install + run"
    )?;
    writeln!(
        w,
        "  `cargo install cargo-rustango` then `cargo rustango new <name>`.)\n"
    )?;
    print_make_help(w)?;
    print_shared_help(w)?;
    writeln!(w, "  startapp <name> [--with-manage-bin]")?;
    writeln!(w, "      Scaffold an app module under src/<name>/")?;
    writeln!(
        w,
        "      (models.rs + views.rs + urls.rs + mod.rs). Idempotent;"
    )?;
    writeln!(
        w,
        "      existing files are left untouched. With --with-manage-bin,"
    )?;
    writeln!(w, "      also writes src/bin/manage.rs.")?;
    Ok(())
}

/// Engine v1's migration verbs, for [`print_help`].
fn print_v1_migration_help<W: Write>(w: &mut W) -> std::io::Result<()> {
    writeln!(w, "  makemigrations [name]")?;
    writeln!(
        w,
        "      Diff the inventory registry against the latest snapshot"
    )?;
    writeln!(
        w,
        "      and write the next migration file. `name` overrides the"
    )?;
    writeln!(w, "      auto-derived suffix.\n")?;
    writeln!(w, "  makemigrations --empty <name>")?;
    writeln!(
        w,
        "      Write an empty migration scaffold (`forward: []`) for"
    )?;
    writeln!(
        w,
        "      hand-authored data migrations. Edit the JSON to add"
    )?;
    writeln!(w, "      `data` ops with sql + reverse_sql.\n")?;
    writeln!(w, "  migrate")?;
    writeln!(w, "      Apply every pending migration in lex order.\n")?;
    writeln!(w, "  migrate <target>")?;
    writeln!(
        w,
        "      Forward or back to <target>. `zero` unapplies every"
    )?;
    writeln!(
        w,
        "      applied migration. A rollback over a dropped table or"
    )?;
    writeln!(
        w,
        "      column needs --accept-data-loss: it comes back empty.\n"
    )?;
    writeln!(w, "  migrate --fake <name> [--system]")?;
    writeln!(
        w,
        "      Record <name> as applied without running it, once the"
    )?;
    writeln!(
        w,
        "      database matches it (recovery after a partial apply).\n"
    )?;
    writeln!(w, "  migrate --dry-run")?;
    writeln!(
        w,
        "      Print the SQL each pending migration would run; never"
    )?;
    writeln!(
        w,
        "      writes. Reads the ledger so the preview is accurate.\n"
    )?;
    writeln!(w, "  dbmigrate <verb>")?;
    writeln!(
        w,
        "      Migrations engine v2 (make, apply, down, status, check, sql,"
    )?;
    writeln!(w, "      adopt, squash); `dbmigrate --help` lists them.\n")?;
    writeln!(w, "  migrate --squash")?;
    writeln!(
        w,
        "      Delete every pending (un-applied) migration JSON and"
    )?;
    writeln!(
        w,
        "      regenerate a single fresh diff via makemigrations. Dev-"
    )?;
    writeln!(
        w,
        "      iteration escape hatch when an evolving model produces a"
    )?;
    writeln!(
        w,
        "      pending migration the validator rejects (e.g. AddColumn"
    )?;
    writeln!(
        w,
        "      NOT NULL with no default). Refuses to touch applied rows.\n"
    )?;
    writeln!(w, "  downgrade [N] [--plan] [--accept-data-loss]")?;
    writeln!(w, "      Step back N applied migrations (default 1).\n")?;
    writeln!(w, "  showmigrations | status")?;
    writeln!(w, "      List migrations with [X]/[ ] applied marker.\n")?;
    writeln!(w, "  sqlmigrate <name>")?;
    writeln!(
        w,
        "      Print the SQL the named migration would emit when applied.\n"
    )?;
    writeln!(w, "  forget-pending <name>")?;
    writeln!(
        w,
        "      Delete a migration JSON that has NOT been applied yet,"
    )?;
    writeln!(
        w,
        "      so the next `makemigrations` regenerates the diff."
    )?;
    writeln!(
        w,
        "      Refuses if the migration is recorded in the ledger.\n"
    )?;
    writeln!(
        w,
        "  add-data-op --sql <SQL> [--reverse-sql <SQL>] [--name <name>] [--to <migration> | --scope <s>]"
    )?;
    writeln!(
        w,
        "      Add a data transformation op (up + optional down)."
    )?;
    writeln!(w, "      --sql        Forward SQL to run (required).")?;
    writeln!(
        w,
        "      --reverse-sql  Rollback SQL. Omit for irreversible ops."
    )?;
    writeln!(
        w,
        "      --name       Name suffix for the new migration file."
    )?;
    writeln!(
        w,
        "      --to         Append to an existing migration instead of creating one.\n"
    )?;
    Ok(())
}

/// Engine v2's migration verbs, for [`print_help`]; `dbmigrate --help` has the rest.
fn print_v2_migration_help<W: Write>(w: &mut W) -> std::io::Result<()> {
    writeln!(w, "  dbmigrate make [name]")?;
    writeln!(
        w,
        "      Diff the models against the migration files; write the next one.\n"
    )?;
    writeln!(w, "  dbmigrate apply [--plan]")?;
    writeln!(w, "      Apply every pending migration.\n")?;
    writeln!(w, "  dbmigrate down [<n> | --to <id>]")?;
    writeln!(
        w,
        "      Roll back the last n migrations, or those after <id>.\n"
    )?;
    writeln!(w, "  dbmigrate status")?;
    writeln!(w, "      Applied and pending migrations.\n")?;
    writeln!(w, "  dbmigrate --help")?;
    writeln!(
        w,
        "      Every dbmigrate verb (check, sql, adopt, squash) and its flags.\n"
    )?;
    Ok(())
}

/// A flag this command does not know.
fn unknown_flag(flag: &str) -> MigrateError {
    MigrateError::Validation(format!("unknown flag: {flag}"))
}

/// A positional argument this command does not take.
fn unexpected_positional(arg: &str) -> MigrateError {
    MigrateError::Validation(format!("unexpected positional argument: {arg}"))
}

/// A flag given as the last argument, without its value.
fn missing_value(flag: &str) -> MigrateError {
    MigrateError::Validation(format!("{flag} requires a value"))
}

/// Scaffolders never overwrite a file the user may have edited.
fn refuse_overwrite(path: &Path) -> Result<(), MigrateError> {
    if path.exists() {
        return Err(MigrateError::Validation(format!(
            "{} already exists — refusing to overwrite",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod gen_tests;

/// `clear-builtin-grants` on a single-database project.
#[cfg(feature = "tenancy")]
async fn clear_builtin_grants_cmd<W: Write>(
    pool: &Pool,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    no_args(args, "clear-builtin-grants")?;
    let n = crate::auth::permissions::clear_builtin_grants(pool)
        .await
        .map_err(|e| match e {
            crate::tenancy::TenancyError::Exec(e) => MigrateError::Exec(e),
            crate::tenancy::TenancyError::Driver(e) => MigrateError::Driver(e),
            e => MigrateError::Validation(e.to_string()),
        })?;
    writeln!(w, "removed {n} framework grant row(s)")?;
    Ok(())
}
