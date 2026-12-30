//! Tenant provisioning + management subcommands.
//!
//! Composes with `crate::manage::migrate::run` — recognizes the
//! tenancy-specific verbs (`create-tenant`, `drop-tenant`,
//! `purge-tenant`, `list-tenants`, `migrate-tenants`,
//! `migrate-registry`, `init-tenancy`, `create-operator`,
//! `create-user`, scope-aware `migrate`) and delegates everything else
//! to the standard single-tenant runner using the registry pool.
//! `run-server` is refused here: `manage::Cli` serves it with the
//! settings layers.
//!
//! ## User wiring
//!
//! ```ignore
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let registry_url = rustango::env::database_url_from_env()?;
//!     let pool = rustango::sql::PgPool::connect(&registry_url).await?;
//!     let pools = crate::tenancy::TenantPools::new(pool);
//!     let dir = std::path::Path::new("./migrations");
//!     crate::tenancy::manage::run(
//!         &pools,
//!         &registry_url,
//!         dir,
//!         std::env::args().skip(1),
//!     ).await?;
//!     Ok(())
//! }
//! ```
//!
//! ## Crate-internal layout
//!
//! - `tenants` — `create-tenant`, `drop-tenant`, `purge-tenant`,
//!   `list-tenants` plus the database-mode admin-DROP helper.
//! - `users` — `create-operator`, `create-user`, plus the
//!   schema-scoped pool builder used to land tenant inserts.
//! - `migrations` — `init-tenancy`, `migrate`, `migrate-registry`,
//!   `migrate-tenants` and the tenant migration report formatter.
//! - `server` — `run-server`, refused with a pointer to `manage::Cli`.
//! - `args` — shared positional / flag parsing helpers.

// Agent / skill verbs are MCP-only (see `super::agents`, gated the same way).
#[cfg(feature = "mcp")]
mod agents;
mod args;
mod audit;
mod data;
mod db_servers;
mod dbmigrate;
mod edit;
mod flush;
mod hosts;
mod inspect;
mod menu;
#[cfg(feature = "postgres")]
mod migrate_storage;
mod migrations;
mod operators;
mod prune;
mod reseal;
mod roles;
mod scaffold;
mod server;
#[cfg(feature = "sso")]
mod sso_check;
#[cfg(feature = "sso")]
mod sso_idle;
mod stored_values;
mod tenants;
mod users;
mod wizard;

/// Typed Rust API for tenancy provisioning — `create_tenant_if_missing`,
/// `create_operator_if_missing`, `create_user_if_missing`, `find_org`.
/// Use these from `Builder::seed_with` closures and other in-process
/// callers; the verb dispatcher
/// [`run_with_writer`](crate::tenancy::manage::run_with_writer) is the
/// CLI surface.
pub mod api;

use std::io::{self, Write};
use std::path::Path;

use super::error::TenancyError;
use super::pools::TenantPools;
use crate::tenancy::TenantDb;

/// Function pointer for the bootstrap initializer used by the
/// `init-tenancy` verb. Defaults to
/// [`crate::tenancy::bootstrap::init_tenancy`]; override via
/// [`run_with_init`] / [`run_with_writer_and_init`] to swap in a
/// custom [`crate::tenancy::TenantUserModel`] (typically threaded
/// from [`crate::manage::Cli::user_model`]).
pub type InitTenancyFn = fn(&Path) -> Result<super::bootstrap::InitTenancyReport, TenancyError>;

/// Dispatch entrypoint. Recognizes tenancy verbs and delegates the
/// rest to `crate::manage::migrate::run`.
///
/// `dir` is the migrations directory (same as the underlying
/// rustango-migrate runner). `registry_url` is needed for schema-
/// mode tenant migrations + tenant pool building; supply the same
/// value the registry pool was built from.
///
/// # Errors
/// Either a [`TenancyError`] from a tenancy verb, or a wrapped
/// `crate::migrate::MigrateError` from the delegated call.
pub async fn run<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
) -> Result<(), TenancyError> {
    let mut stdout = io::stdout();
    run_with_writer(pools, registry_url, dir, args, &mut stdout).await
}

/// Like [`run`] but with a custom bootstrap initializer — wires a
/// [`crate::tenancy::TenantUserModel`] override through to the
/// `init-tenancy` verb. Other verbs ignore `init_fn`.
///
/// # Errors
/// As [`run`].
pub async fn run_with_init<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
    init_fn: InitTenancyFn,
) -> Result<(), TenancyError> {
    let mut stdout = io::stdout();
    run_with_writer_and_init(pools, registry_url, dir, args, &mut stdout, init_fn).await
}

/// Same as [`run`] but writes user-facing output to `writer` —
/// useful for tests.
///
/// # Errors
/// As [`run`].
pub async fn run_with_writer<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
    writer: &mut W,
) -> Result<(), TenancyError> {
    run_with_writer_and_init(
        pools,
        registry_url,
        dir,
        args,
        writer,
        super::bootstrap::init_tenancy,
    )
    .await
}

/// Full-bore variant: custom writer **and** custom bootstrap
/// initializer. The other variants are ergonomic wrappers around
/// this one.
///
/// # Errors
/// As [`run`].
pub async fn run_with_writer_and_init<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: impl IntoIterator<Item = String>,
    writer: &mut W,
    init_fn: InitTenancyFn,
) -> Result<(), TenancyError> {
    let mut args: Vec<String> = args.into_iter().collect();
    // `--table-lock-timeout` goes with every verb that migrates.
    let flag = crate::migrate::take_table_lock_flag(&mut args)?;
    // Boxed: inline, dispatch's state overflows a 2 MiB test thread in debug builds.
    let run = Box::pin(dispatch(pools, registry_url, dir, args, writer, init_fn));
    match flag {
        Some(t) => crate::migrate::with_table_lock_timeout(t, run).await,
        None => run.await,
    }
}

/// What `Cli` knows about the deployment that a verb cannot see.
#[derive(Clone, Default)]
pub(crate) struct CliFacts {
    /// `with_tenant_provisioning` was called.
    pub(crate) provisioning: bool,
    /// `Cli::brand_storage`, for the verbs that delete brand files.
    pub(crate) brand_storage: Option<crate::storage::BoxedStorage>,
}

/// [`run_with_writer_and_init`] with the `Cli`'s [`CliFacts`].
#[cfg(feature = "manage")]
pub(crate) async fn run_from_cli<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: Vec<String>,
    writer: &mut W,
    init_fn: InitTenancyFn,
    facts: CliFacts,
) -> Result<(), TenancyError> {
    Box::pin(dispatch_with(
        pools,
        registry_url,
        dir,
        args,
        writer,
        init_fn,
        facts,
    ))
    .await
}

/// One verb, dispatched. Split out so `menu` can run a chosen verb through
/// the same match rather than shelling out or duplicating the table.
pub(super) async fn dispatch<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: Vec<String>,
    writer: &mut W,
    init_fn: InitTenancyFn,
) -> Result<(), TenancyError> {
    dispatch_with(
        pools,
        registry_url,
        dir,
        args,
        writer,
        init_fn,
        CliFacts::default(),
    )
    .await
}

/// `startapp` for `Cli`, which runs it before any pool exists.
#[cfg(feature = "manage")]
pub(crate) fn startapp<W: Write>(
    args: &[String],
    dir: &Path,
    writer: &mut W,
) -> Result<(), TenancyError> {
    let done = scaffold::startapp_cmd(args, dir, writer);
    answer_help(done, writer)
}

/// `--help` on any verb ends well, however deep the verb asked for it.
fn answer_help<W: Write>(
    done: Result<(), TenancyError>,
    writer: &mut W,
) -> Result<(), TenancyError> {
    // A verb shared with the single-database mode wraps its usage error.
    match done {
        Err(
            TenancyError::Usage(e) | TenancyError::Migrate(crate::migrate::MigrateError::Usage(e)),
        ) => {
            if e.is_help() {
                return Ok(writeln!(writer, "{e}")?);
            }
            Err(TenancyError::Usage(e))
        }
        done => done,
    }
}

async fn dispatch_with<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: Vec<String>,
    writer: &mut W,
    init_fn: InitTenancyFn,
    facts: CliFacts,
) -> Result<(), TenancyError> {
    let done = crate::migrate::boxed(|| {
        dispatch_verb(pools, registry_url, dir, args, &mut *writer, init_fn, facts)
    })
    .await;
    answer_help(done, writer)
}

async fn dispatch_verb<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: Vec<String>,
    writer: &mut W,
    init_fn: InitTenancyFn,
    facts: CliFacts,
) -> Result<(), TenancyError> {
    let cmd = args.first().map_or("", String::as_str);
    // An offline `dbmigrate` verb (help, make) needs no registry yet.
    if !(cmd == "dbmigrate" && crate::migrate::v2::cli::pool_free(&args[1..])) {
        crate::tenancy::boot_checks(pools).await?;
    }
    if crate::cli_verbs::TENANCY_ENGINE_V1_VERBS.contains(&cmd) {
        crate::cli_verbs::require_v1_for(&args, dir)?;
    }
    // `dbmigrate` works per database here: never the single-database runner.
    let fleet = dbmigrate::FleetCli {
        pools,
        registry_url,
    };
    if let Some(done) = boxed(|| access_verb(pools, registry_url, cmd, &args[1..], writer)).await {
        return done;
    }

    match cmd {
        "" | "help" | "--help" | "-h" => {
            write_help(writer, dir)?;
            Ok(())
        }
        "create-tenant" => {
            boxed(|| tenants::create_tenant(pools, registry_url, dir, &args[1..], writer)).await
        }
        "test-tenant-connection" => {
            boxed(|| tenants::test_tenant_connection(&args[1..], writer)).await
        }
        "drop-tenant" => boxed(|| tenants::drop_tenant(pools, &args[1..], writer)).await,
        "purge-tenant" => {
            boxed(|| tenants::purge_tenant(pools, &args[1..], writer, facts.brand_storage.clone()))
                .await
        }
        "list-tenants" => {
            args::no_args(&args[1..], "list-tenants")?;
            boxed(|| tenants::list_tenants(pools, writer)).await
        }
        "check-tenants" => {
            args::no_args(&args[1..], "check-tenants")?;
            boxed(|| stored_values::check_tenants(pools, writer)).await
        }
        "repair-tenant" => boxed(|| stored_values::repair_tenant(pools, &args[1..], writer)).await,
        // Routing and display config were console-only to change.
        "edit-tenant" => boxed(|| edit::edit_tenant(pools, &args[1..], writer)).await,
        "reseal-tenant-secrets" => {
            boxed(|| reseal::reseal_tenant_secrets(pools, &args[1..], writer)).await
        }
        #[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
        "reseal-jobs" => boxed(|| reseal::reseal_jobs(pools, &args[1..], writer)).await,
        // The same reach as the console's extra hostnames, for a
        // deploy hook and a browser-less box.
        "list-hosts" => boxed(|| hosts::list_hosts(pools, &args[1..], writer)).await,
        "add-host" => boxed(|| hosts::add_host(pools, &args[1..], writer)).await,
        "remove-host" => boxed(|| hosts::remove_host(pools, &args[1..], writer)).await,
        "set-host-enabled" => boxed(|| hosts::set_host_enabled(pools, &args[1..], writer)).await,
        "add-db-server" => boxed(|| db_servers::add_db_server(pools, &args[1..], writer)).await,
        "edit-db-server" => boxed(|| db_servers::edit_db_server(pools, &args[1..], writer)).await,
        "list-db-servers" => boxed(|| db_servers::list_db_servers(pools, &args[1..], writer)).await,
        "test-db-server" => boxed(|| db_servers::test_db_server(pools, &args[1..], writer)).await,
        "remove-db-server" => {
            boxed(|| db_servers::remove_db_server(pools, &args[1..], writer)).await
        }
        "prewarm-pools" => {
            // Eagerly build pools for every active
            // database-mode tenant. Useful as a post-deploy hook
            // after credential rotation, or to validate that all
            // tenants are reachable before flipping a load balancer.
            args::no_args(&args[1..], "prewarm-pools")?;
            let report = pools.prewarm_database_tenants().await?;
            writeln!(
                writer,
                "prewarm: {} active tenants — warmed {}, failed {}, skipped (cap) {}",
                report.total_active, report.warmed, report.failed, report.skipped_cap
            )?;
            migrations::tenant_failures(report.failed, report.total_active)
        }
        "migrate-tenants" => {
            boxed(|| migrations::migrate_tenants_cmd(pools, registry_url, dir, &args[1..], writer))
                .await
        }
        "migrate-registry" => {
            boxed(|| migrations::migrate_registry_cmd(pools, dir, &args[1..], writer)).await
        }
        #[cfg(feature = "postgres")]
        "migrate-tenant-storage" => {
            // Wrong arguments are wrong on every backend.
            migrate_storage::parse_args(&args[1..])?;
            // PG-only: uses pg_dump | psql + schema-mode dispatch.
            // Downcast through `Any` so the generic dispatcher path
            // can still compile on multi-backend builds.
            let pg_pools = (pools as &dyn std::any::Any)
                .downcast_ref::<TenantPools<sqlx::Postgres>>()
                .ok_or_else(|| {
                    TenancyError::Validation(
                        "migrate-tenant-storage is Postgres-only (uses pg_dump | psql + \
                         schema-mode dispatch). Re-run with a PostgreSQL database (DB_DRIVER=postgres, or a postgres:// DATABASE_URL)."
                            .into(),
                    )
                })?;
            boxed(|| {
                migrate_storage::migrate_tenant_storage_cmd(
                    pg_pools,
                    registry_url,
                    &args[1..],
                    writer,
                )
            })
            .await
        }
        "ensure-tenant-roles" => {
            boxed(|| tenants::ensure_tenant_roles(pools, &args[1..], writer)).await
        }
        #[cfg(not(feature = "postgres"))]
        "migrate-tenant-storage" => Err(TenancyError::Validation(
            "migrate-tenant-storage requires the `postgres` feature (uses pg_dump | psql + \
             schema-mode is PG-only)"
                .into(),
        )),
        "create-operator" => boxed(|| users::create_operator_cmd(pools, &args[1..], writer)).await,
        // Seeing who exists, and turning one off, were console-only.
        "list-operators" => boxed(|| operators::list_operators(pools, &args[1..], writer)).await,
        "set-operator-active" => {
            boxed(|| operators::set_operator_active(pools, &args[1..], writer)).await
        }
        #[cfg(feature = "totp")]
        "reset-operator-totp" => {
            boxed(|| operators::reset_operator_totp(pools, &args[1..], writer)).await
        }
        // The console renders all three; nothing printed them, so an
        // incident question needed a browser or a SQL client.
        "list-runs" => boxed(|| inspect::list_runs(pools, &args[1..], writer)).await,
        "show-run" => boxed(|| inspect::show_run(pools, &args[1..], writer)).await,
        "audit-log" => boxed(|| inspect::audit_log(pools, &args[1..], writer)).await,
        "run-server" | "runserver" => server::run_server_cmd(),
        "init-tenancy" => {
            args::no_args(&args[1..], cmd)?;
            migrations::init_tenancy_cmd_with(dir, writer, init_fn)
        }
        "wizard" | "init" => {
            args::no_args(&args[1..], cmd)?;
            // Interactive setup wizard.
            // Reads from stdin, writes to the same writer the
            // dispatcher uses. `init` is an alias the muscle
            // memory of `cargo init` users will reach for.
            //
            // `SharedStdin`, not `stdin.lock()`: this calls verbs that
            // prompt for themselves, and holding the lock across that
            // deadlocks.
            let mut reader = crate::manage_interactive::SharedStdin;
            boxed(|| wizard::wizard_cmd(pools, registry_url, dir, init_fn, &mut reader, writer))
                .await
        }
        // The wizard above is a linear first-run setup; this is the standing
        // list of everything you can do afterwards.
        "menu" | "actions" => {
            args::no_args(&args[1..], cmd)?;
            // Off a terminal there is nobody to answer, and rendering the
            // menu to a log while exiting 0 looks like success.
            if !crate::manage_interactive::on_terminal() {
                return Err(TenancyError::Validation(
                    "`menu` needs a terminal — run a verb directly, or `--help` for the list"
                        .into(),
                ));
            }
            let mut reader = crate::manage_interactive::SharedStdin;
            boxed(|| menu::menu_cmd(pools, registry_url, dir, init_fn, &mut reader, writer)).await
        }
        // Intercepted before fall-through: tenancy ships its own
        // manage.rs template in `--with-manage-bin`, wiring
        // `crate::tenancy::manage::run` instead of the single-tenant
        // dispatcher. Plain models/views/urls files are identical
        // across both crates, so the heavy lifting still runs through
        // `rustango::migrate::scaffold::startapp`.
        "audit-cleanup" => boxed(|| audit::audit_cleanup_cmd(pools, &args[1..], writer)).await,
        #[cfg(feature = "sso")]
        "sso-deactivate-idle" => {
            boxed(|| sso_idle::sso_deactivate_idle_cmd(pools, &args[1..], writer)).await
        }
        // Still a known verb, so the typo hint would suggest it to itself.
        #[cfg(not(feature = "sso"))]
        "sso-deactivate-idle" => Err(TenancyError::Validation(
            "`sso-deactivate-idle` needs the `sso` feature on rustango".into(),
        )),
        // The fall-through ran every prunable on the registry pool only.
        "prune" => boxed(|| prune::prune_cmd(pools, &args[1..], writer)).await,
        // The fall-through flush is scope-blind and ran on the registry pool.
        "flush" => boxed(|| flush::flush_cmd(pools, &args[1..], writer)).await,
        // The fall-through read and wrote every model on the registry pool.
        "dumpdata" => boxed(|| data::data_cmd(pools, data::Verb::Dump, &args[1..], writer)).await,
        "loaddata" => boxed(|| data::data_cmd(pools, data::Verb::Load, &args[1..], writer)).await,
        // `public` holds the registry here; --clean would drop every org with it.
        "db:restore" if args[1..].iter().any(|a| a == "--clean") => Err(TenancyError::Validation(
            "db:restore --clean is refused in a tenancy project: schema `public` is the registry"
                .into(),
        )),
        // The SSO providers live per tenant, which the registry pool can't see.
        // Tenant-scoped files are compared with each tenant's ledger.
        "check" => {
            let registry = pools.registry_pool();
            boxed(|| {
                rustango::manage::migrate::check_cmd_with(
                    &registry,
                    dir,
                    &args[1..],
                    writer,
                    Some(rustango::manage::migrate::TenancyCheck {
                        deploy: tenancy_deploy_findings(pools, facts),
                        ledgers: migrations::active_tenant_ledgers(pools),
                    }),
                )
            })
            .await
            .map_err(TenancyError::Migrate)
        }
        // Tenant-scoped migrations are recorded in the tenant ledgers.
        "forget-pending" => {
            let registry = pools.registry_pool();
            boxed(|| {
                rustango::manage::migrate::forget_pending_cmd_with(
                    &registry,
                    dir,
                    &args[1..],
                    writer,
                    async {
                        let [project] =
                            migrations::tenant_ledgers(pools, [rustango::migrate::LEDGER_TABLE])
                                .await?;
                        Ok(project)
                    },
                )
            })
            .await
            .map_err(TenancyError::Migrate)
        }
        "showmigrations" | "status" => {
            args::no_args(&args[1..], cmd)?;
            boxed(|| migrations::showmigrations_cmd(pools, dir, writer)).await
        }
        // Tenant-scoped migrations live in the tenant ledgers, not the registry's.
        "downgrade" => boxed(|| migrations::downgrade_cmd(pools, dir, &args[1..], writer)).await,
        "seed-permissions" => {
            boxed(|| roles::seed_permissions_cmd(pools, &args[1..], writer)).await
        }
        "startapp" => scaffold::startapp_cmd(&args[1..], dir, writer),
        // Plain `migrate` is scope-aware here — registry-scoped
        // migrations apply to the registry pool first, then tenant-
        // scoped ones fan out across active orgs. Direct fall-through
        // to `rustango::manage::migrate` (which is scope-blind) would
        // apply tenant migrations to the registry pool, a real
        // footgun. `migrate-registry` / `migrate-tenants` stay
        // available for fine-grained control.
        "migrate" => {
            boxed(|| migrations::migrate_all_cmd(pools, registry_url, dir, &args[1..], writer))
                .await
        }
        // Everything else (makemigrations, sqlmigrate,
        // …) is registry-scoped and delegates to the standard
        // single-tenant runner.
        // `manage::run_with_writer` now accepts `&crate::sql::Pool`
        // (instead of `&PgPool`), so we route through the tri-dialect
        // `registry_pool()` accessor that returns the backend-agnostic
        // enum form.
        _ => boxed(|| {
            crate::manage::migrate::run_with_writer_for(
                crate::migrate::v2::cli::Route::Fleet(&fleet),
                dir,
                args,
                writer,
                &[
                    crate::cli_verbs::TENANCY_VERBS,
                    crate::cli_verbs::SINGLE_DB_VERBS,
                ],
            )
        })
        .await
        .map_err(TenancyError::Migrate),
    }
}

/// The user, role, permission and agent verbs; `None` for any other verb.
async fn access_verb<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    cmd: &str,
    rest: &[String],
    writer: &mut W,
) -> Option<Result<(), TenancyError>> {
    let done = match cmd {
        "create-user" => boxed(|| users::create_user_cmd(pools, registry_url, rest, writer)).await,
        "create-superuser" => {
            boxed(|| users::create_superuser_cmd(pools, registry_url, rest, writer)).await
        }
        "set-superuser" => {
            boxed(|| users::set_superuser_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "passkey")]
        "revoke-passkey" => {
            boxed(|| users::revoke_passkey_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "totp")]
        "reset-user-totp" => {
            boxed(|| users::reset_user_totp_cmd(pools, registry_url, rest, writer)).await
        }
        "reset-password" => {
            boxed(|| users::reset_password_cmd(pools, registry_url, rest, writer)).await
        }
        "set-password-link" => boxed(|| tenants::set_password_link(pools, rest, writer)).await,
        "reset-operator-password" => {
            boxed(|| users::reset_operator_password_cmd(pools, rest, writer)).await
        }
        "change-password" => {
            boxed(|| users::change_password_cmd(pools, registry_url, rest, writer)).await
        }
        "change-operator-password" => {
            boxed(|| users::change_operator_password_cmd(pools, rest, writer)).await
        }
        "create-role" => boxed(|| roles::create_role_cmd(pools, rest, writer)).await,
        "adopt-role" => boxed(|| roles::adopt_role_cmd(pools, rest, writer)).await,
        "clear-builtin-grants" => {
            boxed(|| roles::clear_builtin_grants_cmd(pools, rest, writer)).await
        }
        "list-roles" => boxed(|| roles::list_roles_cmd(pools, rest, writer)).await,
        "assign-role" => boxed(|| roles::assign_role_cmd(pools, rest, writer)).await,
        "revoke-role" => boxed(|| roles::revoke_role_cmd(pools, rest, writer)).await,
        "grant-perm" => boxed(|| roles::grant_perm_cmd(pools, rest, writer)).await,
        "revoke-perm" => boxed(|| roles::revoke_perm_cmd(pools, rest, writer)).await,
        "create-api-key" => boxed(|| roles::create_api_key_cmd(pools, rest, writer)).await,
        #[cfg(feature = "mcp")]
        "create-agent" => {
            boxed(|| agents::create_agent_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "rotate-agent-secret" => {
            boxed(|| agents::rotate_agent_secret_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "list-agents" => boxed(|| agents::list_agents_cmd(pools, registry_url, rest, writer)).await,
        #[cfg(feature = "mcp")]
        "create-skill" => {
            boxed(|| agents::create_skill_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "grant-skill" => boxed(|| agents::grant_skill_cmd(pools, registry_url, rest, writer)).await,
        #[cfg(feature = "mcp")]
        "revoke-skill" => {
            boxed(|| agents::revoke_skill_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "list-skills" => boxed(|| agents::list_skills_cmd(pools, registry_url, rest, writer)).await,
        #[cfg(feature = "mcp")]
        "create-user-key" => {
            boxed(|| agents::create_user_key_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "list-user-keys" => {
            boxed(|| agents::list_user_keys_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "revoke-user-key" => {
            boxed(|| agents::revoke_user_key_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "map-skill-permission" => {
            boxed(|| agents::map_skill_permission_cmd(pools, registry_url, rest, writer)).await
        }
        #[cfg(feature = "mcp")]
        "unmap-skill-permission" => {
            boxed(|| agents::unmap_skill_permission_cmd(pools, registry_url, rest, writer)).await
        }
        _ => return None,
    };
    Some(done)
}

use crate::migrate::boxed;

/// Render the curated help text for `cargo run` (or
/// equivalent). Covers every tenancy verb with a brief description +
/// the most common flags, then the registry-scoped verbs that fall
/// through to `rustango::manage::migrate`.
///
/// Public so generated `manage.rs` binaries can short-circuit the
/// `help` / `--help` / `-h` / no-args case **before** connecting to
/// Postgres — otherwise `cargo run -- help` would error
/// with "missing DATABASE_URL" and the user couldn't see the help.
///
/// The migration verbs follow the engine of the project around
/// `migrations_dir`: `dbmigrate` on engine v2, `migrate` on engine v1.
///
/// # Errors
/// Returns [`TenancyError::Io`] for a failed write — should not happen
/// against `std::io::stdout()`.
pub fn write_help<W: Write>(w: &mut W, migrations_dir: &Path) -> Result<(), TenancyError> {
    let v2 = crate::migrate::ProjectEngine::is_v2_project(migrations_dir);
    let apply = if v2 { "dbmigrate apply" } else { "migrate" };
    writeln!(w, "rustango manage CLI — tenancy-aware dispatcher")?;
    writeln!(w)?;
    writeln!(w, "USAGE:")?;
    writeln!(w, "  cargo run -- <verb> [args]")?;
    writeln!(w)?;
    writeln!(w, "TENANT MANAGEMENT:")?;
    writeln!(
        w,
        "  create-tenant <slug> [--display-name <s>] [--mode schema|database]"
    )?;
    writeln!(
        w,
        "                       [--host-pattern <s>] [--database-url <s> | --server <name>] [--no-migrate]"
    )?;
    writeln!(
        w,
        "                       [--admin-email <e> [--admin-username <u>]]  first admin; prints a set-password link"
    )?;
    writeln!(
        w,
        "                       [--resume]  finish a tenant whose migrations failed (left inactive)"
    )?;
    writeln!(
        w,
        "                       Provision a new tenant. Schema mode (default) gives the"
    )?;
    writeln!(
        w,
        "                       tenant its own Postgres schema; database mode points at"
    )?;
    writeln!(
        w,
        "                       a separate DB: an existing one via --database-url, or a new"
    )?;
    writeln!(
        w,
        "                       one with its own login on a saved server via --server."
    )?;
    writeln!(
        w,
        "                       SQLite has no schemas: use --mode database --server <name>."
    )?;
    writeln!(
        w,
        "  test-tenant-connection <url> [--no-write-probe] [--timeout <secs>]"
    )?;
    writeln!(
        w,
        "                       Check a candidate tenant database URL; writes no registry row."
    )?;
    writeln!(w, "  drop-tenant   <slug> [--confirm <slug>]")?;
    writeln!(
        w,
        "                       Soft-delete (active=false). Data preserved."
    )?;
    writeln!(
        w,
        "  purge-tenant  <slug> [--confirm <slug>] [--purge-database]"
    )?;
    writeln!(
        w,
        "                       HARD-delete: drops schema (or DB with --purge-database)."
    )?;
    writeln!(
        w,
        "  list-tenants         Print every Org row in the registry."
    )?;
    writeln!(
        w,
        "  check-tenants        List rows whose storage mode or backend cannot be read."
    )?;
    writeln!(
        w,
        "  repair-tenant <slug> [--storage-mode <m>] [--backend <b>]"
    )?;
    writeln!(
        w,
        "                       Rewrite an unreadable or alias value; moves no data."
    )?;
    writeln!(
        w,
        "  edit-tenant <slug> [--display-name <s>] [--host-pattern <h>]"
    )?;
    writeln!(
        w,
        "                     [--path-prefix <p>] [--port <n>] [--database-url <u>]"
    )?;
    writeln!(
        w,
        "                     [--activate | --deactivate] [--clear <field>]"
    )?;
    writeln!(
        w,
        "                       Change routing and display config. Only the fields you"
    )?;
    writeln!(
        w,
        "                       name are touched; --clear empties one. Rotating the URL"
    )?;
    writeln!(w, "                       evicts the tenant's pool.")?;
    writeln!(
        w,
        "  reseal-tenant-secrets [--apply]  Re-seal stored tenant URLs with the current key (dry run without --apply)."
    )?;
    #[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
    writeln!(
        w,
        "  reseal-jobs [--apply]  Re-seal sealed job payloads in the registry and every tenant (dry run without --apply)."
    )?;
    writeln!(w)?;
    writeln!(w, "INSPECTION (read-only):")?;
    writeln!(
        w,
        "  list-runs [--limit N] [--kind provision|migrate|purge|rotate_password] [--state <s>]"
    )?;
    writeln!(
        w,
        "                       Recent provisioning and migration runs, newest first."
    )?;
    writeln!(
        w,
        "  show-run <id>        One run's header and every step it recorded."
    )?;
    writeln!(
        w,
        "  audit-log [--limit N] [--table <t>] [--pk <v>] [--operation <o>] [--source <s>]"
    )?;
    writeln!(
        w,
        "                       The registry's audit trail — who changed what, and when."
    )?;
    writeln!(w)?;
    writeln!(w, "HOSTNAMES:")?;
    writeln!(
        w,
        "  list-hosts <slug>    Every hostname the tenant answers on, base first."
    )?;
    writeln!(w, "  add-host <slug> <hostname>")?;
    writeln!(
        w,
        "                       Bind an extra hostname. Rejected if another tenant"
    )?;
    writeln!(w, "                       already claims it.")?;
    writeln!(w, "  remove-host <slug> <hostname>")?;
    writeln!(
        w,
        "                       Unbind one. The base host cannot be removed here —"
    )?;
    writeln!(w, "                       change --host-pattern instead.")?;
    writeln!(w, "  set-host-enabled <slug> <hostname> --on|--off")?;
    writeln!(
        w,
        "                       Park a host without losing the record (DNS in flight,"
    )?;
    writeln!(w, "                       domain being retired).")?;
    writeln!(w)?;
    writeln!(w, "DATABASE SERVERS:")?;
    writeln!(
        w,
        "  add-db-server <name> --host <h> [--port <n>] --user <u> [--tls <mode>, default require]"
    )?;
    writeln!(
        w,
        "                [--maintenance-db <db>] [--password-env <VAR> | --no-password]"
    )?;
    writeln!(
        w,
        "  add-db-server <name> --sqlite-dir <absolute dir>   SQLite: an existing directory only"
    )?;
    writeln!(
        w,
        "                       Save a server's admin login; the password is asked hidden"
    )?;
    writeln!(
        w,
        "                       and stored sealed (needs RUSTANGO_SECRET_KEY)."
    )?;
    writeln!(w, "  list-db-servers      Saved servers, without secrets.")?;
    writeln!(
        w,
        "  test-db-server <name>  Log in and report the admin login's rights."
    )?;
    writeln!(
        w,
        "  edit-db-server <name> [same flags] [--prompt-password | --clear-password] [--on|--off]"
    )?;
    writeln!(
        w,
        "  remove-db-server <name>  Refused while a tenant's database is on it."
    )?;
    writeln!(w)?;
    writeln!(w, "USER / OPERATOR MANAGEMENT:")?;
    writeln!(
        w,
        "  create-operator <username> [--password <p> | --password-stdin | --generate]"
    )?;
    writeln!(
        w,
        "                       Operator-level account; signs into the apex /login."
    )?;
    writeln!(
        w,
        "  list-operators       Every operator, with active state and creation date."
    )?;
    writeln!(w, "  set-operator-active <username> --on|--off")?;
    writeln!(
        w,
        "                       Turn an operator's access off or back on. Refuses to"
    )?;
    writeln!(
        w,
        "                       deactivate the last active one — that would lock"
    )?;
    writeln!(w, "                       everyone out of the console.")?;
    writeln!(w, "  reset-operator-totp <username>")?;
    writeln!(
        w,
        "                       Remove an operator's two-factor device (lost phone)."
    )?;
    writeln!(
        w,
        "  create-user <slug> <username> [--email <e>] [--password <p> | --generate] [--superuser]"
    )?;
    writeln!(
        w,
        "                       Tenant-scoped user; signs into <slug>.<apex>{} with their {}.",
        crate::tenancy::RouteConfig::default().login_url,
        crate::tenancy::login_field().label().to_lowercase()
    )?;
    writeln!(w, "  create-superuser <slug> <username> [--password <p>]")?;
    writeln!(
        w,
        "                       Tenant-scoped superuser (alias for create-user --superuser)."
    )?;
    writeln!(w, "  set-superuser <slug> <username> [--on|--off]")?;
    writeln!(
        w,
        "                       Promote / demote an existing tenant user."
    )?;
    #[cfg(feature = "passkey")]
    writeln!(
        w,
        "  revoke-passkey <slug> <username> [--credential <id>]\n                       \
         Delete one passkey of a tenant user, or all of them."
    )?;
    #[cfg(feature = "totp")]
    writeln!(
        w,
        "  reset-user-totp <slug> <username>\n                       \
         Remove a tenant user's two-factor device (lost phone)."
    )?;
    writeln!(
        w,
        "  reset-password <slug> <username> [--password <p> | --generate]"
    )?;
    writeln!(
        w,
        "                       Reset a tenant user's password without their old one."
    )?;
    writeln!(w, "  set-password-link <slug> <username>")?;
    writeln!(
        w,
        "                       A single-use link for the user to set their own password."
    )?;
    writeln!(
        w,
        "  reset-operator-password <username> [--password <p> | --generate]"
    )?;
    writeln!(
        w,
        "                       Reset an operator's password without their old one."
    )?;
    writeln!(
        w,
        "  change-password <slug> <username> [--current <p> | --current-stdin] [--password <p> | --generate]"
    )?;
    writeln!(
        w,
        "                       Rotate a tenant user's password; verifies current first."
    )?;
    writeln!(
        w,
        "  change-operator-password <username> [--current <p> | --current-stdin] [--password <p> | --generate]"
    )?;
    writeln!(
        w,
        "                       Rotate an operator's password; verifies current first."
    )?;
    writeln!(w)?;
    writeln!(w, "QUICK START:")?;
    writeln!(
        w,
        "  wizard | init        Interactive setup — walks you from a fresh project to"
    )?;
    writeln!(
        w,
        "                       a working tenant + operator + tenant superuser through"
    )?;
    writeln!(
        w,
        "                       prompts. Each step is opt-in (press n to skip)."
    )?;
    writeln!(
        w,
        "  menu | actions       Numbered list of the common verbs. Asks only for what"
    )?;
    writeln!(
        w,
        "                       the verb won't ask itself, echoes the equivalent"
    )?;
    writeln!(
        w,
        "                       command line, then runs it and comes back."
    )?;
    writeln!(w)?;
    writeln!(w, "MIGRATIONS:")?;
    writeln!(
        w,
        "  init-tenancy         No-op, kept so old scripts don't break. Framework tables\n\
         \x20                      are generated from the models and applied by `{apply}`."
    )?;
    if v2 {
        write_v2_migration_help(w)?;
    } else {
        write_v1_migration_help(w)?;
    }
    writeln!(
        w,
        "  ensure-tenant-roles  [--tenant <slug>] [--check | --adopt | --rotate |"
    )?;
    writeln!(
        w,
        "                       --rotate-generation | --discard-old]"
    )?;
    writeln!(
        w,
        "                       Each tenant's own login: create, check, adopt or rotate it."
    )?;
    writeln!(
        w,
        "  prewarm-pools        Eagerly build pools for every active database-mode tenant"
    )?;
    writeln!(
        w,
        "                       (drops first-request latency on the hot path)."
    )?;
    writeln!(
        w,
        "  migrate-tenant-storage <slug> --to schema|database [--database-url <s>] [--schema-name <s>] [--allow-extension <name>]... [--drain-secs <n>] [--dry-run]"
    )?;
    writeln!(
        w,
        "                       Move a tenant between storage modes via pg_dump → psql."
    )?;
    writeln!(
        w,
        "                       Refused for a tenant with sibling schemas ([tenancy.schema_aliases])."
    )?;
    writeln!(w)?;
    writeln!(w, "ROLES & PERMISSIONS:")?;
    writeln!(w, "  create-role <slug> <name> [--description <s>]")?;
    writeln!(w, "                       Create a named role on a tenant.")?;
    writeln!(w, "  adopt-role <slug> <name>")?;
    writeln!(
        w,
        "                       Mark a role managed, for seeds and SSO role maps."
    )?;
    writeln!(
        w,
        "  list-roles  <slug>   List roles and permission counts."
    )?;
    writeln!(w, "  clear-builtin-grants <slug>")?;
    writeln!(
        w,
        "                       Empty the framework grant tables under GrantSource::replace."
    )?;
    writeln!(w, "  assign-role <slug> <username> <role>")?;
    writeln!(w, "                       Add a user to a role.")?;
    writeln!(w, "  revoke-role <slug> <username> <role>")?;
    writeln!(w, "                       Remove a user from a role.")?;
    writeln!(w, "  grant-perm  <slug> <name> <codename> [--role]")?;
    writeln!(
        w,
        "                       Grant a codename to a user (default) or role (--role)."
    )?;
    writeln!(w, "  revoke-perm <slug> <name> <codename> [--role]")?;
    writeln!(
        w,
        "                       Revoke a codename from a user or role."
    )?;
    writeln!(
        w,
        "  create-api-key <slug> <username> [--label <s>] [--expires-days <N>]"
    )?;
    writeln!(
        w,
        "                       Issue a Bearer API key for a tenant user."
    )?;
    // MCP agent/skill verbs only exist when the `mcp` feature is compiled in.
    #[cfg(feature = "mcp")]
    {
        writeln!(w, "  create-agent <slug> <name>")?;
        writeln!(
            w,
            "                       Provision an MCP agent (prints its secret once)."
        )?;
        writeln!(w, "  rotate-agent-secret <slug> <name>")?;
        writeln!(
            w,
            "                       Issue a fresh secret for an MCP agent."
        )?;
        writeln!(w, "  list-agents <slug>   List a tenant's MCP agents.")?;
        writeln!(
            w,
            "  create-skill <slug> <codename> [--name ..] [--tools a,b] [--instructions ..]"
        )?;
        writeln!(
            w,
            "                       Define an MCP skill (a bundle of tools)."
        )?;
        writeln!(w, "  grant-skill <slug> <agent> <skill>")?;
        writeln!(w, "                       Grant a skill to an agent.")?;
        writeln!(w, "  revoke-skill <slug> <agent> <skill>")?;
        writeln!(w, "                       Revoke a skill from an agent.")?;
        writeln!(w, "  list-skills <slug>   List a tenant's MCP skills.")?;
        // Flags, not a positional `[label]` — the parser rejects a third
        // positional with "unexpected argument".
        writeln!(
            w,
            "  create-user-key <slug> <username> [--label <l>] [--skill <codename>]…"
        )?;
        writeln!(
            w,
            "                       Issue a personal, user-owned MCP key (prints its token once)."
        )?;
        writeln!(w, "  list-user-keys <slug> <username>")?;
        writeln!(w, "                       List a user's personal MCP keys.")?;
        writeln!(w, "  revoke-user-key <slug> <username> <key_id>")?;
        writeln!(
            w,
            "                       Revoke one of a user's personal keys by id."
        )?;
        writeln!(w, "  map-skill-permission <slug> <skill> <permission>")?;
        writeln!(
            w,
            "                       Grant a skill to any user holding <permission> (user keys)."
        )?;
        writeln!(w, "  unmap-skill-permission <slug> <skill> <permission>")?;
        writeln!(
            w,
            "                       Remove a skill↔permission mapping."
        )?;
    }
    writeln!(w, "  seed-permissions [--slug <s>]")?;
    writeln!(
        w,
        "                       Re-seed `rustango_permissions` for one (--slug)"
    )?;
    writeln!(
        w,
        "                       or every active tenant. Idempotent — safe to"
    )?;
    writeln!(
        w,
        "                       run after adding `#[rustango(permissions)]` to"
    )?;
    writeln!(
        w,
        "                       a model without a fresh migrate cycle."
    )?;
    writeln!(w)?;
    writeln!(w, "AUDIT:")?;
    writeln!(
        w,
        "  audit-cleanup --days <N>     Delete entries older than N days (registry + all active tenants)."
    )?;
    writeln!(
        w,
        "  audit-cleanup --keep-last <N> Keep N most recent entries per row."
    )?;
    writeln!(
        w,
        "  audit-cleanup                Neither flag: delete older than [audit] retention_days."
    )?;
    writeln!(
        w,
        "                [--tenant <s>]  Scope to one tenant instead of all."
    )?;
    #[cfg(feature = "sso")]
    writeln!(
        w,
        "  sso-deactivate-idle          Switch off SSO-made users idle past their provider's limit."
    )?;
    writeln!(w)?;
    writeln!(w, "DATA:")?;
    writeln!(
        w,
        "  flush --tenant <s> [--yes]   Wipe one tenant's tables; the registry is never flushed."
    )?;
    writeln!(
        w,
        "  dumpdata | loaddata [--tenant <s>]  One tenant's models, or the registry's without it."
    )?;
    writeln!(
        w,
        "  prune [--tenant <s> | --registry] [--model <name>] [--except <name>] [--batch <N>] [--pretend]"
    )?;
    writeln!(
        w,
        "                       Delete stale rows of Prunable models, in the registry and every tenant."
    )?;
    writeln!(w)?;
    writeln!(w, "SERVER:")?;
    writeln!(w, "  run-server [--bind <addr>]")?;
    writeln!(
        w,
        "                       Boot the HTTP server with admin + operator console."
    )?;
    writeln!(w)?;
    writeln!(w, "SCAFFOLDING:")?;
    writeln!(
        w,
        "  startapp <name> [--into <dir>] [--with-manage-bin] [--with-bootstrap-migration]"
    )?;
    writeln!(w, "                       Scaffold an app module.")?;
    crate::manage::migrate::print_make_help(w)?;
    writeln!(w, "REGISTRY AND PROJECT:")?;
    crate::manage::migrate::print_shared_help(w)?;
    writeln!(w, "EXAMPLES:")?;
    writeln!(w, "  cargo run -- {apply}")?;
    writeln!(
        w,
        "  cargo run -- create-operator admin   # prompts twice; RUSTANGO_PASSWORD off a TTY"
    )?;
    writeln!(
        w,
        "  cargo run -- create-tenant acme --display-name 'ACME Corp'"
    )?;
    writeln!(
        w,
        "  cargo run -- create-user acme alice --password-stdin --superuser"
    )?;
    writeln!(w, "  cargo run -- list-tenants")?;
    writeln!(w, "  cargo run -- audit-cleanup --days 90")?;
    writeln!(
        w,
        "  cargo run -- audit-cleanup --keep-last 50 --tenant acme"
    )?;
    writeln!(w)?;
    writeln!(
        w,
        "Run any verb with --help for verb-specific flags + details."
    )?;
    Ok(())
}

/// Engine v1's migration verbs, for [`write_help`].
fn write_v1_migration_help<W: Write>(w: &mut W) -> io::Result<()> {
    writeln!(
        w,
        "  makemigrations       Diff models against latest snapshot, emit a new JSON file."
    )?;
    writeln!(
        w,
        "  migrate              Apply registry-scoped, then tenant-scoped, migrations."
    )?;
    writeln!(
        w,
        "  migrate --fake <name>  Insert <name> into registry ledger WITHOUT running its SQL"
    )?;
    writeln!(
        w,
        "                         (recovery: \"relation X already exists\" 42P07 errors)."
    )?;
    writeln!(
        w,
        "  migrate-registry     Apply registry-scoped migrations only."
    )?;
    writeln!(
        w,
        "  migrate-tenants      Apply tenant-scoped migrations to every active org."
    )?;
    writeln!(
        w,
        "  showmigrations       List which migrations are applied / pending."
    )?;
    writeln!(
        w,
        "  downgrade [N | <target>] [--tenant <slug> | --all-tenants [--yes]]"
    )?;
    writeln!(
        w,
        "                       Roll back the last N migrations (default 1), or those after"
    )?;
    writeln!(
        w,
        "                       <target>: registry-scoped, or tenant-scoped in one tenant /"
    )?;
    writeln!(
        w,
        "                       every active tenant. --all-tenants prints the plan; --yes runs it."
    )?;
    writeln!(
        w,
        "  sqlmigrate | forget-pending | add-data-op  Work on the files and the registry; see --help."
    )?;
    Ok(())
}

/// Engine v2's migration verbs, for [`write_help`]; `dbmigrate --help` has the rest.
fn write_v2_migration_help<W: Write>(w: &mut W) -> io::Result<()> {
    writeln!(
        w,
        "  dbmigrate make [name] [--app <app>]\n\
         \x20                      Diff the models against the migration files; write the next one."
    )?;
    writeln!(
        w,
        "  dbmigrate apply [--plan] [--max-failures N | --fail-fast] [--parallel K] [--canary a,b]\n\
         \x20                      Apply the registry chain, then every tenant's."
    )?;
    writeln!(
        w,
        "  dbmigrate status     Applied and pending migrations, per database."
    )?;
    writeln!(
        w,
        "  dbmigrate down [<n> | --to <id>] (--registry | --tenant <slug> | --all-tenants)\n\
         \x20                      Roll back; tenants roll back before the registry."
    )?;
    writeln!(
        w,
        "  dbmigrate --help     Every dbmigrate verb (check, sql, adopt, squash) and its flags."
    )?;
    Ok(())
}

/// `check --deploy` findings only a tenancy deploy has.
async fn tenancy_deploy_findings<DB: TenantDb>(
    pools: &TenantPools<DB>,
    facts: CliFacts,
) -> rustango::manage::migrate::DeployAuditFindings {
    #[cfg(feature = "sso")]
    let mut out = sso_check::findings(pools).await;
    #[cfg(not(feature = "sso"))]
    let mut out = {
        let _ = pools;
        rustango::manage::migrate::DeployAuditFindings::default()
    };
    tenant_scheme_audit(
        crate::tenancy::server::tenant_scheme_setting().as_deref(),
        &mut out,
    );
    if facts.provisioning {
        secret_key_audit(crate::crypto::aead::key_status(), &mut out);
    }
    previous_key_audit(&mut out);
    #[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
    previous_key_job_audit(pools, &mut out).await;
    let timeout = pools.pool_config().database_pool_acquire_timeout;
    role_schema_audit(&pools.registry_pool(), timeout, &mut out).await;
    builtin_grants_audit(pools, &mut out).await;
    unroutable_audit(&pools.registry_pool(), &mut out).await;
    pool_cap_audit(&pools.registry_pool(), pools.pool_config(), &mut out).await;
    out
}

/// A cap on cached tenant pools below the active tenants: nothing fails, but
/// the server keeps closing and opening pools.
async fn pool_cap_audit(
    registry: &crate::sql::Pool,
    config: &crate::tenancy::TenantPoolsConfig,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    use crate::core::tenant::{Org, StorageMode};
    use crate::core::Column as _;
    use crate::sql::CounterPool as _;
    for (mode, kind, key, cap) in [
        (
            StorageMode::Database,
            "with their own database",
            "max_cached_database_pools",
            config.max_cached_database_pools,
        ),
        (
            StorageMode::Schema,
            "in schema mode",
            "max_cached_scoped_pools",
            config.max_cached_scoped_pools,
        ),
    ] {
        let active = Org::objects()
            .where_(Org::storage_mode.eq(mode))
            .where_(Org::active.eq(true))
            .count(registry)
            .await;
        match active {
            Ok(n) if usize::try_from(n).is_ok_and(|n| n > cap) => out.warnings.push(format!(
                "[tenancy] {key} is {cap}, but {n} tenants {kind} are active — the pools of \
                 idle tenants are closed and opened again all the time; set it to {n} or more \
                 and check the database server allows that many connections"
            )),
            Ok(_) => {}
            Err(e) => out.warnings.push(format!(
                "could not count the active tenants to check [tenancy] {key}: {e}"
            )),
        }
    }
}

/// Tenant URLs, server passwords, TOTP and SSO secrets need the previous key
/// too, and nothing here counts them: say so for as long as it is set.
fn previous_key_audit(out: &mut rustango::manage::migrate::DeployAuditFindings) {
    use crate::crypto::aead::PREVIOUS_KEY_VAR;
    if std::env::var_os(PREVIOUS_KEY_VAR).is_some() {
        out.info.push(format!(
            "{PREVIOUS_KEY_VAR} is set: run `reseal-tenant-secrets --apply` before unsetting it"
        ));
    }
}

/// Each database whose sealed job payloads still need the previous key;
/// read only while `RUSTANGO_SECRET_KEY_PREVIOUS` is set.
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
async fn previous_key_job_audit<DB: TenantDb>(
    pools: &TenantPools<DB>,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    use crate::crypto::aead::PREVIOUS_KEY_VAR;
    if std::env::var_os(PREVIOUS_KEY_VAR).is_none() {
        return;
    }
    let (found, bad) = match reseal::job_payloads(pools, false).await {
        Ok(read) => read,
        Err(e) => {
            out.warnings
                .push(format!("could not read the sealed job payloads: {e}"));
            return;
        }
    };
    out.warnings.extend(bad.iter().map(ToString::to_string));
    let mut waiting = Vec::new();
    for (label, rows) in found {
        match rows {
            Ok(r) if r.previous > 0 => waiting.push(format!("{label} ({})", r.previous)),
            Ok(_) => {}
            Err(e) => out.warnings.push(format!(
                "{label}: could not read the sealed job payloads: {e}"
            )),
        }
    }
    if !waiting.is_empty() {
        out.warnings.push(format!(
            "sealed job payloads open only under {PREVIOUS_KEY_VAR}: {}; run \
             `reseal-tenant-secrets --apply` before unsetting it",
            waiting.join(", ")
        ));
    }
}

/// Under `GrantSource::replace`, tenants (inactive ones too) whose framework
/// grant tables still hold rows: a binary without the source would grant them.
async fn builtin_grants_audit<DB: TenantDb>(
    pools: &TenantPools<DB>,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    use crate::sql::FetcherPool as _;
    if !crate::auth::grants::replaced(crate::auth::grants::HolderKind::TenantUser) {
        return;
    }
    let orgs = match crate::core::tenant::Org::objects()
        .fetch(&pools.registry_pool())
        .await
    {
        Ok(orgs) => orgs,
        Err(e) => {
            out.errors.push(format!("could not list tenants: {e}"));
            return;
        }
    };
    for org in orgs {
        let found = match pools.scoped_pool(&org).await {
            Ok(pool) => crate::auth::permissions::leftover_grants(&pool, Some(&org.slug)).await,
            Err(e) => Some(format!(
                "could not check the grant tables of tenant `{}`: {}",
                org.slug,
                e.refusal().as_deref().unwrap_or("database error")
            )),
        };
        out.errors.extend(found);
    }
}

/// Active tenants no resolver routes (a port alone, say): unreachable, and they get no links.
async fn unroutable_audit(
    registry: &crate::sql::Pool,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let orgs: Vec<crate::core::tenant::Org> = match crate::core::tenant::Org::objects()
        .where_(crate::core::tenant::Org::active.eq(true))
        .fetch(registry)
        .await
    {
        Ok(orgs) => orgs,
        Err(e) => {
            out.errors.push(format!("could not list tenants: {e}"));
            return;
        }
    };
    let slugs: Vec<&str> = orgs
        .iter()
        .filter(|o| {
            !crate::tenancy::provision::is_routable(
                o.host_pattern.as_deref(),
                o.path_prefix.as_deref(),
                o.port,
            )
        })
        .map(|o| o.slug.as_str())
        .collect();
    if !slugs.is_empty() {
        out.errors.push(format!(
            "tenants no resolver reaches, so they get no links: {}; give each a host or a path \
             prefix (or set RUSTANGO_TENANT_PORT_ROUTING=1 if your app routes ports)",
            slugs.join(", ")
        ));
    }
}

/// A tenant schema named like a role leads that role's default
/// `search_path`; the tenant's pools refuse to open, so name it here too.
async fn role_schema_audit(
    registry: &crate::sql::Pool,
    timeout: std::time::Duration,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    #[cfg(feature = "postgres")]
    #[allow(irrefutable_let_patterns)]
    if let crate::sql::Pool::Postgres(pg) = registry {
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        let orgs: Vec<crate::core::tenant::Org> = match crate::core::tenant::Org::objects()
            .where_(
                crate::core::tenant::Org::storage_mode.eq(crate::core::tenant::StorageMode::Schema),
            )
            .fetch(registry)
            .await
        {
            Ok(orgs) => orgs,
            Err(e) => {
                out.errors
                    .push(format!("could not list schema-mode tenants: {e}"));
                return;
            }
        };
        // The same checks the tenant's pools run, so this lists exactly those that refuse.
        for org in orgs {
            let checked = crate::tenancy::pools::TenantSearchPath::open(
                pg,
                org.effective_schema(),
                crate::tenancy::pools::FallThrough::Refuse,
                timeout,
            )
            .await;
            match checked {
                Ok(_) => {}
                Err(crate::tenancy::TenancyError::Validation(why)) => out.errors.push(format!(
                    "tenant `{}`: its pools refuse to open: {why}",
                    org.slug
                )),
                Err(e) => out
                    .errors
                    .push(format!("could not check tenant `{}`: {e}", org.slug)),
            }
        }
    }
    #[cfg(not(feature = "postgres"))]
    let _ = (registry, timeout, out);
}

/// Provisioning seals server passwords and tenant URLs with this key.
fn secret_key_audit(
    status: crate::crypto::aead::KeyStatus,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    use crate::crypto::aead::KeyStatus;
    match status {
        KeyStatus::Missing => out.warnings.push(
            "RUSTANGO_SECRET_KEY is unset — tenant provisioning is mounted but cannot save \
             server passwords, and new tenant URLs are stored unsealed; set 32+ random bytes \
             (`openssl rand -base64 48`) and back it up"
                .into(),
        ),
        KeyStatus::Short => out.warnings.push(
            "RUSTANGO_SECRET_KEY is shorter than 32 bytes — sealed secrets use a weak key".into(),
        ),
        KeyStatus::DevFile => out.warnings.push(
            "RUSTANGO_SECRET_KEY is unset — sealed secrets use the dev key file \
             `var/.rustango_secret.key`, which a redeploy loses; set the env var \
             (`openssl rand -base64 48`) and back it up"
                .into(),
        ),
        KeyStatus::Ok => out
            .info
            .push("RUSTANGO_SECRET_KEY is set for sealed secrets".into()),
    }
}

/// The impersonation handoff carries a one-time superuser login.
fn tenant_scheme_audit(
    setting: Option<&str>,
    out: &mut rustango::manage::migrate::DeployAuditFindings,
) {
    match setting {
        Some("https") => {}
        Some(other) => out.warnings.push(format!(
            "RUSTANGO_TENANT_SCHEME is `{other}` — impersonation handoff tokens go out in \
             clear; set it to `https`"
        )),
        None => out.warnings.push(
            "RUSTANGO_TENANT_SCHEME is unset — impersonation links use https only while \
             cookies are Secure; set it to `https`"
                .into(),
        ),
    }
}

#[cfg(all(test, feature = "sqlite", not(feature = "sso")))]
mod feature_off_tests {
    /// A verb this build left out names its feature; it never suggests itself.
    #[tokio::test]
    async fn sso_verbs_name_the_missing_feature() {
        let pool = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pools = crate::tenancy::TenantPools::new(pool);
        let mut out = Vec::new();
        let err = super::run_with_writer(
            &pools,
            "sqlite::memory:",
            std::path::Path::new("migrations"),
            ["sso-deactivate-idle".to_owned()],
            &mut out,
        )
        .await
        .expect_err("no sso feature");
        let msg = err.to_string();
        assert!(msg.contains("needs the `sso` feature"), "{msg}");
        assert!(!msg.contains("did you mean"), "{msg}");
    }
}

#[cfg(test)]
mod deploy_tests {
    use super::*;

    /// A missing or short secret key is flagged when provisioning is mounted.
    #[test]
    fn a_missing_or_short_secret_key_is_flagged() {
        use crate::crypto::aead::KeyStatus;
        for (status, flagged) in [
            (KeyStatus::Missing, true),
            (KeyStatus::Short, true),
            (KeyStatus::DevFile, true),
            (KeyStatus::Ok, false),
        ] {
            let mut out = rustango::manage::migrate::DeployAuditFindings::default();
            secret_key_audit(status, &mut out);
            assert_eq!(
                out.warnings
                    .iter()
                    .any(|w| w.contains("RUSTANGO_SECRET_KEY")),
                flagged,
                "{status:?}"
            );
        }
    }

    /// An unset or non-https tenant scheme is flagged; https is not.
    #[test]
    fn a_tenant_scheme_that_is_not_https_is_flagged() {
        for (setting, flagged) in [(None, true), (Some("http"), true), (Some("https"), false)] {
            let mut out = rustango::manage::migrate::DeployAuditFindings::default();
            tenant_scheme_audit(setting, &mut out);
            assert_eq!(
                out.warnings
                    .iter()
                    .any(|w| w.contains("RUSTANGO_TENANT_SCHEME")),
                flagged,
                "{setting:?}"
            );
        }
    }
}
