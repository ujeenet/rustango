//! The `Cli` builder and its serve and dispatch paths.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

#[cfg(feature = "config")]
use crate::middleware::gate::GateLayer;
use crate::server::shutdown::{App, BuiltRouter, ServeOptions};
#[cfg(any(feature = "config", feature = "tenancy"))]
use axum::routing::Route;
use axum::Router;
#[cfg(feature = "config")]
use tower::layer::util::{Identity, Stack};
#[cfg(feature = "config")]
use tower::util::Either;

use super::command::{CommandContext, CommandError};
use super::workers::{Role, WorkersError};
use super::{boot_gate, command, serve_args, ArgError};

/// Boxed seed-hook future. Keeps the public method signature simple
/// while accepting any `async fn(&Pool) -> Result<…>` closure.
type SeedFut<'a> =
    Pin<Box<dyn Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'a>>;
type SeedFn = Box<dyn for<'a> FnOnce(&'a crate::sql::Pool) -> SeedFut<'a> + Send>;

/// Work to run after the server stops accepting connections and its
/// in-flight requests have finished. See [`Cli::on_shutdown`].
type ShutdownFut = Pin<Box<dyn Future<Output = ()> + Send>>;
type ShutdownFn = Box<dyn FnOnce() -> ShutdownFut + Send>;

/// A router built from the serving pool. See [`Cli::try_nest_with`].
type NestFn = Box<
    dyn FnOnce(crate::sql::Pool) -> Result<Router, Box<dyn std::error::Error + Send + Sync>> + Send,
>;

/// `help`, `--help`, `-h` or no verb at all.
fn is_help_verb(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        None | Some("" | "help" | "--help" | "-h")
    )
}

/// `runserver`'s auto-migrate: the same chains and signals as `manage migrate`.
/// The only boot route of the single-database `Cli`.
async fn auto_migrate(
    pool: &crate::sql::Pool,
    dir: &std::path::Path,
) -> Result<(), crate::migrate::MigrateError> {
    let migrated = crate::manage::migrate::migrate_with_framework(
        pool,
        dir,
        &mut std::io::stderr(),
        crate::migrate::Signals::Fire { tenant: None },
        |held| crate::migrate::migrate_pool_locked(held, pool, dir, None),
    )
    .await;
    match migrated {
        Err(e) if crate::migrate::boot_skips_switched_db(&e) => Ok(()),
        other => other,
    }
}

/// Boot migrate for an engine v2 project: `stop`, set by a shutdown signal,
/// ends the run after the unit in flight (6.11).
async fn boot_migrate_v2(
    pool: &crate::sql::Pool,
    dir: &std::path::Path,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stale_after: std::time::Duration,
) -> Result<(), crate::migrate::MigrateError> {
    let opts = crate::migrate::v2::run::Options {
        stop: Some(stop),
        stale_after: Some(stale_after),
        ..crate::migrate::v2::run::Options::default()
    };
    let report = crate::migrate::v2::run::migrate(pool, dir, &opts).await?;
    crate::migrate::v2::run::log_applied(
        crate::migrate::v2::run::AppliedOn::Database,
        &report.applied,
    );
    for w in &report.warnings {
        tracing::warn!(target: "rustango::migrate", "{w}");
    }
    // A stopped run never opens the gate; the process exits non-zero.
    match report.stopped {
        Some(why) => Err(crate::migrate::MigrateError::Stopped(why)),
        None => Ok(()),
    }
}

/// Boot wait mode: never migrate; return once `pool` and each configured
/// database reached the head of the project around `dir`, which another
/// process applies (6.11).
async fn boot_wait_v2(
    pool: &crate::sql::Pool,
    dir: &std::path::Path,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), crate::migrate::MigrateError> {
    use crate::migrate::v2::run;
    let project = crate::migrate::v2::load::load_project(dir)?;
    let opts = run::Options::default();
    run::wait_for_head(stop, run::BOOT_WAIT_EVERY, || {
        run::behind_head(pool, &project, &opts, "the database")
    })
    .await
}

/// Whether `dir` is an engine v2 project. A missing dir or a declared
/// engine that disagrees is refused here, never booted as v1.
async fn project_is_v2(
    pool: &crate::sql::Pool,
    dir: &std::path::Path,
    declared: Option<crate::migrate::DeclaredEngine>,
) -> Result<bool, crate::migrate::MigrateError> {
    Ok(matches!(
        crate::migrate::ProjectEngine::for_boot(pool, dir, declared).await?,
        crate::migrate::ProjectEngine::V2 { .. }
    ))
}

/// Wait mode reads the v2 ledgers; an engine v1 project has none.
fn wait_needs_v2() -> crate::migrate::MigrateError {
    crate::migrate::MigrateError::Validation(
        "`[migrate] boot = \"wait\"` needs an engine v2 project (`manage dbmigrate adopt`)".into(),
    )
}

/// Verbs that take the migrate lock: they connect through `[migrate] database_url`.
const MIGRATOR_VERBS: &[&str] = &[
    "migrate",
    "downgrade",
    "forget-pending",
    "dbmigrate",
    "migrate-tenants",
    "migrate-registry",
];

/// A booting waiter gives up when the lock holder's heartbeat is this old
/// (6.11), unless `[migrate] boot_stale_after_secs` says otherwise.
const BOOT_STALE_AFTER: std::time::Duration = crate::migrate::v2::run::STALE_AFTER;

/// How long a booting single-database server waits for another run's migrate lock.
const BOOT_MIGRATE_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// What `runserver` does with migrations at boot ([`Cli::migrate_on_boot`],
/// `[migrate] boot`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MigrateOnBoot {
    /// Apply pending migrations, behind the boot gate on engine v2.
    #[default]
    Migrate,
    /// Engine v2: never migrate; serve `/ready` 503 until the database (and
    /// under tenancy every tenant) reaches this binary's head, then open.
    Wait,
    /// Neither migrate nor wait.
    Off,
}

impl From<bool> for MigrateOnBoot {
    fn from(on: bool) -> Self {
        if on {
            Self::Migrate
        } else {
            Self::Off
        }
    }
}

impl std::str::FromStr for MigrateOnBoot {
    type Err = crate::migrate::MigrateError;

    /// `"migrate"`, `"wait"` or `"off"`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "migrate" => Ok(Self::Migrate),
            "wait" => Ok(Self::Wait),
            "off" => Ok(Self::Off),
            other => Err(crate::migrate::MigrateError::Validation(format!(
                "`[migrate] boot = {other:?}`: give \"migrate\", \"wait\" or \"off\""
            ))),
        }
    }
}

/// What `runserver` does at boot, resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BootMigrate {
    Skip,
    Run { lock_timeout: std::time::Duration },
    Wait,
}

impl BootMigrate {
    /// [`Cli::migrate_on_boot`] beats the setting; migrate by default.
    fn resolve(
        code: Option<MigrateOnBoot>,
        setting: Option<MigrateOnBoot>,
        lock_timeout_secs: Option<u64>,
    ) -> Self {
        match code.or(setting).unwrap_or_default() {
            MigrateOnBoot::Off => Self::Skip,
            MigrateOnBoot::Wait => Self::Wait,
            MigrateOnBoot::Migrate => Self::Run {
                lock_timeout: lock_timeout_secs
                    .map_or(BOOT_MIGRATE_LOCK_TIMEOUT, std::time::Duration::from_secs),
            },
        }
    }

    /// Run `migrate` under the lock timeout, or log that boot skips it.
    async fn run<F>(self, migrate: F) -> Result<(), crate::migrate::MigrateError>
    where
        F: Future<Output = Result<(), crate::migrate::MigrateError>>,
    {
        match self {
            Self::Skip | Self::Wait => {
                tracing::info!(target: "rustango::migrate", "migrate on boot is off; not migrating");
                Ok(())
            }
            Self::Run { lock_timeout } => {
                crate::migrate::with_lock_timeout(lock_timeout, migrate).await
            }
        }
    }
}

/// [`Cli::seed`] then [`Cli::before_serve`]; an error stops the boot.
async fn run_boot_hooks(
    seed: Option<SeedFn>,
    before_serve: Option<SeedFn>,
    pool: &crate::sql::Pool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    for hook in [seed, before_serve].into_iter().flatten() {
        hook(pool).await?;
    }
    Ok(())
}

/// Run the [`Cli::on_shutdown`] hook, if one was registered.
async fn run_shutdown_hook(hook: Option<ShutdownFn>) {
    // What the stopped jobs held.
    #[cfg(feature = "cache")]
    {
        use crate::server::shutdown::{ReleaseRegistry, RELEASE_WAIT};
        ReleaseRegistry::process().drain(RELEASE_WAIT).await;
    }
    if let Some(hook) = hook {
        tracing::info!(target: "rustango::shutdown", "running shutdown hook");
        hook().await;
    }
}

/// Stop the app's queue after the drain, before [`Cli::on_shutdown`].
async fn stop_services(running: Option<super::app_services::RunningServices>) {
    if let Some(running) = running {
        running.stop().await;
    }
}

/// The app of [`Cli::assemble`]: its routes, and the layers around them all.
/// Those wrap the router, not `Router::layer`: axum copies a layer and all it
/// wraps for every request.
struct Assembled<L> {
    routes: Router,
    outer: L,
}

impl<L: tower::Layer<BuiltRouter, Service: App>> Assembled<L> {
    fn into_app(self) -> impl App {
        self.outer.layer(BuiltRouter::new(self.routes))
    }
}

/// Start the app's queue and scheduler, then hand `app`'s handlers the queue and mailer.
async fn start_services<L>(
    mut app: Assembled<L>,
    pool: crate::sql::Pool,
    services: Option<super::app_services::AppServices>,
) -> Result<(Assembled<L>, Option<super::app_services::RunningServices>), Box<dyn std::error::Error>>
{
    let Some(services) = services else {
        crate::observe::announce();
        return Ok((app, None));
    };
    let mut running = services
        .start(pool)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })?;
    crate::observe::announce();
    app.routes = running.layer(app.routes);
    Ok((app, Some(running)))
}

/// After a server stopped: stop the app's services, then run `on_shutdown`
/// unless the server failed.
async fn finish_serve(
    served: Result<(), Box<dyn std::error::Error>>,
    running: Option<super::app_services::RunningServices>,
    on_shutdown: Option<ShutdownFn>,
) -> Result<(), Box<dyn std::error::Error>> {
    stop_services(running).await;
    served?;
    run_shutdown_hook(on_shutdown).await;
    Ok(())
}

/// Which CSRF layer `runserver` mounts.
#[cfg(feature = "csrf")]
#[derive(Clone)]
enum CsrfMount {
    /// [`Cli::with_csrf`]: the cookie's `Secure` follows the session policy.
    SessionPolicy,
    /// [`Cli::with_csrf_config`]: the config decides.
    Explicit(crate::forms::csrf::CsrfConfig),
}

#[cfg(feature = "csrf")]
impl CsrfMount {
    /// `trusted` (`[security] csrf_trusted_origins`) adds to the config's own
    /// list; `exempt` exact paths to its exemptions; `token_apis` prefixes
    /// to its token-authenticated APIs.
    fn layer(
        self,
        trusted: &[String],
        exempt: &[String],
        token_apis: &[String],
    ) -> crate::forms::csrf::CsrfLayer {
        let mut cfg = match &self {
            Self::SessionPolicy => crate::forms::csrf::CsrfConfig::default(),
            Self::Explicit(cfg) => cfg.clone(),
        };
        add_missing(&mut cfg.trusted_origins, trusted);
        add_missing(&mut cfg.exempt_paths, exempt);
        add_missing(&mut cfg.token_api_prefixes, token_apis);
        match self {
            Self::SessionPolicy => crate::forms::csrf::layer_with_session_policy(cfg),
            Self::Explicit(_) => crate::forms::csrf::with_config(cfg),
        }
    }
}

/// Append each of `extra` that `list` lacks.
#[cfg(feature = "csrf")]
fn add_missing(list: &mut Vec<String>, extra: &[String]) {
    for item in extra {
        if !list.contains(item) {
            list.push(item.clone());
        }
    }
}

/// One-builder dispatcher. Hand it your API router (and optionally a
/// seed hook), call [`Cli::run`], and you're done.
#[must_use = "Cli does nothing until .run() is awaited"]
pub struct Cli {
    api: Router,
    seed: Option<SeedFn>,
    /// See [`Cli::before_serve`].
    before_serve: Option<SeedFn>,
    /// Ran after graceful shutdown drains the server, before `run`
    /// returns. Set via [`Cli::on_shutdown`] — the only place a job
    /// queue's `shutdown()` can actually execute.
    on_shutdown: Option<ShutdownFn>,
    /// Routers built from the serving pool, by mount path.
    nested: Vec<(String, NestFn)>,
    bind: String,
    /// Where `run-workers` answers its probes; `None` opens no port.
    probe_addr: Option<String>,
    /// `run-server --apex`; beats the env var and `[tenancy] apex_domain`.
    #[cfg(feature = "tenancy")]
    apex: Option<String>,
    migrations_dir: PathBuf,
    /// See [`Cli::migrate_on_boot`]; `None` defers to the settings.
    migrate_on_boot: Option<MigrateOnBoot>,
    tenancy: bool,
    /// Optional override for the framework's reserved URL prefixes
    /// (`/__login`, `/__admin`, `/__audit`, …). Plumbed through to
    /// [`crate::server::Builder::routes`] when [`Cli::tenancy`] is on.
    /// `None` keeps the defaults.
    #[cfg(feature = "tenancy")]
    routes: Option<crate::tenancy::RouteConfig>,
    /// See [`Cli::request_id`]; `None` = the default layer.
    request_id: Option<crate::middleware::request_id::RequestIdLayer>,
    /// See [`Cli::tenant_header`].
    #[cfg(feature = "tenancy")]
    tenant_header: Option<crate::tenancy::HeaderResolver>,
    /// See [`Cli::unresolved_tenant`].
    #[cfg(feature = "tenancy")]
    unresolved_tenant: Option<Router>,
    /// Bootstrap initializer used by the `init-tenancy` verb when
    /// [`Cli::tenancy`] is on. Defaults to
    /// [`crate::tenancy::init_tenancy`]; replaced by [`Cli::user_model`]
    /// to swap in a custom [`crate::tenancy::TenantUserModel`].
    #[cfg(feature = "tenancy")]
    init_tenancy_fn: crate::tenancy::manage::InitTenancyFn,
    /// Cloned [`Settings`] handle stored by [`Cli::with_settings`].
    /// Consumed at `runserver` time to apply layers (security_headers,
    /// CORS, access_log, body_limit) on top of the user's API
    /// router so a single `with_settings_from_env()` call drives
    /// the whole stack.
    #[cfg(feature = "config")]
    settings_for_layers: Option<crate::config::Settings>,
    /// A config that exists but does not load; `run` refuses to start.
    #[cfg(feature = "config")]
    settings_error: Option<crate::config::ConfigError>,
    /// When `true`, mounts `/health` + `/ready` endpoints on the
    /// API router at runserver time. Set via [`Cli::with_health`].
    /// Default `false` because operators sometimes want their own
    /// health endpoint shape (custom JSON, additional checks).
    health_endpoints: bool,
    /// Migrations dir handed to the operator console so it can
    /// create tenants. `None` = the create routes are not
    /// mounted. See `Cli::with_tenant_provisioning`.
    provisioning_dir: Option<std::path::PathBuf>,
    /// Per-tenant pool sizing. `None` = `TenantPoolsConfig::default()`.
    /// Set via [`Cli::with_tenant_pools`].
    #[cfg(feature = "tenancy")]
    tenant_pools: Option<crate::tenancy::TenantPoolsConfig>,
    /// See [`Cli::mcp_events`].
    #[cfg(feature = "mcp")]
    mcp_events: Option<crate::mcp::McpEvents>,
    /// See [`Cli::tenant_jobs`].
    #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
    tenant_jobs: Option<crate::jobs::TenantJobs>,
    /// See [`Cli::on_tenant_migrated`].
    #[cfg(feature = "tenancy")]
    migrated_hooks: crate::tenancy::MigratedHooks,
    /// See [`Cli::on_tenant_provisioned`].
    #[cfg(feature = "tenancy")]
    provision_hooks: crate::tenancy::provision_hooks::ProvisionHooks,
    /// See [`Cli::tenant_tasks`].
    #[cfg(feature = "tenancy")]
    tenant_tasks: Option<crate::server::TenantTasksFn>,
    /// See [`Cli::jobs`].
    #[cfg(feature = "jobs")]
    jobs: Option<super::app_services::BuildQueue>,
    /// See [`Cli::scheduler`].
    #[cfg(all(feature = "jobs", feature = "scheduler"))]
    scheduler: Option<super::app_services::BuildScheduler>,
    /// See [`Cli::mailer`].
    #[cfg(feature = "email")]
    mailer: Option<crate::email::BoxedMailer>,
    /// `None` = `ChainSecretsResolver::standard()`. Set via [`Cli::with_secrets`].
    #[cfg(feature = "tenancy")]
    secrets: Option<std::sync::Arc<dyn crate::tenancy::SecretsResolver>>,
    /// See [`Cli::brand_storage`].
    #[cfg(feature = "tenancy")]
    brand_storage: Option<crate::storage::BoxedStorage>,
    /// Set via [`Cli::require_sealed_secrets`].
    #[cfg(feature = "tenancy")]
    require_sealed_secrets: bool,
    /// Set via [`Cli::with_grant_source`]; installed before any verb runs.
    #[cfg(feature = "tenancy")]
    grant_source: Option<crate::auth::permissions::GrantSource>,
    /// Mounts registered via [`Cli::with_static`] and [`Cli::with_uploads`],
    /// nested at `runserver` time as `Router::nest(prefix, static_router(files))`.
    /// Empty by default — projects that already mount their own
    /// `static_files::static_router` keep doing it.
    #[cfg(feature = "_http_layers")]
    static_dirs: Vec<(String, crate::http::static_files::StaticFiles)>,
    /// CSRF middleware config registered via [`Cli::with_csrf`]. `None`
    /// means no CSRF layer, the default for JSON APIs: ViewSets answer
    /// 415 to a form body unless `accept_forms` is set. Form-driven apps
    /// opt in; the `template_views` routers carry their own layer.
    #[cfg(feature = "csrf")]
    csrf: Option<CsrfMount>,
    /// Set by [`Cli::with_trusted_proxies`]. Mounted outermost, so the
    /// access log and every per-IP limit see the client.
    real_ip: Option<crate::middleware::real_ip::RealIpLayer>,
    /// Set by [`Cli::error_format`]; wins over `[errors] format`.
    error_format: Option<crate::http::error_format::ErrorFormat>,
    /// Set by [`Cli::error_pages`], `Some(None)` for off; wins over `[errors]`.
    #[cfg(feature = "template_views")]
    error_pages: Option<Option<crate::http::error_pages::ErrorPagesLayer>>,
    /// When `true`, mounts [`crate::server::welcome::welcome_router`] at `/`
    /// at runserver time. Default off — projects that already have a
    /// root handler (or want a 404 on `/`) shouldn't have their route
    /// table silently rewritten by the framework. Set via
    /// [`Cli::with_welcome`].
    welcome_page: bool,
    /// When `true`, install `tracing-subscriber` from the loaded
    /// `Settings.logging` section before serving.
    /// Default off so existing projects that call
    /// `rustango::logging::setup()` themselves don't get a double
    /// init. The returned `WorkerGuard` (when a file sink is
    /// configured) is stashed on `Cli` for the lifetime of the
    /// runserver future.
    #[cfg(all(feature = "config", feature = "runtime"))]
    install_logging: bool,
    /// Added by [`Cli::command`].
    commands: Vec<command::Command>,
    /// Built and checked at [`Cli::run`]: registered plus `commands`.
    command_set: command::CommandSet,
}

impl Cli {
    /// Default builder — empty router, no seed, binds `RUSTANGO_BIND`, else
    /// `127.0.0.1:8080` (`0.0.0.0:8080` on prod and staging), migrations live
    /// in `./migrations`, single-tenant.
    #[must_use]
    pub fn new() -> Self {
        Self {
            api: Router::new(),
            seed: None,
            before_serve: None,
            on_shutdown: None,
            nested: Vec::new(),
            bind: std::env::var("RUSTANGO_BIND")
                .unwrap_or_else(|_| crate::env::default_bind(&crate::env::tier_from_env()).into()),
            probe_addr: None,
            #[cfg(feature = "tenancy")]
            apex: None,
            migrations_dir: PathBuf::from("./migrations"),
            migrate_on_boot: None,
            tenancy: false,
            request_id: None,
            #[cfg(feature = "tenancy")]
            routes: None,
            #[cfg(feature = "tenancy")]
            tenant_header: None,
            #[cfg(feature = "tenancy")]
            unresolved_tenant: None,
            #[cfg(feature = "tenancy")]
            init_tenancy_fn: crate::tenancy::init_tenancy,
            #[cfg(feature = "config")]
            settings_for_layers: None,
            #[cfg(feature = "config")]
            settings_error: None,
            health_endpoints: false,
            provisioning_dir: None,
            #[cfg(feature = "tenancy")]
            tenant_pools: None,
            #[cfg(feature = "mcp")]
            mcp_events: None,
            #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
            tenant_jobs: None,
            #[cfg(feature = "tenancy")]
            migrated_hooks: crate::tenancy::MigratedHooks::default(),
            #[cfg(feature = "tenancy")]
            provision_hooks: crate::tenancy::provision_hooks::ProvisionHooks::default(),
            #[cfg(feature = "tenancy")]
            tenant_tasks: None,
            #[cfg(feature = "jobs")]
            jobs: None,
            #[cfg(feature = "email")]
            mailer: None,
            #[cfg(all(feature = "jobs", feature = "scheduler"))]
            scheduler: None,
            #[cfg(feature = "tenancy")]
            secrets: None,
            #[cfg(feature = "tenancy")]
            brand_storage: None,
            #[cfg(feature = "tenancy")]
            require_sealed_secrets: false,
            #[cfg(feature = "tenancy")]
            grant_source: None,
            #[cfg(feature = "_http_layers")]
            static_dirs: Vec::new(),
            #[cfg(feature = "csrf")]
            csrf: None,
            real_ip: None,
            error_format: None,
            #[cfg(feature = "template_views")]
            error_pages: None,
            welcome_page: false,
            #[cfg(all(feature = "config", feature = "runtime"))]
            install_logging: false,
            commands: Vec::new(),
            command_set: command::CommandSet::default(),
        }
    }

    /// Add a verb of the app's own, listed in `--help`. Crates use
    /// [`register_command!`](crate::register_command) instead. A clash
    /// with a built-in verb makes [`Cli::run`] fail at startup.
    ///
    /// ```ignore
    /// Cli::new().command("greet", "Say hello", |mut ctx, args| async move {
    ///     writeln!(ctx.stdout(), "hello {}", args.join(" "))?;
    ///     Ok(())
    /// })
    /// ```
    ///
    /// With [`Cli::tenancy`], `--tenant <slug>` is taken out of the
    /// arguments and opens that tenant's pool
    /// ([`CommandContext::tenant_pool`]). `--all-tenants` calls the handler
    /// once per active tenant, one at a time: a failure does not stop the
    /// others, and the run's error names every tenant that failed.
    #[must_use]
    pub fn command<F, Fut>(mut self, name: &str, about: &str, handler: F) -> Self
    where
        F: Fn(CommandContext, Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        self.commands
            .push(command::Command::new(name, about, "this app", handler));
        self
    }

    /// The context a command runs with on `pool`.
    fn command_context(&self, pool: crate::sql::Pool) -> CommandContext {
        let ctx = CommandContext::new(pool);
        #[cfg(feature = "config")]
        let ctx = ctx.with_settings(self.settings_for_layers.clone());
        ctx
    }

    /// Override the framework's reserved URL prefixes. Equivalent to
    /// calling [`crate::server::Builder::routes`] directly when
    /// constructing the server outside of [`Cli`]. No-op when
    /// [`Cli::tenancy`] is not enabled (single-tenant projects don't
    /// have these reserved paths to begin with).
    ///
    /// ```ignore
    /// use rustango::tenancy::RouteConfig;
    ///
    /// rustango::manage::Cli::new()
    ///     .tenancy()
    ///     .routes(RouteConfig::friendly())   // /login, /admin, /audit
    ///     .api(urls::api())
    ///     .run().await
    /// ```
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn routes(mut self, routes: crate::tenancy::RouteConfig) -> Self {
        self.routes = Some(routes);
        self
    }

    /// What tenant users sign in with. Beats `[auth] login_field`.
    /// See [`crate::tenancy::configure_login_field`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn login_field(self, field: crate::auth::login_field::LoginField) -> Self {
        if !crate::tenancy::configure_login_field(field) {
            tracing::warn!(
                target: "rustango::tenancy::login",
                ignored = %field,
                kept = %crate::tenancy::login_field(),
                "login_field was already set; this call is ignored"
            );
        }
        self
    }

    /// The hasher chain every built-in password login verifies with, so
    /// users with an older hash (bcrypt, …) sign in and are moved to
    /// argon2id. Argon2id alone by default.
    ///
    /// # Panics
    /// As [`crate::auth::password_hashers::configure_password_hashers`].
    #[cfg(feature = "passwords")]
    #[must_use]
    pub fn password_hashers(
        self,
        chain: crate::auth::password_hashers::PasswordHasherChain,
    ) -> Self {
        if !crate::auth::password_hashers::configure_password_hashers(chain) {
            tracing::warn!(
                target: "rustango::passwords",
                "password_hashers was already set; this call is ignored"
            );
        }
        self
    }

    /// Settings for the request-id layer the framework mounts, e.g.
    /// `RequestIdLayer::always_generate()` to ignore ids from upstream.
    /// Don't also add the layer on your router: the outer one wins.
    #[must_use]
    pub fn request_id(mut self, layer: crate::middleware::request_id::RequestIdLayer) -> Self {
        self.request_id = Some(layer);
        self
    }

    /// Opt in to resolving the tenant from a header (`X-Org`) when no
    /// host matched; off by default. The prod tier refuses to boot
    /// without `allow_only` or `allow_any_tenant` on the resolver.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_header(mut self, resolver: crate::tenancy::HeaderResolver) -> Self {
        self.tenant_header = Some(resolver);
        self
    }

    /// With [`Cli::tenancy`], serve `router` where no tenant resolves.
    /// See [`crate::server::Builder::unresolved_tenant`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn unresolved_tenant(mut self, router: Router) -> Self {
        self.unresolved_tenant = Some(router);
        self
    }

    /// Mount the user's stateless API router. In single-database serving
    /// the pool is injected as `axum::Extension<rustango::sql::Pool>` on
    /// every backend, so handlers can pull it without managing state
    /// themselves. Under `Cli::tenancy` no pool is injected: handlers take
    /// the tenant's from the `Tenant` extractor.
    ///
    /// `Extension<rustango::sql::PgPool>` is no longer injected: a handler asking for
    /// it answers 500 "Missing request extension". Extract
    /// `Extension<rustango::sql::Pool>` and call `pool.as_postgres()`.
    #[must_use]
    pub fn api(mut self, router: Router) -> Self {
        self.api = router;
        self
    }

    /// The body format of the errors the framework answers itself (an
    /// unknown path, a wrong method, a rejected body, the rate limiter,
    /// a panic). Wins over `[errors] format`; the default is
    /// [`ErrorFormat::Rustango`](crate::http::error_format::ErrorFormat::Rustango).
    #[must_use]
    pub fn error_format(mut self, format: crate::http::error_format::ErrorFormat) -> Self {
        self.error_format = Some(format);
        self
    }

    /// The pages for 4xx/5xx responses; `None` turns them off. Wins over the
    /// `[errors]` settings. Not called and with no `[errors] enabled`, a page
    /// load in a browser gets the built-in page and nothing else changes.
    #[cfg(feature = "template_views")]
    #[must_use]
    pub fn error_pages(
        mut self,
        layer: impl Into<Option<crate::http::error_pages::ErrorPagesLayer>>,
    ) -> Self {
        self.error_pages = Some(layer.into());
        self
    }

    /// [`Cli::error_pages`], else `[errors]`, else pages for browsers.
    #[cfg(feature = "template_views")]
    fn resolved_error_pages(&self) -> Option<crate::http::error_pages::ErrorPagesLayer> {
        use crate::http::error_pages::ErrorPagesLayer;
        if let Some(set) = &self.error_pages {
            return set.clone();
        }
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            return ErrorPagesLayer::from_settings(s);
        }
        Some(ErrorPagesLayer::new().navigation_only())
    }

    /// [`Cli::error_format`], else `[errors] format`, else the default.
    ///
    /// # Errors
    /// An `[errors] format` that names no format.
    fn resolved_error_format(
        &self,
    ) -> Result<crate::http::error_format::ErrorFormat, crate::http::error_format::UnknownErrorFormat>
    {
        #[cfg(feature = "config")]
        let setting = self
            .settings_for_layers
            .as_ref()
            .and_then(|s| s.errors.format.as_deref())
            .map(str::parse::<crate::http::error_format::ErrorFormat>)
            .transpose()?;
        #[cfg(not(feature = "config"))]
        let setting = None;
        if let (Some(_), Some(_)) = (&self.error_format, &setting) {
            tracing::warn!(
                target: "rustango::manage",
                "[errors] format is ignored: the app already set Cli::error_format"
            );
        }
        Ok(self.error_format.clone().or(setting).unwrap_or_default())
    }

    /// Nest, at `path`, a router built from the pool `runserver` opens.
    /// Other verbs never build it, so they run without a database.
    ///
    /// ```ignore
    /// Cli::new().api(urls::api()).nest_with("/admin", urls::admin_router)
    /// ```
    ///
    /// Single-database serving only: `runserver` refuses it with
    /// [`Cli::tenancy`], whose pool is the registry's.
    #[must_use]
    pub fn nest_with<F>(self, path: impl Into<String>, router: F) -> Self
    where
        F: FnOnce(crate::sql::Pool) -> Router + Send + 'static,
    {
        self.try_nest_with(path, move |pool| {
            Ok::<_, std::convert::Infallible>(router(pool))
        })
    }

    /// [`Cli::nest_with`] for a builder that can fail, such as one that
    /// loads a session key: the error stops `runserver` and `check`.
    #[must_use]
    pub fn try_nest_with<F, E>(mut self, path: impl Into<String>, router: F) -> Self
    where
        F: FnOnce(crate::sql::Pool) -> Result<Router, E> + Send + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.nested.push((
            path.into(),
            Box::new(move |pool| router(pool).map_err(Into::into)),
        ));
        self
    }

    /// Insert demo or seed rows, such as a demo tenant or a first
    /// superuser. Runs on every `runserver` start after migrations (so
    /// it must be idempotent) and for no other verb. The hook receives
    /// the registry pool (or single-tenant pool when [`Cli::tenancy`]
    /// is off) as a tri-dialect [`crate::sql::Pool`].
    #[must_use]
    pub fn seed<F, Fut>(mut self, hook: F) -> Self
    where
        F: for<'a> FnOnce(&'a crate::sql::Pool) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
    {
        self.seed = Some(Box::new(move |pool| Box::pin(hook(pool))));
        self
    }

    /// Check the app can serve, such as "the master key opens every
    /// tenant key". Runs only on `runserver`, after migrations and
    /// [`Cli::seed`], before the port is bound; an error stops the
    /// start. Gets the same pool as [`Cli::seed`].
    ///
    /// ```no_run
    /// # use rustango::manage::Cli;
    /// # async fn check_keys(_: &rustango::sql::Pool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> { Ok(()) }
    /// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// Cli::new()
    ///     .before_serve(|pool| {
    ///         let pool = pool.clone();
    ///         async move { check_keys(&pool).await }
    ///     })
    ///     .run()
    ///     .await
    /// # }
    /// ```
    #[must_use]
    pub fn before_serve<F, Fut>(mut self, hook: F) -> Self
    where
        F: for<'a> FnOnce(&'a crate::sql::Pool) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
    {
        self.before_serve = Some(Box::new(move |pool| Box::pin(hook(pool))));
        self
    }

    /// Run a hook after the server has drained, before [`Cli::run`]
    /// returns — draining a job queue, flushing a metrics exporter,
    /// closing a pool.
    ///
    /// This is where `queue.shutdown()` belongs. Put *after* `run()` it
    /// is not reached on a signal that nothing handles.
    ///
    /// ```ignore
    /// let queue = Arc::new(InMemoryJobQueue::with_workers(4));
    /// let q = Arc::clone(&queue);
    /// Cli::new().api(routes)
    ///     .on_shutdown(move || async move { q.shutdown().await })
    ///     .run().await
    /// ```
    ///
    /// Runs on SIGINT and SIGTERM alike. It does not run on a crash or
    /// `SIGKILL`, so it is for a clean stop, not a durability guarantee
    /// — work that must survive a hard kill needs a persistent queue.
    #[must_use]
    pub fn on_shutdown<F, Fut>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_shutdown = Some(Box::new(move || Box::pin(hook())));
        self
    }

    /// Override the bind address. Defaults to `RUSTANGO_BIND` env, else
    /// loopback off the prod and staging tiers.
    #[must_use]
    pub fn bind(mut self, addr: impl Into<String>) -> Self {
        self.bind = addr.into();
        self
    }

    /// What `runserver` does with migrations at boot: `true` or
    /// [`MigrateOnBoot::Migrate`] (the default), [`MigrateOnBoot::Wait`]
    /// when a deploy Job migrates and replicas only wait, `false` or
    /// [`MigrateOnBoot::Off`]. Beats `[migrate] boot` and `[server] migrate_on_boot`.
    #[must_use]
    pub fn migrate_on_boot(mut self, mode: impl Into<MigrateOnBoot>) -> Self {
        self.migrate_on_boot = Some(mode.into());
        self
    }

    /// Auto-mount `/health` (liveness) and `/ready` (readiness +
    /// `SELECT 1`) endpoints on the API router at `runserver` time.
    /// Default off — operators sometimes ship custom health JSON
    /// or layer additional checks (Redis ping, queue depth, etc.)
    /// and don't want the framework's defaults colliding.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .api(urls::api())
    ///     .with_settings_from_env()
    ///     .with_health()
    ///     .run().await
    /// ```
    ///
    /// The mounted endpoints come from
    /// [`crate::http::health::health_router`] — `/health` always 200s,
    /// `/ready` 200s when the database is reachable and 503s
    /// otherwise. Production deployments wire the load balancer
    /// to `/ready` for traffic gating and `/health` for liveness
    /// probes.
    #[must_use]
    pub fn with_health(mut self) -> Self {
        self.health_endpoints = true;
        self
    }

    /// Size the per-tenant connection pools.
    ///
    /// Until this existed, `TenantPoolsConfig` was public and
    /// documented but unreachable from here: every path built
    /// `TenantPools::new(pool)`, which takes
    /// [`crate::tenancy::TenantPoolsConfig::default`], and
    /// `tenancy/pools.rs` reads no environment variables. The
    /// `RUSTANGO_DB_*` knobs are honoured by `sql::Pool` only, so they
    /// did not reach tenant pools either.
    ///
    /// It matters because connections multiply by tenant *and* by
    /// process. Twenty database-mode tenants at the default 16
    /// connections, across a web and a worker process, is 640 — against
    /// a stock `PostgreSQL` limit of 100. With no way to lower it, the
    /// only lever was the database server's own `max_connections`,
    /// which is the wrong place to size an application's pools and is
    /// frequently not the operator's to change.
    ///
    /// ```no_run
    /// use rustango::tenancy::TenantPoolsConfig;
    ///
    /// rustango::manage::Cli::new()
    ///     .tenancy()
    ///     .with_tenant_pools(TenantPoolsConfig::default()
    ///         .with_database_pool_max_connections(4)
    ///         .with_max_cached_database_pools(200));
    /// ```
    ///
    /// Past `max_cached_database_pools` the most idle tenant is
    /// evicted and reconnects on its next request. Set it above your
    /// tenant count to avoid the churn.
    ///
    /// Four caps can also come from `[tenancy]` in the settings, in either
    /// call order: a cap you changed here wins, one left at its default
    /// takes the setting.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn with_tenant_pools(mut self, config: crate::tenancy::TenantPoolsConfig) -> Self {
        self.tenant_pools = Some(config);
        self
    }

    /// [`Self::with_tenant_pools`]'s config with the `[tenancy]` caps in it.
    #[cfg(feature = "tenancy")]
    fn tenant_pools_config(&self) -> Option<crate::tenancy::TenantPoolsConfig> {
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            let config = self.tenant_pools.clone().unwrap_or_default();
            return Some(config.with_settings(&s.tenancy));
        }
        self.tenant_pools.clone()
    }

    /// Send MCP list changes (a skill granted or revoked, a tool added to a
    /// skill) to the open streams of every process, not only this one. Each
    /// change writes one row to the tenant's `rustango_events` table, with
    /// the change; a process polls a tenant once a second while it holds a
    /// stream of that tenant. `manage grant-skill` then reaches running
    /// servers too. Needs [`Cli::tenancy`].
    ///
    /// ```no_run
    /// use rustango::{manage::Cli, mcp::McpEvents};
    /// let _cli = Cli::new().tenancy().mcp_events(McpEvents::new());
    /// ```
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn mcp_events(mut self, events: crate::mcp::McpEvents) -> Self {
        self.mcp_events = Some(events);
        self
    }

    /// Run `jobs`' workers for every active tenant beside the tenancy
    /// server: started once the fleet is migrated, stopped after the drain
    /// and before [`Cli::on_shutdown`]. Handlers take `Extension<TenantJobs>`.
    /// Needs [`Cli::tenancy`]: `runserver` refuses it without.
    #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
    #[must_use]
    pub fn tenant_jobs(mut self, jobs: crate::jobs::TenantJobs) -> Self {
        self.tenant_jobs = Some(jobs);
        self
    }

    /// Run `hook` on each tenant after its migrations succeed: `dbmigrate
    /// apply`, `migrate`, `migrate-tenants`, the boot run, `create-tenant` and
    /// the operator console. Use it for the rows every tenant starts with.
    ///
    /// Write it so that running it again changes nothing: it runs in every
    /// run that finishes, also with no migration pending. An error fails that
    /// tenant only. [`TenantPools::on_tenant_migrated`](crate::tenancy::TenantPools::on_tenant_migrated)
    /// has the full rules. Needs [`Cli::tenancy`].
    ///
    /// ```no_run
    /// # use rustango::manage::Cli;
    /// # async fn add_default_plan(_: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> { Ok(()) }
    /// let cli = Cli::new().tenancy().on_tenant_migrated(|tenant| async move {
    ///     add_default_plan(tenant.pool()).await?;
    ///     Ok(())
    /// });
    /// # drop(cli);
    /// ```
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn on_tenant_migrated<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::TenantMigrated) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        self.migrated_hooks.push(hook);
        self
    }

    /// Run `hook` on each new tenant after its migrations and first admin,
    /// before it goes live: `create-tenant`, the operator console, the
    /// admin and the provisioning webhook. Use it to start the tenant's
    /// other services, or to make more databases with
    /// [`ProvisionContext::create_database`](crate::tenancy::ProvisionContext::create_database).
    /// A failure rolls the run back.
    /// [`TenantPools::on_tenant_provisioned`](crate::tenancy::TenantPools::on_tenant_provisioned)
    /// has the full rules. Needs [`Cli::tenancy`].
    ///
    /// ```no_run
    /// # use rustango::manage::Cli;
    /// let cli = Cli::new().tenancy().on_tenant_provisioned(|ctx| async move {
    ///     let extra = ctx.create_database("{own}_files").await?;
    ///     ctx.step("register_files", async move {
    ///         // Tell another service about `extra` here.
    ///         let _ = extra;
    ///         Ok(())
    ///     })
    ///     .await?;
    ///     Ok(())
    /// });
    /// # drop(cli);
    /// ```
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn on_tenant_provisioned<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::ProvisionContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        self.provision_hooks.push_provisioned(hook);
        self
    }

    /// Run `hook` when a tenant is purged, before its storage goes: undo
    /// what [`Cli::on_tenant_provisioned`] made outside rustango. Needs
    /// [`Cli::tenancy`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn on_tenant_purged<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::TenantPurged) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        self.provision_hooks.push_purged(hook);
        self
    }

    /// Make a new tenant's first admin in the app's own user table with
    /// `hook`, instead of a `rustango_users` superuser. Return the
    /// set-password link to hand over. Needs [`Cli::tenancy`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn on_first_admin<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::FirstAdminRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<crate::tenancy::AppAdmin, CommandError>> + Send + 'static,
    {
        self.provision_hooks.set_first_admin(hook);
        self
    }

    /// Fill each tenant's status panel in the operator console and the
    /// admin. Needs [`Cli::tenancy`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_status<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::StatusRequest) -> Fut + Send + Sync + 'static,
        Fut:
            Future<Output = Result<Vec<crate::tenancy::StatusLine>, CommandError>> + Send + 'static,
    {
        self.provision_hooks.set_status(hook);
        self
    }

    /// Name the database a saved server creates for a new tenant, over
    /// `[tenancy.provision] database_name`. Needs [`Cli::tenancy`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_database_name<F>(mut self, name: F) -> Self
    where
        F: Fn(&crate::tenancy::provision::ProvisionRequest) -> String + Send + Sync + 'static,
    {
        self.provision_hooks
            .set_database_name(crate::tenancy::provision_hooks::NameRule::Code(
                std::sync::Arc::new(name),
            ));
        self
    }

    /// Start the app's own background tasks with the server's tenant pools,
    /// such as a loop that visits every tenant. `start` gets a
    /// [`TenantPoolsHandle`](crate::tenancy::TenantPoolsHandle) once the
    /// fleet is migrated and before the server answers; spawn the work and
    /// return. An error stops the start.
    ///
    /// Called once in every `run-server` and every `run-workers` process:
    /// guard work that only one of them may do with a lock. A second call
    /// replaces the first. Needs [`Cli::tenancy`].
    ///
    /// ```no_run
    /// # use rustango::manage::Cli;
    /// # async fn tidy(_: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> { Ok(()) }
    /// let cli = Cli::new().tenancy().tenant_tasks(|pools| async move {
    ///     tokio::spawn(async move {
    ///         let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
    ///         loop {
    ///             tick.tick().await;
    ///             let run = pools.for_each_tenant(|_org, pool| async move { tidy(&pool).await });
    ///             match run.await {
    ///                 Ok(sweep) => println!("tidied {}, failed {}", sweep.succeeded(), sweep.failed()),
    ///                 Err(e) => eprintln!("no tenant list: {e}"),
    ///             }
    ///         }
    ///     });
    ///     Ok(())
    /// });
    /// # drop(cli);
    /// ```
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_tasks<F, Fut>(mut self, start: F) -> Self
    where
        F: FnOnce(crate::tenancy::TenantPoolsHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        self.tenant_tasks = Some(Box::new(move |pools| Box::pin(start(pools))));
        self
    }

    /// Build the app's job queue on the serving pool once boot has migrated
    /// it. `runserver` starts it,
    /// hands it to handlers as `Extension<Arc<Q>>`, and runs its
    /// `shutdown()` after the drain, before [`Cli::on_shutdown`]. Refused
    /// with [`Cli::tenancy`] (a queue in the registry): use [`Cli::tenant_jobs`].
    ///
    /// ```no_run
    /// use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry as _};
    /// use rustango::manage::Cli;
    ///
    /// #[derive(serde::Serialize, serde::Deserialize)]
    /// struct SendWelcome { user_id: i64 }
    ///
    /// impl Job for SendWelcome {
    ///     const NAME: &'static str = "send_welcome";
    ///     async fn run(&self) -> Result<(), JobError> { Ok(()) }
    /// }
    ///
    /// let _cli = Cli::new().jobs(|init| async move {
    ///     DatabaseJobQueue::ensure_table(init.pool()).await?;
    ///     let queue = DatabaseJobQueue::new(init.pool().clone());
    ///     queue.register::<SendWelcome>().await;
    ///     Ok(queue)
    /// });
    /// ```
    #[cfg(feature = "jobs")]
    #[must_use]
    pub fn jobs<Q, F, Fut>(mut self, build: F) -> Self
    where
        Q: crate::jobs::JobQueue + 'static,
        F: FnOnce(crate::jobs::JobsInit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Q, crate::jobs::JobsInitError>> + Send + 'static,
    {
        self.jobs = Some(super::app_services::erase_queue(build));
        self
    }

    /// Register the app's scheduler. `build` gets the same [`JobsInit`](crate::jobs::JobsInit)
    /// as [`Cli::jobs`] and returns the unstarted [`Scheduler`](crate::scheduler::Scheduler);
    /// `runserver` and `run-workers` start it after the queue and stop it
    /// before the queue. `run-server --no-scheduler` leaves it off. Refused with
    /// [`Cli::tenancy`]: its pool would be the registry's.
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use rustango::manage::Cli;
    /// use rustango::scheduler::Scheduler;
    ///
    /// let _cli = Cli::new().scheduler(|_init| {
    ///     let s = Scheduler::new();
    ///     s.every("sweep", Duration::from_secs(300), || async { /* ... */ });
    ///     s
    /// });
    /// ```
    #[cfg(all(feature = "jobs", feature = "scheduler"))]
    #[must_use]
    pub fn scheduler<F>(mut self, build: F) -> Self
    where
        F: FnOnce(&crate::jobs::JobsInit) -> crate::scheduler::Scheduler + Send + 'static,
    {
        self.scheduler = Some(Box::new(build));
        self
    }

    /// The process's one mailer, so there is one SMTP pool: handlers take
    /// `Extension<BoxedMailer>` and [`Cli::jobs`] gets it from
    /// [`JobsInit::mailer`](crate::jobs::JobsInit::mailer). Without it a
    /// set `[mail] backend` builds one. The prod tier refuses a mailer
    /// that keeps mail in the process (`console`, `memory`). `[mail]
    /// allow_recipients` limits this mailer too.
    #[cfg(feature = "email")]
    #[must_use]
    pub fn mailer(mut self, mailer: crate::email::BoxedMailer) -> Self {
        self.mailer = Some(mailer);
        self
    }

    /// [`Cli::mailer`], else the `[mail] backend` one; refused on prod
    /// when it keeps mail in the process.
    #[cfg(feature = "email")]
    fn resolve_mailer(
        &mut self,
        tier: &crate::env::Tier,
    ) -> Result<Option<crate::email::BoxedMailer>, Box<dyn std::error::Error>> {
        let mailer = match self.mailer.take() {
            #[cfg(feature = "config")]
            Some(m) => Some(match self.settings_for_layers.as_ref() {
                Some(s) => crate::email::limit_recipients(&s.mail, m)?,
                None => m,
            }),
            #[cfg(not(feature = "config"))]
            Some(m) => Some(m),
            #[cfg(feature = "config")]
            None => match self
                .settings_for_layers
                .as_ref()
                .filter(|s| s.mail.backend.is_some())
            {
                Some(s) => Some(crate::email::from_settings(&s.mail)?),
                None => None,
            },
            #[cfg(not(feature = "config"))]
            None => None,
        };
        // Outside `[mail] allow_recipients`, so a mail it refuses shows too.
        let mailer = mailer.map(crate::email::observed);
        if let Some(m) = &mailer {
            crate::weak_store::require_shared(
                crate::weak_store::SecurityStore::Mailer,
                m.as_ref(),
                tier,
            )?;
        }
        Ok(mailer)
    }

    /// The queue and mailer to start after boot; `None` when neither is set.
    #[allow(clippy::unnecessary_wraps, unused_mut)]
    fn app_services(
        &mut self,
        tier: &crate::env::Tier,
    ) -> Result<Option<super::app_services::AppServices>, Box<dyn std::error::Error>> {
        let mut any = false;
        #[cfg(feature = "jobs")]
        let queue = self.jobs.take();
        #[cfg(feature = "jobs")]
        {
            any |= queue.is_some();
        }
        #[cfg(all(feature = "jobs", feature = "scheduler"))]
        let scheduler = self.scheduler.take();
        #[cfg(all(feature = "jobs", feature = "scheduler"))]
        {
            any |= scheduler.is_some();
        }
        #[cfg(feature = "email")]
        let mailer = self.resolve_mailer(tier)?;
        #[cfg(feature = "email")]
        {
            any |= mailer.is_some();
        }
        Ok(any.then(|| super::app_services::AppServices {
            #[cfg(feature = "jobs")]
            queue,
            #[cfg(all(feature = "jobs", feature = "scheduler"))]
            scheduler,
            #[cfg(feature = "email")]
            mailer,
            #[cfg(feature = "config")]
            settings: self.settings_for_layers.clone(),
            tier: tier.clone(),
        }))
    }

    /// Store tenant logos and favicons in `storage` instead of the per-pod
    /// local dir; see [`crate::server::Builder::brand_storage`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn brand_storage(mut self, storage: crate::storage::BoxedStorage) -> Self {
        self.brand_storage = Some(storage);
        self
    }

    /// Open tenant `database_url` references with `resolver`, in the
    /// server and in every tenancy verb. Default:
    /// [`ChainSecretsResolver::standard`](crate::tenancy::ChainSecretsResolver::standard).
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn with_secrets(mut self, resolver: impl crate::tenancy::SecretsResolver) -> Self {
        self.secrets = Some(std::sync::Arc::new(resolver));
        self
    }

    /// Read tenant users' codenames from `source`, in the server and every
    /// verb. Installed before the verb runs; boot fails if a source is already set.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn with_grant_source(mut self, source: crate::auth::permissions::GrantSource) -> Self {
        self.grant_source = Some(source);
        self
    }

    /// Refuse to store a tenant URL with a password unsealed, in the server
    /// and every tenancy verb. Also on with `RUSTANGO_REQUIRE_SEALED_SECRETS=1`.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn require_sealed_secrets(mut self) -> Self {
        self.require_sealed_secrets = true;
        self
    }

    /// Let operators create tenants from the console —
    /// `/orgs/new`, the connection probe, and the provisioning run
    /// view + live stream.
    ///
    /// `migrations_dir` is where a new tenant's migrations come from;
    /// the same directory `migrate` uses, usually `"migrations"`.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .tenancy()
    ///     .with_tenant_provisioning("migrations")
    ///     .run()
    ///     .await
    /// ```
    ///
    /// **Off by default.** Creating a tenant is the most dangerous
    /// thing the console can do — it takes a database URL and
    /// connects to it — and every authenticated operator who can
    /// reach the console can use these routes, because `Operator` has
    /// no permission model. Turning it on is the deployment saying
    /// yes to that.
    ///
    /// Tenancy mode only; ignored without `.tenancy()`.
    #[must_use]
    pub fn with_tenant_provisioning(
        mut self,
        migrations_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.provisioning_dir = Some(migrations_dir.into());
        self
    }

    /// Auto-mount a [`crate::http::static_files::static_router`] at `prefix`
    /// serving files under `root_dir`. Repeat the call to mount more
    /// than one directory. Mount user uploads with [`Self::with_uploads`].
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .api(urls::api())
    ///     .with_static("/static", "./assets")
    ///     .with_uploads("/uploads", "./var/uploads")
    ///     .run().await
    /// ```
    ///
    /// Defaults from [`crate::http::static_files::StaticFiles::new`] —
    /// `Cache-Control: public, max-age=3600`, dotfiles 404, symlink
    /// escapes blocked. Projects that need finer control (immutable
    /// hash-named bundles, `.well-known` whitelisting) keep mounting
    /// `static_router` directly on their own router and skip this
    /// shortcut. Mount order is preserved — first registered prefix
    /// is checked first when paths overlap.
    #[cfg(feature = "_http_layers")]
    #[must_use]
    pub fn with_static(mut self, prefix: impl Into<String>, root_dir: impl Into<PathBuf>) -> Self {
        let prefix = prefix.into();
        crate::http::static_files::warn_if_uploads_prefix(&prefix);
        let files = crate::http::static_files::StaticFiles::new(root_dir);
        self.static_dirs.push((prefix, files));
        self
    }

    /// [`Self::with_static`] for files users uploaded: HTML, SVG and XML
    /// download instead of running on this origin
    /// ([`crate::http::static_files::StaticFiles::user_content`]).
    #[cfg(feature = "_http_layers")]
    #[must_use]
    pub fn with_uploads(mut self, prefix: impl Into<String>, root_dir: impl Into<PathBuf>) -> Self {
        let files = crate::http::static_files::StaticFiles::new(root_dir).user_content();
        self.static_dirs.push((prefix.into(), files));
        self
    }

    /// Auto-mount the [`crate::forms::csrf::CsrfLayer`] on the API
    /// router at `runserver` time using
    /// [`crate::forms::csrf::CsrfConfig::default`]. It enforces the
    /// token on POST/PUT/PATCH/DELETE for hand-written form handlers;
    /// the `template_views` routers already check it themselves.
    ///
    /// Default off — pure JSON APIs that authenticate via JWT
    /// (`Authorization: Bearer ...`) don't need CSRF and shouldn't
    /// pay the body-buffer cost on form-encoded POSTs that they'll
    /// reject anyway.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .api(urls::api())
    ///     .with_csrf()                      // form-driven app
    ///     .run().await
    /// ```
    ///
    /// The cookie's `Secure` follows `[security] secure_cookies`, like
    /// the session cookie. To set it or the name yourself, use
    /// [`Cli::with_csrf_config`] instead.
    #[cfg(feature = "csrf")]
    #[must_use]
    pub fn with_csrf(mut self) -> Self {
        self.csrf = Some(CsrfMount::SessionPolicy);
        self
    }

    /// Same as [`Cli::with_csrf`] but with explicit
    /// [`crate::forms::csrf::CsrfConfig`] — for projects that need a
    /// non-default cookie name (when stacking against another
    /// framework on the same host) or `Secure` flag in production.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .api(urls::api())
    ///     .with_csrf_config(rustango::forms::csrf::CsrfConfig::default().with_secure(true))
    ///     .run().await
    /// ```
    #[cfg(feature = "csrf")]
    #[must_use]
    pub fn with_csrf_config(mut self, cfg: crate::forms::csrf::CsrfConfig) -> Self {
        self.csrf = Some(CsrfMount::Explicit(cfg));
        self
    }

    /// Believe `X-Forwarded-For` from these proxies (IPs or CIDR blocks),
    /// so the access log and every per-IP limit, login throttling
    /// included, see the real client. Other peers' headers stay ignored.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .with_trusted_proxies(["127.0.0.1/32", "10.0.0.0/8"])?
    ///     .run().await
    /// ```
    ///
    /// # Errors
    /// An entry that is not an IP or CIDR block.
    pub fn with_trusted_proxies<I, S>(
        mut self,
        nets: I,
    ) -> Result<Self, crate::middleware::ip_filter::IpFilterError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.real_ip =
            Some(crate::middleware::real_ip::RealIpLayer::default().trust_proxies(nets)?);
        Ok(self)
    }

    /// Auto-mount [`crate::server::welcome::welcome_router`] at `/` so a fresh
    /// project boots to a friendly "rustango — it works!" page
    /// instead of an empty-router 404. Default off — projects that
    /// already have a root handler shouldn't have their route table
    /// silently rewritten.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .api(urls::api())
    ///     .with_welcome()                     // first-run friendliness
    ///     .run().await
    /// ```
    ///
    /// Mounted via `Router::merge`. When `urls::api()` already routes
    /// `GET /`, the welcome page is skipped with a warning. Drop the
    /// call once your own root handler is wired.
    #[must_use]
    pub fn with_welcome(mut self) -> Self {
        self.welcome_page = true;
        self
    }

    /// Install `tracing-subscriber` from the loaded
    /// [`crate::config::Settings::logging`] section at runserver
    /// time. Equivalent to calling
    /// [`crate::logging::Setup::from_settings`] yourself + holding
    /// onto the returned `WorkerGuard` for the process lifetime —
    /// just removes the boilerplate.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .with_settings_from_env()
    ///     .with_logging()                  // installs from Settings.logging
    ///     .api(urls::api())
    ///     .run().await
    /// ```
    ///
    /// Default off so projects that call `rustango::logging::setup()`
    /// themselves don't get a duplicate init. `tracing-subscriber`'s
    /// `try_init` would silently no-op on the second call anyway,
    /// but the explicit opt-in keeps the surface predictable.
    ///
    /// Call ordering: works regardless of where in the chain it
    /// sits — the install happens at `run()` time, not when
    /// `with_logging` is called. So
    /// `Cli::new().with_logging().with_settings_from_env()` and
    /// `Cli::new().with_settings_from_env().with_logging()` both
    /// install based on the final `Settings.logging` snapshot.
    #[cfg(all(feature = "config", feature = "runtime"))]
    #[must_use]
    pub fn with_logging(mut self) -> Self {
        self.install_logging = true;
        self
    }

    /// Apply values from a loaded `Settings` struct.
    /// Honors:
    ///
    /// - `Settings.server.bind` → bind address. The `RUSTANGO_BIND`
    ///   env var still wins (deploy-time overrides need to beat
    ///   committed config), and any subsequent explicit
    ///   [`Cli::bind`] call wins over both.
    /// - `Settings.server.runtime`, `max_connections` and the two connection
    ///   timeouts → the serve loop. Their env vars still win.
    /// - `Settings.tenancy.apex_domain` → the tenancy apex host.
    ///   `RUSTANGO_APEX_DOMAIN` still wins.
    /// - The four pool caps of `Settings.tenancy` → the tenant pools, where
    ///   [`Cli::with_tenant_pools`] left the default.
    /// - `Settings.database` (`host`, `user`, `name` and the like, or
    ///   `url`) → the database when no env var names one (`DB_*`,
    ///   `DATABASE_URL`, `RUSTANGO__DATABASE__*`).
    ///
    /// Future fields land here as the wiring catches up — the method
    /// is forward-compatible because every Settings field is
    /// `Option`-typed (a missing key falls through, doesn't reset).
    ///
    /// ```ignore
    /// let cfg = rustango::config::Settings::load_from_env()?;
    /// rustango::manage::Cli::new()
    ///     .with_settings(&cfg)
    ///     .api(urls::api())
    ///     .run().await
    /// ```
    #[cfg(feature = "config")]
    #[must_use]
    pub fn with_settings(mut self, s: &crate::config::Settings) -> Self {
        // Resolution priority for bind (most-specific wins):
        //   1. an explicit `.bind(...)` call AFTER this one
        //   2. `RUSTANGO_BIND` env var
        //   3. `Settings.server.bind` (this branch)
        //   4. the tier's fallback (Cli::new: loopback off prod/staging)
        //
        // Env wins over TOML so deploy-time emergency overrides
        // don't require a config push + restart.
        if std::env::var("RUSTANGO_BIND").is_err() {
            if let Some(bind) = s.server.bind.as_deref() {
                self.bind = bind.to_owned();
            }
        }

        // Below every env var in the one URL resolver; first call wins.
        crate::env::set_settings_database(&s.database);

        // `[tenancy] apex_domain` was parsed and dropped.
        // Process-wide like the cookie policy below; env still wins.
        #[cfg(feature = "tenancy")]
        if let Some(apex) = s.tenancy.apex_domain.as_deref() {
            crate::tenancy::server::set_apex_domain_setting(apex);
        }
        #[cfg(all(feature = "tenancy", feature = "sso"))]
        if let Some(host) = s.tenancy.sso_central_host.as_deref() {
            crate::tenancy::server::set_sso_central_host_setting(host);
        }

        // `[tenancy.schema_aliases]`: checked against the models now, so a
        // bad rule stops boot rather than the first query.
        #[cfg(feature = "tenancy")]
        if let Some(aliases) = &s.tenancy.schema_aliases {
            let installed = aliases
                .rule()
                .and_then(|rule| crate::tenancy::install_schema_aliases(rule));
            if let Err(e) = installed {
                self.settings_error = Some(crate::config::ConfigError::Shape(
                    <toml::de::Error as serde::de::Error>::custom(e.to_string()),
                ));
            }
        }
        #[cfg(not(feature = "tenancy"))]
        if s.tenancy.schema_aliases.is_some() {
            self.settings_error = Some(crate::config::ConfigError::Shape(
                <toml::de::Error as serde::de::Error>::custom(
                    "[tenancy.schema_aliases] needs rustango's `tenancy` feature",
                ),
            ));
        }
        // `[tenancy.provision]`: how a tenant made by name only is named and placed.
        #[cfg(feature = "tenancy")]
        if let Some(p) = &s.tenancy.provision {
            if let Err(e) = crate::tenancy::provision_hooks::set_provision_settings(
                p.database_name.as_deref(),
                p.default_server.as_deref(),
            ) {
                self.settings_error = Some(crate::config::ConfigError::Shape(
                    <toml::de::Error as serde::de::Error>::custom(e),
                ));
            }
        }
        #[cfg(not(feature = "tenancy"))]
        if s.tenancy.provision.is_some() {
            self.settings_error = Some(crate::config::ConfigError::Shape(
                <toml::de::Error as serde::de::Error>::custom(
                    "[tenancy.provision] needs rustango's `tenancy` feature",
                ),
            ));
        }

        // Pool sizing + timeouts, applied by every pool this process
        // opens. Process-wide and first-call-wins, like the cookie
        // policy below, because the pools it tunes are built later by
        // verbs that never see `Settings`. Env wins over these values —
        // the same precedence `bind` uses just above.
        //
        // Call this as early as possible: a pool opened before it lands
        // runs on environment defaults, and `configure_pools` warns when
        // that has happened rather than leaving it to be discovered
        // under load.
        let _ = crate::sql::configure_pools(s.database.pool_tuning());

        // Settings.routes → RouteConfig. Build the right preset
        // (friendly default / legacy) and apply per-field
        // overrides on top, so the TOML can mix-and-match.
        // Single-tenant builds (no `tenancy` feature) skip this
        // branch — RouteConfig is a tenancy-only construct.
        #[cfg(feature = "tenancy")]
        {
            let mut routes = routes_from_settings(&s.routes, self.routes.take());
            // `[admin] url_prefix` beats `[routes] admin_url`, as on the single-db admin.
            if let Some(prefix) = s.admin.url_prefix.as_deref().filter(|p| !p.is_empty()) {
                routes.admin_url = prefix.trim_end_matches('/').to_owned();
            }
            if let Some(timeout) = s.admin.session_timeout() {
                routes.tenant_idle_timeout = Some(timeout);
            }
            if let Some(link) = &s.admin.docs_link {
                routes.docs_link = link.clone();
            }
            self.routes = Some(routes);
        }

        // Audit N2 — set the tenancy console-cookie `Secure` policy
        // fail-closed: cookies are `Secure` unless `security.secure_cookies`
        // is explicitly `false` (e.g. dev_settings.toml for local HTTP).
        // Process-wide so the operator + tenant consoles honor it without
        // per-Builder wiring; first call wins, like the other boot globals.
        // Same gate as `crate::auth::signed_cookie`: without it there is no cookie to mark.
        #[cfg(any(feature = "admin", feature = "tenancy", feature = "csrf"))]
        let _ = crate::auth::signed_cookie::set_secure_cookies(
            s.security.secure_cookies.unwrap_or(true),
        );

        // Login limits and the hash-slot wait; code-side config wins.
        apply_login_settings(&s.auth);

        // The error pages are a `template_views` layer; without it the key is inert.
        #[cfg(not(feature = "template_views"))]
        if s.errors.enabled == Some(true) {
            tracing::warn!(
                target: "rustango::manage",
                "[errors] enabled = true does nothing: the error pages need rustango's `template_views` feature"
            );
        }

        // `[server] trusted_proxies`; an earlier `with_trusted_proxies` wins.
        if self.real_ip.is_none() && !s.server.trusted_proxies.is_empty() {
            match crate::middleware::real_ip::RealIpLayer::default()
                .trust_proxies(&s.server.trusted_proxies)
            {
                Ok(layer) => self.real_ip = Some(layer),
                Err(e) => {
                    self.settings_error = Some(crate::config::ConfigError::Shape(
                        <toml::de::Error as serde::de::Error>::custom(format!(
                            "[server] trusted_proxies: {e}"
                        )),
                    ));
                }
            }
        }

        // Stash a clone for `runserver` to apply layered settings
        // (security_headers, CORS, access_log, body_limit) on top
        // of the user's `api` Router. Done at run time rather than
        // here because `.api(...)` may be called either before or
        // after `.with_settings(...)` and we want consistent
        // behavior either way.
        self.settings_for_layers = Some(s.clone());
        self
    }

    /// Convenience: run `Settings::load_from_env()` and apply via
    /// [`Cli::with_settings`]. Equivalent to:
    ///
    /// ```ignore
    /// let cfg = rustango::config::Settings::load_from_env()?;
    /// rustango::manage::Cli::new().with_settings(&cfg)
    /// ```
    ///
    /// With no `config/default.toml` the [`Cli`] warns and runs on its
    /// defaults (louder on the prod tier). Any other load error (bad TOML, a value of the wrong type, a bad
    /// `RUSTANGO__*` override) makes [`Cli::run`] fail instead.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn with_settings_from_env(self) -> Self {
        self.with_loaded_settings(crate::config::Settings::load_from_env())
    }

    /// [`Cli::with_settings_from_env`] for a result you already loaded,
    /// so one load can also feed the admin. Same missing-file policy.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn with_loaded_settings(
        self,
        loaded: Result<crate::config::Settings, crate::config::ConfigError>,
    ) -> Self {
        self.with_loaded_settings_on_tier(loaded, &crate::env::tier_from_env())
    }

    /// A missing config only warns, prod included: env-only containers must boot.
    #[cfg(feature = "config")]
    fn with_loaded_settings_on_tier(
        mut self,
        loaded: Result<crate::config::Settings, crate::config::ConfigError>,
        tier: &str,
    ) -> Self {
        match loaded {
            Ok(cfg) => self.with_settings(&cfg),
            Err(e) if e.is_missing_config() => {
                if crate::env::is_prod_tier(tier) {
                    tracing::warn!(target: "rustango::manage", error = %e, "Cli::with_settings_from_env: no config file on the prod tier; no [security] layers are applied");
                } else {
                    tracing::warn!(target: "rustango::manage", error = %e, "Cli::with_settings_from_env: no config file; running on Cli defaults");
                }
                self
            }
            Err(e) => {
                self.settings_error = Some(e);
                self
            }
        }
    }

    /// The config error `run` refuses to start on, if any.
    #[cfg(feature = "config")]
    fn boot_settings_error(&self) -> Option<&crate::config::ConfigError> {
        self.settings_error.as_ref()
    }

    /// Override the migrations directory. Defaults to `./migrations`.
    #[must_use]
    pub fn migrations_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.migrations_dir = dir.into();
        self
    }

    /// Switch dispatch to the multi-tenant code path —
    /// [`crate::tenancy::manage::run`] handles `create-tenant`,
    /// `migrate-tenants`, `create-operator`, `create-user` plus every
    /// single-tenant verb. `runserver` defers to
    /// [`crate::server::Builder`].
    #[must_use]
    pub fn tenancy(mut self) -> Self {
        self.tenancy = true;
        self
    }

    /// Check a custom tenant user model at startup. Declaring the model on
    /// `rustango_users` is what selects it; this call panics if it lacks a
    /// [`REQUIRED_USER_COLUMNS`](crate::tenancy::REQUIRED_USER_COLUMNS)
    /// column, instead of the first login failing.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .api(apps::api())
    ///     .tenancy()
    ///     .user_model::<myapp::AppUser>()
    ///     .run().await
    /// ```
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn user_model<U: crate::tenancy::TenantUserModel>(self) -> Self {
        if let Err(e) = crate::tenancy::validate_tenant_user_schema(U::SCHEMA) {
            panic!("Cli::user_model: {e}");
        }
        self
    }

    /// Read argv, dispatch.
    ///
    /// # Errors
    /// Surfaces whatever the underlying dispatcher / server returns.
    pub async fn run(self) -> Result<(), Box<dyn std::error::Error>> {
        self.run_with_args(std::env::args().skip(1).collect()).await
    }

    /// [`Cli::run`] on `args` instead of the process's (no program name).
    ///
    /// # Errors
    /// As [`Cli::run`].
    pub async fn run_with_args(
        mut self,
        mut args: Vec<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Before any verb can read a permission, which would fix the framework tables.
        #[cfg(feature = "tenancy")]
        if let Some(source) = self.grant_source.take() {
            crate::auth::permissions::set_grant_source(source)
                .map_err(|e| format!("refusing to start: {e}"))?;
        }
        #[cfg(feature = "tenancy")]
        if !self.tenancy && !self.migrated_hooks.is_empty() {
            return Err(
                "Cli::on_tenant_migrated runs once per tenant and needs .tenancy(); \
                        a single-database app uses Cli::seed"
                    .into(),
            );
        }
        #[cfg(feature = "tenancy")]
        if !self.tenancy && !self.provision_hooks.is_empty() {
            return Err(
                "Cli::on_tenant_provisioned and the other provisioning hooks need .tenancy()"
                    .into(),
            );
        }
        self.command_set = command::CommandSet::build(&self.commands)?;
        // The setting is the process default, so tasks the server spawns see it too.
        if let Some(t) = self.table_lock_setting()? {
            t.install();
        }
        let table_lock = crate::migrate::take_table_lock_flag(&mut args)?
            .unwrap_or_else(crate::migrate::TableLockTimeout::current);
        let verb = args.first().map_or("", String::as_str);
        #[cfg(feature = "mcp")]
        if let Some(events) = self.mcp_events.take() {
            if !self.tenancy {
                return Err(
                    "Cli::mcp_events writes to the tenants' databases and needs .tenancy()".into(),
                );
            }
            // Any other verb loads the secret when it first changes a grant.
            let set = if crate::logging::is_long_running_verb(verb) {
                events.install()
            } else {
                events.install_lazily()
            };
            set.map_err(|e| format!("Cli::mcp_events: {e}"))?;
        }
        // A management verb's stdout is its output (`dumpdata > fx.json`),
        // so its logs go to stderr, also through `#[rustango::main]`'s subscriber.
        if !crate::logging::is_long_running_verb(verb) {
            crate::logging::console_to_stderr();
        }
        #[cfg(feature = "config")]
        if let Some(e) = self.boot_settings_error() {
            return Err(format!(
                "refusing to start on a broken config: {}",
                crate::error::display_chain(e)
            )
            .into());
        }
        // `[theme] css` restyles every built-in page; a bad path refuses boot.
        #[cfg(feature = "config")]
        if crate::logging::is_server_verb(verb) {
            if let Some(s) = self.settings_for_layers.as_ref() {
                crate::styles::apply_settings(s)
                    .map_err(|e| -> Box<dyn std::error::Error> { e })?;
            }
        }
        // Install logging here (the outermost dispatch
        // point) so the WorkerGuard outlives BOTH the runserver
        // future AND the management-verb dispatch path. Installing
        // inside `runserver` would let the guard drop early when
        // `runserver_tenancy` consumes `self`. Holding it here
        // until `run()` returns covers every verb cleanly.
        #[cfg(all(feature = "config", feature = "runtime"))]
        let _logging_guard = if self.install_logging {
            let s = self
                .settings_for_layers
                .as_ref()
                .map(|s| s.logging.clone())
                .unwrap_or_default();
            crate::logging::Setup::from_settings(&s).install()
        } else {
            None
        };
        // After logging, so the warning is seen.
        #[cfg(all(
            feature = "config",
            any(feature = "admin", feature = "tenancy", feature = "csrf")
        ))]
        if crate::logging::is_server_verb(verb) {
            let off = self
                .settings_for_layers
                .as_ref()
                .is_some_and(|s| s.security.secure_cookies == Some(false));
            let env = std::env::var("RUSTANGO_ENV").ok();
            // An earlier `set_secure_cookies(true)` beats the setting.
            match plain_cookies_warning(off, env.as_deref()) {
                Some(warning) if !crate::auth::signed_cookie::secure_cookies() => {
                    tracing::warn!(target: "rustango::manage", "{warning}");
                }
                _ => {}
            }
        }
        let run = async move {
            let verb = args.first().map_or("", String::as_str);
            match verb {
                // The hyphenated `run-server` form is what
                // `--help` has advertised since the start, but only the
                // unhyphenated `runserver` reached `runserver()` — the
                // hyphenated form would otherwise fall through to `dispatch()` →
                // `tenancy::manage::run_with_init`, which **silently
                v if crate::logging::is_long_running_verb(v) => {
                    // One `serve` await for both verbs: two would double the future's size.
                    let (role, rest) = (
                        if v == "run-workers" {
                            Role::Workers
                        } else {
                            Role::Server
                        },
                        args.get(1..).unwrap_or_default(),
                    );
                    let help = match role {
                        Role::Server => self.take_serve_args(rest)?,
                        Role::Workers => self.take_worker_args(rest)?,
                    };
                    match help {
                        Some(help) => {
                            println!("{help}");
                            Ok(())
                        }
                        None => self.serve(role).await,
                    }
                }
                _ => self.dispatch(args).await,
            }
        };
        // Boxed: the server future is large, and a test thread's stack is small.
        crate::migrate::with_table_lock_timeout(table_lock, Box::pin(run)).await
    }

    /// `[migrate] table_lock_timeout_secs`, checked.
    #[allow(clippy::unused_self)]
    fn table_lock_setting(
        &self,
    ) -> Result<Option<crate::migrate::TableLockTimeout>, crate::migrate::MigrateError> {
        #[cfg(feature = "config")]
        if let Some(n) = self
            .settings_for_layers
            .as_ref()
            .and_then(|s| s.migrate.table_lock_timeout_secs)
        {
            return crate::migrate::TableLockTimeout::from_secs(n).map(Some);
        }
        Ok(None)
    }

    /// `[migrate] database_url`: the migrator's own connection, past a pooler.
    #[allow(clippy::unused_self)]
    fn migrator_url(&self) -> Option<String> {
        #[cfg(feature = "config")]
        if let Some(url) = self
            .settings_for_layers
            .as_ref()
            .and_then(|s| s.migrate.database_url.clone())
        {
            return Some(url);
        }
        None
    }

    /// The boot migration's own pool on `[migrate] database_url`; `None`
    /// migrates on the app's pool.
    async fn migrator_pool(&self) -> Result<Option<crate::sql::Pool>, Box<dyn std::error::Error>> {
        let Some(url) = self.migrator_url() else {
            return Ok(None);
        };
        let shown = crate::sql::connect_diagnosis::redact(&url);
        tracing::info!(target: "rustango::migrate", url = %shown, "migrating through [migrate] database_url");
        crate::sql::Pool::connect(&url)
            .await
            .map(Some)
            .map_err(|e| format!("[migrate] database_url ({shown}): {e}").into())
    }

    /// Apply `run-workers`' flags, over the `[workers]` settings.
    fn take_worker_args(&mut self, args: &[String]) -> Result<Option<String>, ArgError> {
        use super::workers::WorkerArgs;
        match super::workers::parse_args(args)? {
            WorkerArgs::Help(text) => Ok(Some(text)),
            WorkerArgs::Run { probe_addr } => {
                #[cfg(feature = "config")]
                let setting = self
                    .settings_for_layers
                    .as_ref()
                    .and_then(|s| s.workers.probe_addr.as_deref());
                #[cfg(not(feature = "config"))]
                let setting = None;
                self.probe_addr = super::workers::probe_addr(probe_addr, setting);
                Ok(None)
            }
        }
    }

    /// Apply `run-server`'s flags; `Some` is the usage text to print instead.
    fn take_serve_args(&mut self, args: &[String]) -> Result<Option<String>, ArgError> {
        match serve_args::parse(args, self.tenancy)? {
            serve_args::ServeArgs::Help(text) => Ok(Some(text)),
            serve_args::ServeArgs::Serve {
                bind,
                apex,
                no_scheduler,
            } => {
                #[cfg(all(feature = "jobs", feature = "scheduler"))]
                if no_scheduler {
                    self.scheduler = None;
                }
                #[cfg(not(all(feature = "jobs", feature = "scheduler")))]
                let _ = no_scheduler;
                if let Some(bind) = bind {
                    self.bind = bind;
                }
                #[cfg(feature = "tenancy")]
                if apex.is_some() {
                    self.apex = apex;
                }
                #[cfg(not(feature = "tenancy"))]
                let _ = apex;
                Ok(None)
            }
        }
    }

    /// A tenancy verb on the registry at `url`, its backend picked from the
    /// scheme on every build; `lazy` opens it without dialling.
    #[cfg(feature = "tenancy")]
    async fn run_tenancy_url<W: std::io::Write + Send>(
        &self,
        url: &str,
        lazy: bool,
        args: Vec<String>,
        out: &mut W,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match open_registry(url, lazy).await? {
            #[cfg(feature = "postgres")]
            crate::sql::Pool::Postgres(p) => self.run_tenancy_verb_to(p, url, args, out).await,
            #[cfg(feature = "mysql")]
            crate::sql::Pool::Mysql(p) => self.run_tenancy_verb_to(p, url, args, out).await,
            #[cfg(feature = "sqlite")]
            crate::sql::Pool::Sqlite(p) => self.run_tenancy_verb_to(p, url, args, out).await,
        }
    }

    /// The one place a tenancy verb gets its `TenantPools`, on every backend:
    /// the SQLite / MySQL arms each built their own and dropped
    /// `with_tenant_pools` and `user_model`.
    #[cfg(feature = "tenancy")]
    async fn run_tenancy_verb_to<DB: crate::tenancy::TenantDb, W: std::io::Write + Send>(
        &self,
        registry: crate::sql::DbPool<DB>,
        url: &str,
        args: Vec<String>,
        out: &mut W,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut pools = match self.secrets.clone() {
            Some(r) => crate::tenancy::TenantPools::with_secrets(registry, r),
            None => crate::tenancy::TenantPools::new(registry),
        };
        if self.require_sealed_secrets {
            pools = pools.require_sealed_secrets();
        }
        if let Some(cfg) = self.tenant_pools_config() {
            pools = pools.config(cfg);
        }
        let pools = pools
            .with_migrated_hooks(&self.migrated_hooks)
            .with_provision_hooks(&self.provision_hooks);
        if let Some(cmd) = args.first().and_then(|v| self.command_set.get(v)).cloned() {
            crate::tenancy::boot_checks(&pools).await?;
            let ctx = self.command_context(pools.registry_pool());
            let pools = crate::tenancy::TenantPoolsHandle::new(std::sync::Arc::new(pools));
            return command::run_tenancy(&cmd, ctx, pools, args[1..].to_vec())
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e });
        }
        crate::tenancy::manage::run_from_cli(
            &pools,
            url,
            &self.migrations_dir,
            args,
            out,
            self.init_tenancy_fn,
            crate::tenancy::manage::CliFacts {
                provisioning: self.provisioning_dir.is_some(),
                brand_storage: self.brand_storage.clone(),
            },
        )
        .await?;
        Ok(())
    }

    /// Verbs that need no database at all, run before any pool is
    /// constructed: `connect_lazy` validates the URL scheme against
    /// the enabled backends, so a stale `postgres://` in a SQLite-only build
    /// could not print `--help`. `None` when `args` names another verb.
    fn run_pool_free<W: std::io::Write>(
        &self,
        args: &[String],
        out: &mut W,
    ) -> Option<Result<(), Box<dyn std::error::Error>>> {
        // A tenancy project has its own help — it lists `create-tenant`,
        // `create-operator`, `create-user` and the rest of the tenancy
        // verbs, which the plain migration runner knows nothing about.
        // (Caught by `cookbook_blog`'s `cli_help_works_without_database_url`.)
        #[cfg(feature = "tenancy")]
        if self.tenancy
            && matches!(
                args.first().map(String::as_str),
                None | Some("") | Some("help") | Some("--help") | Some("-h")
            )
        {
            return Some(
                crate::tenancy::manage::write_help(out, &self.migrations_dir)
                    .map_err(Into::into)
                    .and_then(|()| self.command_set.write_help(out).map_err(Into::into)),
            );
        }
        // The tenancy scaffolder, with `--with-bootstrap-migration` and
        // the tenancy `manage` bin; the plain one shadowed it.
        #[cfg(feature = "tenancy")]
        if self.tenancy && args.first().map(String::as_str) == Some("startapp") {
            return Some(
                crate::tenancy::manage::startapp(&args[1..], &self.migrations_dir, out)
                    .map_err(Into::into),
            );
        }

        let res = crate::manage::migrate::run_pool_free(args, &self.migrations_dir, out)
            .map(|r| r.map_err(Into::into))?;
        if res.is_ok() && is_help_verb(args) {
            return Some(self.command_set.write_help(out).map_err(Into::into));
        }
        Some(res)
    }

    async fn dispatch(mut self, args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
        // `dbshell` needs DATABASE_URL but NOT a sqlx pool — it execs
        // the native client (psql / mysql / sqlite3). Handle it before
        // the pool dance so it works even when sqlx can't connect
        // (e.g. tunnel-only setups, fresh-clone scenarios).
        if matches!(args.first().map(String::as_str), Some("dbshell")) {
            match crate::cli_args::no_args(&args[1..], "dbshell") {
                Err(e) if e.is_help() => {
                    println!("{e}");
                    return Ok(());
                }
                checked => checked?,
            }
            let url = crate::env::database_url_or_advice()?;
            // `dbshell::run` swaps the process or exits with the client's
            // status; it only comes back with an error.
            match crate::dbshell::run(&url)? {}
        }

        if let Some(res) = self.run_pool_free(&args, &mut std::io::stdout()) {
            return res;
        }

        // Verbs that print info and never touch the DB. We let these
        // run even when DATABASE_URL is unset so users can scaffold or
        // read help without configuring Postgres first.
        let dbmigrate_offline = args.first().map(String::as_str) == Some("dbmigrate")
            && crate::migrate::v2::cli::pool_free(&args[1..]);
        let no_db_verb = dbmigrate_offline
            || matches!(
                args.first().map(String::as_str),
                Some("help")
                    | Some("--help")
                    | Some("-h")
                    | Some("startapp")
                    | Some("makemigrations")
                    | Some("docs")
                    | Some("version")
                    | Some("--version")
                    | Some("make:viewset")
                    | Some("make:views")
                    | Some("make:serializer")
                    | Some("make:form")
                    | Some("make:job")
                    | Some("make:notification")
                    | Some("make:middleware")
                    | Some("make:test")
            );
        let migrator = args
            .first()
            .is_some_and(|v| MIGRATOR_VERBS.contains(&v.as_str()));
        let url = match self.migrator_url().filter(|_| migrator) {
            Some(url) => url,
            None => match crate::env::database_url_or_advice() {
                Ok(url) => url,
                // Never dialled; the scheme only has to be a compiled-in backend.
                Err(_) if no_db_verb => {
                    if cfg!(feature = "postgres") {
                        "postgres://offline".into()
                    } else if cfg!(feature = "sqlite") {
                        "sqlite::memory:".into()
                    } else {
                        "mysql://offline".into()
                    }
                }
                Err(e) => return Err(e.into()),
            },
        };

        #[cfg(feature = "tenancy")]
        if self.tenancy {
            return self
                .run_tenancy_url(&url, no_db_verb, args, &mut std::io::stdout())
                .await;
        }
        #[cfg(not(feature = "tenancy"))]
        if self.tenancy {
            return Err("Cli::tenancy() requires the `tenancy` feature".into());
        }

        // `manage::migrate::run` accepts `&Pool` now, so the
        // non-tenancy dispatch path opens through `Pool::connect()`
        // which routes by URL scheme to PG / MySQL / SQLite. This is
        // what makes `cargo run -- migrate` work against a sqlite
        // DATABASE_URL without going through the `runserver_tenancy`
        // path.
        // `redact`, not `url`: this string goes to a terminal and into
        // whatever log is capturing it, and a DATABASE_URL has a
        // password in it. The error itself already names the endpoint
        // it tried (see `sql::connect_diagnosis`), so nothing useful is
        // lost.
        let shown = crate::sql::connect_diagnosis::redact(&url);
        let pool = if no_db_verb {
            crate::sql::Pool::connect_lazy(&url)
                .map_err(|e| format!("connect_lazy({shown}): {e}").into())
                as Result<_, Box<dyn std::error::Error>>
        } else {
            crate::sql::Pool::connect(&url)
                .await
                .map_err(|e| format!("connect({shown}): {e}").into())
                as Result<_, Box<dyn std::error::Error>>
        }?;
        if let Some(cmd) = args.first().and_then(|v| self.command_set.get(v)).cloned() {
            return cmd
                .call(self.command_context(pool), args[1..].to_vec())
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e });
        }
        if args.first().map(String::as_str) == Some("check") {
            self.build_nested(&pool)?;
        }
        crate::manage::migrate::run(&pool, &self.migrations_dir, args).await?;
        Ok(())
    }

    /// Build, and drop, every [`Cli::nest_with`] router, so `check --deploy`
    /// audits the admins `runserver` would mount.
    fn build_nested(&mut self, pool: &crate::sql::Pool) -> Result<(), Box<dyn std::error::Error>> {
        for (_, build) in std::mem::take(&mut self.nested) {
            drop(build(pool.clone()).map_err(|e| -> Box<dyn std::error::Error> { e })?);
        }
        Ok(())
    }

    /// `[migrate] boot_stale_after_secs`, else [`BOOT_STALE_AFTER`].
    fn boot_stale_after(&self) -> std::time::Duration {
        #[cfg(feature = "config")]
        if let Some(n) = self
            .settings_for_layers
            .as_ref()
            .and_then(|s| s.migrate.boot_stale_after_secs)
        {
            return std::time::Duration::from_secs(n);
        }
        BOOT_STALE_AFTER
    }

    /// `[migrate] fleet_*`: how the boot fleet run goes (8.3).
    #[cfg(feature = "tenancy")]
    #[allow(clippy::unused_self)]
    fn boot_fleet_options(&self) -> crate::tenancy::migrate_v2::FleetOptions {
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            let m = &s.migrate;
            return crate::tenancy::migrate_v2::FleetOptions {
                parallel: m.fleet_parallel.unwrap_or(1),
                canaries: m.fleet_canaries.clone(),
                unknown_canary: crate::tenancy::migrate_v2::UnknownCanary::Skip,
                max_failures: m.fleet_max_failures,
                active_only: m.fleet_active_only,
                migrator: crate::tenancy::migrate_v2::MigratorLogin::from_env(),
                stale_after: Some(self.boot_stale_after()),
                ..Default::default()
            };
        }
        crate::tenancy::migrate_v2::FleetOptions {
            unknown_canary: crate::tenancy::migrate_v2::UnknownCanary::Skip,
            migrator: crate::tenancy::migrate_v2::MigratorLogin::from_env(),
            stale_after: Some(self.boot_stale_after()),
            ..Default::default()
        }
    }

    /// `[migrate] boot` or `[server] migrate_on_boot`, and
    /// `migrate_lock_timeout_secs`, under [`Cli::migrate_on_boot`].
    ///
    /// # Errors
    /// An unknown `[migrate] boot`, or both settings set.
    fn boot_migrate(&self) -> Result<BootMigrate, crate::migrate::MigrateError> {
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            let setting = match (s.migrate.boot.as_deref(), s.server.migrate_on_boot) {
                (Some(_), Some(_)) => {
                    return Err(crate::migrate::MigrateError::Validation(
                        "`[migrate] boot` and `[server] migrate_on_boot` are both set: keep \
                         `[migrate] boot`"
                            .into(),
                    ))
                }
                (Some(mode), None) => Some(mode.parse()?),
                (None, on) => on.map(MigrateOnBoot::from),
            };
            return Ok(BootMigrate::resolve(
                self.migrate_on_boot,
                setting,
                s.server.migrate_lock_timeout_secs,
            ));
        }
        Ok(BootMigrate::resolve(self.migrate_on_boot, None, None))
    }

    /// `[migrate] engine`.
    ///
    /// # Errors
    /// A value other than `"v1"` or `"v2"`.
    #[allow(clippy::unnecessary_wraps)]
    fn declared_engine(
        &self,
    ) -> Result<Option<crate::migrate::DeclaredEngine>, crate::migrate::MigrateError> {
        #[cfg(feature = "config")]
        if let Some(e) = self
            .settings_for_layers
            .as_ref()
            .and_then(|s| s.migrate.engine.as_deref())
        {
            return crate::migrate::DeclaredEngine::parse(e).map(Some);
        }
        Ok(None)
    }

    /// The environment over `[server]`, over the defaults.
    fn serve_options(&self) -> std::io::Result<ServeOptions> {
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            return ServeOptions::from_settings(&s.server);
        }
        ServeOptions::from_env()
    }

    /// `server.shutdown_timeout_secs`, or the default.
    fn drain_timeout(&self) -> std::time::Duration {
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            return s.server.drain_timeout();
        }
        crate::server::shutdown::DEFAULT_DRAIN_TIMEOUT
    }

    /// The CSRF layer every serving path mounts, with the settings' trusted origins.
    #[cfg(feature = "csrf")]
    fn csrf_layer(&self) -> Option<crate::forms::csrf::CsrfLayer> {
        #[cfg(feature = "config")]
        let trusted = self
            .settings_for_layers
            .as_ref()
            .map_or(&[][..], |s| s.security.csrf_trusted_origins.as_slice());
        #[cfg(not(feature = "config"))]
        let trusted: &[String] = &[];
        // MCP clients send no CSRF cookie or header: exempt their endpoints,
        // not the rest of the prefix.
        #[cfg(all(feature = "mcp", feature = "config"))]
        let prefix = self
            .settings_for_layers
            .as_ref()
            .map_or(crate::mcp::DEFAULT_PREFIX, |s| s.mcp.prefix())
            .to_owned();
        #[cfg(all(feature = "mcp", not(feature = "config")))]
        let prefix = crate::mcp::DEFAULT_PREFIX.to_owned();
        // Cli cannot see whether an MCP router is mounted, so the paths are
        // exempt either way: say so, a cookie route there has no CSRF check.
        #[cfg(feature = "mcp")]
        let exempt = crate::mcp::post_endpoints(&prefix).map_or_else(
            || {
                tracing::warn!(
                    target: "rustango::manage", prefix = %prefix,
                    "[mcp] prefix is the site root; MCP endpoints keep the CSRF check"
                );
                Vec::new()
            },
            |paths| {
                tracing::warn!(
                    target: "rustango::manage", paths = ?paths,
                    "CSRF is off for the MCP endpoints; keep cookie-auth routes off these paths"
                );
                Vec::from(paths)
            },
        );
        #[cfg(not(feature = "mcp"))]
        let exempt: Vec<String> = Vec::new();
        // `JwtAuth` clients send no CSRF token either; a call with a cookie
        // or without a Bearer header or JSON body is still checked.
        #[cfg(feature = "tenancy")]
        let token_apis = [crate::tenancy::auth_routes::DEFAULT_PREFIX.to_owned()];
        #[cfg(not(feature = "tenancy"))]
        let token_apis: [String; 0] = [];
        self.csrf
            .clone()
            .map(|mount| mount.layer(trusted, &exempt, &token_apis))
    }

    /// Everything between "the pool is open" and "bind the socket":
    /// welcome page, health endpoints, static dirs, CSRF, the settings
    /// layers, and the pool extension.
    ///
    /// One function, because `runserver` has **three** serving paths —
    /// a non-Postgres build, a Postgres build on a `postgres://` URL,
    /// and a multi-backend build on a non-PG URL — and each used
    /// to assemble its own router from the same list of steps.
    ///
    /// One list means a step such as `health_endpoints` cannot be missed
    /// on one path and `/health` answer 404 there.
    ///
    /// Every path extends the same `crate::sql::Pool`, so handlers extract
    /// one type on every backend.
    fn assemble(
        &mut self,
        pool: crate::sql::Pool,
    ) -> Result<Assembled<impl tower::Layer<BuiltRouter, Service: App>>, Box<dyn std::error::Error>>
    {
        // The app's routes, before every layer and page of ours.
        let mut api = crate::observe::routes(std::mem::take(&mut self.api));
        let admin = self.admin_prefix();
        for (path, build) in std::mem::take(&mut self.nested) {
            let router = build(pool.clone()).map_err(|e| -> Box<dyn std::error::Error> { e })?;
            // The admin is known by its prefix: its routes would name tables.
            let router = if path.trim_end_matches('/') == admin {
                router
            } else {
                crate::observe::routes(router)
            };
            api = api.nest(&path, router);
            api = with_trailing_slash_redirect(api, &path);
        }
        // `_http_layers`, not `admin`: the manage-only `api` template calls
        // `.with_welcome()` / `.with_health()` too.
        #[cfg(feature = "_http_layers")]
        let api = if self.welcome_page {
            try_mount_welcome(api)
        } else {
            api
        };
        #[cfg(feature = "_http_layers")]
        let api = if self.health_endpoints {
            api.merge(crate::http::health::health_router(pool.clone()))
        } else {
            api
        };
        #[cfg(feature = "_http_layers")]
        let api = mount_static_dirs(api, &self.static_dirs);
        // After every route, nested ones included.
        let (api, unmatched) = crate::http::error_format::mark_framework_fallbacks(api);
        #[cfg(feature = "csrf")]
        let csrf = self.csrf_layer();
        #[cfg(not(feature = "csrf"))]
        let csrf = None::<tower::layer::util::Identity>;
        // The panic guard sits inside CORS and the security headers, so a
        // panic's 500 carries them. No layer outside reads the pool.
        let inner = tower::ServiceBuilder::new()
            .layer(axum::Extension(pool))
            .layer(crate::panic_guard::CatchPanicsLayer)
            .option_layer(csrf)
            .option_layer(unmatched)
            .into_inner();
        #[cfg(feature = "config")]
        let settings = self.settings_for_layers.as_ref();
        // This is the single-database app: the tenant-console routes do not exist.
        #[cfg(feature = "config")]
        if let Some(keys) = settings
            .map(|s| crate::config::registry::tenancy_only_routes(&s.routes))
            .filter(|k| !k.is_empty())
        {
            tracing::warn!(
                target: "rustango::manage",
                keys = ?keys,
                "these [routes] keys apply only to a tenancy app (`Cli::tenancy()`); here they change nothing"
            );
        }
        // Health probes skip the Host check and the redirect when mounted.
        #[cfg(feature = "config")]
        let hp = self.health_endpoints;
        // The error format renders outside every layer that answers an
        // error, so a page wins; inside the request id.
        #[cfg(not(feature = "config"))]
        let api = (api.layer(inner), None::<std::convert::Infallible>);
        #[cfg(feature = "config")]
        let api = exempt_probes_if(hp, apply_settings_layers_or_warn(api, settings, inner));
        self.mount_observability(api)
    }

    /// Where an admin given to [`Cli::nest_with`] is, without a trailing slash.
    fn admin_prefix(&self) -> String {
        #[cfg(feature = "config")]
        if let Some(prefix) = self
            .settings_for_layers
            .as_ref()
            .and_then(crate::config::Settings::admin_prefix)
        {
            return prefix.to_owned();
        }
        "/admin".to_owned()
    }

    /// The layered router `runserver` serves, for the request-path
    /// allocation tests. Skips the boot gate and the app services, so it
    /// is not a way to serve; `testkit` only.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn __served_router(
        mut self,
        pool: crate::sql::Pool,
    ) -> Result<Router, Box<dyn std::error::Error>> {
        self.assemble_app(pool)
    }

    /// As [`Self::__served_router`], without the router around it: the very
    /// service each request goes through.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn __served_app(
        mut self,
        pool: crate::sql::Pool,
    ) -> Result<
        impl tower::Service<
                axum::extract::Request,
                Response = axum::response::Response,
                Error = std::convert::Infallible,
            > + Clone,
        Box<dyn std::error::Error>,
    > {
        Ok(self.assemble(pool)?.into_app())
    }

    /// What `runserver` serves, as a router.
    #[cfg(any(test, feature = "testkit"))]
    fn assemble_app(
        &mut self,
        pool: crate::sql::Pool,
    ) -> Result<Router, Box<dyn std::error::Error>> {
        let app = self.assemble(pool)?.into_app();
        Ok(Router::new().fallback_service(app))
    }

    /// The panic guard around CSRF.
    #[cfg(feature = "tenancy")]
    fn guard_layers(
        &self,
    ) -> impl tower::Layer<Route, Service: App> + Clone + Send + Sync + 'static {
        #[cfg(feature = "csrf")]
        let csrf = self.csrf_layer();
        #[cfg(not(feature = "csrf"))]
        let csrf = None::<tower::layer::util::Identity>;
        tower::ServiceBuilder::new()
            .layer(crate::panic_guard::CatchPanicsLayer)
            .option_layer(csrf)
            .into_inner()
    }

    /// CSRF, the panic guard and the `[server]`/`[security]` layers the api
    /// router gets; the outer ones are the builder's.
    #[cfg(feature = "tenancy")]
    fn with_api_layers(&self, router: Router) -> Router {
        #[cfg(feature = "config")]
        if let Some(s) = self.settings_for_layers.as_ref() {
            return apply_settings_layers(router, s, self.guard_layers()).0;
        }
        router.layer(self.guard_layers())
    }

    /// Everything the tenancy builder must put on its outermost router:
    /// observability and the `[security]` outer layers, which layers on
    /// the api router never reach. Both tenancy
    /// serving paths go through here.
    #[cfg(feature = "tenancy")]
    fn tenancy_builder<DB: crate::tenancy::TenantDb>(
        &self,
        builder: crate::server::Builder<DB>,
        outer: Option<OuterLayers>,
    ) -> crate::server::Builder<DB> {
        let mut builder = builder
            .observability(self.access_log_layer())
            .span_redact(self.span_redact_params())
            .span_redact_paths(self.configured_access_log().redact_paths)
            .drain_timeout(self.drain_timeout());
        if let Some(r) = &self.request_id {
            builder = builder.request_id(r.clone());
        }
        if let Some(h) = &self.tenant_header {
            builder = builder.header_resolver(h.clone());
        }
        if let Some(r) = &self.unresolved_tenant {
            builder = builder
                .observed_unresolved(self.with_api_layers(crate::observe::routes(r.clone())));
        }
        if let Some(s) = &self.brand_storage {
            builder = builder.brand_storage(s.clone());
        }
        if let Some(layer) = &self.real_ip {
            builder = builder.real_ip(layer.clone());
        }
        // `[admin]` as `admin::Builder::from_settings` reads it; the prefix
        // reaches the routes in `with_settings`.
        #[cfg(feature = "config")]
        if let Some(s) = &self.settings_for_layers {
            builder = tenant_admin_settings(builder, s);
        }
        // The api router got it in `apply_settings_layers`; the admin and console did not.
        #[cfg(feature = "config")]
        if let Some(layer) = self
            .settings_for_layers
            .as_ref()
            .and_then(|s| crate::middleware::body_limit::BodyLimitLayer::from_settings(&s.server))
        {
            builder = builder.body_limit(layer);
        }
        #[cfg(feature = "config")]
        if let Some(layer) = self.settings_for_layers.as_ref().and_then(|s| {
            crate::middleware::request_timeout::RequestTimeoutLayer::from_settings(&s.server)
        }) {
            builder = builder.request_timeout(layer);
        }
        #[cfg(feature = "template_views")]
        {
            builder = builder.error_pages(self.resolved_error_pages());
        }
        match outer {
            Some(o) => o.apply_to(builder),
            None => builder,
        }
    }

    /// The configured access-log layer, or `None` when
    /// `[logging] access_log = false`.
    ///
    /// Split out of [`Self::mount_observability`] because the
    /// multi-tenant path cannot mount here: it hands its router to
    /// `server::Builder`, which merges the tenant admin in afterwards
    /// and dispatches the operator console on a sibling branch. Layers
    /// applied to the api router never reach either (axum: "routes
    /// added after `layer` is called will not have the middleware
    /// added"). The builder takes this layer and applies it to the
    /// outermost router instead, where every branch inherits it.
    fn access_log_layer(&self) -> Option<crate::middleware::access_log::AccessLogLayer> {
        self.access_log_enabled()
            .then(|| self.configured_access_log())
    }

    /// The access-log layer as configured, built whether or not it
    /// will be mounted.
    ///
    /// Separate from [`Self::access_log_layer`] because the span needs
    /// the same redact list even when the log is off, and building it
    /// a second way is how the two drifted apart.
    fn configured_access_log(&self) -> crate::middleware::access_log::AccessLogLayer {
        // Only a `TrustedRealIp` is logged, never a raw header.
        let log_layer = crate::middleware::access_log::AccessLogLayer::default()
            .use_real_ip(self.real_ip.is_some());
        #[cfg(feature = "config")]
        let log_layer = match self.settings_for_layers.as_ref() {
            Some(s) => log_layer.with_audit_settings(&s.audit),
            None => log_layer,
        };
        log_layer
    }

    /// Query params the request span must redact.
    ///
    /// Taken from the configured access log rather than recomputed, so
    /// `[audit] redact_query_params` reaches the span even with
    /// `[logging] access_log = false`.
    fn span_redact_params(&self) -> Vec<String> {
        self.configured_access_log().redact_query_params
    }

    /// The real-IP gate, the per-request span, the access log, the request
    /// id, the error renderer, the `[security]` outer layers and the error
    /// pages.
    ///
    /// Called from the `assemble_app` serving paths.
    /// `runserver_tenancy` does **not** call this: it hands
    /// its router to `server::Builder`, which merges the tenant admin
    /// in afterwards and dispatches the operator console on a sibling
    /// branch, so a layer applied here would reach neither. Those paths
    /// pass [`Self::access_log_layer`] to `Builder::observability`,
    /// which applies it to the outermost router instead.
    ///
    /// That five-paths-not-one distinction was missed on the first cut,
    /// and it mattered most exactly where it was missed. This replaced
    /// the access log's old home inside `apply_settings_layers`, so a
    /// multi-tenant app that called `.with_settings_from_env()` went
    /// from having a request log to having none — a regression in the
    /// one project shape, the multi-tenant app.
    /// `every_serving_path_is_observable` pins it now.
    ///
    /// Mounting here rather than in the settings layers is still the
    /// point: that path only runs when the app calls
    /// `.with_settings_from_env()`, which the api template does not call,
    /// so the tenant field would be unreachable there.
    ///
    /// `TracingLayer` had a worse version of the same problem: it built
    /// a correct span carrying tenant, method, path and status, and
    /// nothing in the framework ever mounted it. A `tracing::info!` in a
    /// handler therefore had no enclosing span, so no tenant and no
    /// correlation — which is exactly the "logs arrive as loose traces"
    /// symptom.
    ///
    /// All three layers need `_http_layers`, which `manage` implies, so
    /// the `api` template's build gets them too.
    fn mount_observability(
        &self,
        (routes, outer): (Router, Outer),
    ) -> Result<Assembled<impl tower::Layer<BuiltRouter, Service: App>>, Box<dyn std::error::Error>>
    {
        #[cfg(feature = "config")]
        let outer = OuterLayers::stack(outer);
        #[cfg(not(feature = "config"))]
        let outer = outer.map_or(tower::layer::util::Identity::new(), |n| match n {});
        #[cfg(feature = "template_views")]
        let pages = self
            .resolved_error_pages()
            .map(crate::http::error_pages::layer::PagesStep::from);
        #[cfg(not(feature = "template_views"))]
        let pages = None::<tower::layer::util::Identity>;
        // Outermost first. The span stack itself lives in one place, shared
        // with `server::Builder`.
        let outer = tower::ServiceBuilder::new()
            .option_layer(
                self.real_ip
                    .clone()
                    .map(crate::middleware::gate::GateLayer::new),
            )
            .layer(crate::middleware::access_log::observability(
                self.access_log_layer(),
                crate::middleware::access_log::SpanRedact {
                    query: self.span_redact_params(),
                    paths: self.configured_access_log().redact_paths,
                },
                self.request_id.clone(),
            ))
            .layer(crate::http::error_format::RenderErrorsLayer::new(
                self.resolved_error_format()?,
            ))
            .layer(outer)
            // Outside the timeout and the body limit, so their errors are
            // dressed; inside the security headers, for the CSP nonce.
            .option_layer(pages);
        Ok(Assembled { routes, outer })
    }

    /// `[logging] access_log = false` turns the request log off.
    ///
    /// Default on: a server that logs no requests is a server you cannot
    /// debug, and the previous default — off unless you found the right
    /// builder call — was not a decision anyone made on purpose.
    ///
    fn access_log_enabled(&self) -> bool {
        #[cfg(feature = "config")]
        {
            if let Some(s) = self.settings_for_layers.as_ref() {
                return s.logging.access_log.unwrap_or(true);
            }
        }
        true
    }

    /// `runserver`, or `run-workers`: the same boot, but the workers verb
    /// waits for migrations, never migrates, and binds only its probes.
    async fn serve(mut self, role: Role) -> Result<(), Box<dyn std::error::Error>> {
        // Logging install lives in `run()` (the outermost dispatch
        // point) so the WorkerGuard outlives every runserver +
        // management-verb path uniformly.
        if self.tenancy && !self.nested.is_empty() {
            return Err(
                "Cli::nest_with needs a single-database app; with .tenancy() \
                        the serving pool is the registry's"
                    .into(),
            );
        }
        #[cfg(all(feature = "config", not(feature = "compression")))]
        if (self.settings_for_layers.as_ref()).is_some_and(|s| s.server.compression_level.is_some())
        {
            return Err(
                "`[server] compression_level` needs rustango's `compression` feature".into(),
            );
        }
        // A typo must not migrate first. The workers' probes need no choice.
        let options = match role {
            Role::Server => self.serve_options()?,
            Role::Workers => ServeOptions::default(),
        };
        // Else the workers would never start, and dispatches never run.
        #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
        if !self.tenancy && self.tenant_jobs.is_some() {
            return Err("Cli::tenant_jobs runs workers for every tenant and needs \
                        .tenancy(); a single-database app uses Cli::jobs"
                .into());
        }
        #[cfg(feature = "tenancy")]
        if !self.tenancy && self.tenant_tasks.is_some() {
            return Err(
                "Cli::tenant_tasks gets the tenants' pools and needs .tenancy(); \
                        a single-database app spawns its tasks in Cli::before_serve"
                    .into(),
            );
        }
        // axum panics on a root nest; `[admin] url_prefix = "/"` reaches here as "".
        if let Some((path, _)) = self
            .nested
            .iter()
            .find(|(p, _)| p.trim_end_matches('/').is_empty())
        {
            return Err(format!(
                "Cli::nest_with({path:?}) cannot mount at the root; use a prefix \
                 such as \"/admin\" (for the admin, set `[admin] url_prefix`)"
            )
            .into());
        }
        // Likewise the scheduler's `JobsInit` pool.
        #[cfg(all(feature = "tenancy", feature = "jobs", feature = "scheduler"))]
        if self.tenancy && self.scheduler.is_some() {
            return Err(super::workers::SchedulerUnderTenancy.into());
        }
        // A `Cli::jobs` queue would live in the registry, which workers never write.
        #[cfg(all(feature = "tenancy", feature = "jobs"))]
        if self.tenancy && self.jobs.is_some() {
            return Err(super::workers::JobsUnderTenancy.into());
        }
        // Before the first login builds the lockout and throttle on it.
        #[cfg(all(feature = "config", feature = "cache"))]
        if let Some(s) = &self.settings_for_layers {
            crate::cache::install_shared_from_settings(&s.cache).await;
        }
        // Before migrating, so a refused mailer stops the boot early.
        let services = self.app_services(&crate::env::Tier::current())?;
        if role == Role::Workers {
            #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
            let tenant = self.tenant_jobs.is_some();
            #[cfg(not(all(feature = "tenancy", feature = "jobs-postgres")))]
            let tenant = false;
            #[cfg(feature = "tenancy")]
            let tenant = tenant || self.tenant_tasks.is_some();
            if !tenant && !services.as_ref().is_some_and(|s| s.has_workers()) {
                return Err(WorkersError::NothingToRun {
                    register: super::workers::registrable(),
                }
                .into());
            }
        }
        #[cfg(feature = "tenancy")]
        if self.tenancy {
            return self.runserver_tenancy(services, role, options).await;
        }
        #[cfg(not(feature = "tenancy"))]
        if self.tenancy {
            return Err("Cli::tenancy() requires the `tenancy` feature".into());
        }
        // Non-tenancy single-tenant `runserver` on non-PG.
        // Opens a `Pool` enum via Pool::connect (dispatches on URL
        // scheme: sqlite:// → SqlitePool, mysql:// → MySqlPool). Runs
        // migrations through migrate (tri-dialect).
        #[cfg(not(feature = "postgres"))]
        {
            let url = crate::env::database_url_or_advice()?;
            let pool = crate::sql::Pool::connect(&url).await?;
            return self.serve_after_boot(pool, services, role, options).await;
        }
        #[cfg(feature = "postgres")]
        {
            let url = crate::env::database_url_or_advice()?;
            // On a multi-backend build (e.g. `--features
            // postgres,sqlite`) this `cfg(postgres)` arm fires even
            // when `DATABASE_URL` is a `sqlite://` / `mysql://` URL.
            // `PgPool::connect(sqlite://…)` then fails with a cryptic
            // scheme-mismatch error. Detect non-PG URLs and route
            // them through the `Pool::connect` dispatcher (which
            // matches by scheme).
            let pg_scheme = url.starts_with("postgres://") || url.starts_with("postgresql://");
            if !pg_scheme {
                // Multi-backend build with non-PG URL — defer to the
                // shared `Pool::connect` path that dispatches by scheme.
                // Note: the `#[cfg(not(postgres))]` branch above is the
                // single-backend mirror of this; we duplicate the
                // necessary setup here rather than restructure the
                // `#[cfg]` blocks at the top of the fn.
                let pool = crate::sql::Pool::connect(&url).await?;
                return self.serve_after_boot(pool, services, role, options).await;
            }
            let pool = crate::sql::Pool::from(crate::sql::Pool::connect_postgres(&url).await?);
            self.serve_after_boot(pool, services, role, options).await
        } // end of #[cfg(feature = "postgres")] block for non-tenancy runserver
    }

    /// Boot migrate, the hooks, then serve `pool`'s app. An engine v2
    /// project binds first and gates routes until migrated (6.11).
    async fn serve_after_boot(
        mut self,
        pool: crate::sql::Pool,
        services: Option<super::app_services::AppServices>,
        role: Role,
        options: ServeOptions,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if role == Role::Workers {
            return self.workers_after_boot(pool, services).await;
        }
        crate::server::refuse_unsealed_key()?;
        crate::server::pool_fit::warn_small_pool(options, &pool);
        let drain = self.drain_timeout();
        // Before migrating: a login route that counts per process stops the boot early.
        let app = self.assemble(pool.clone())?;
        #[cfg(feature = "admin")]
        crate::auth::account_lockout::require_shared_if_mounted(&crate::env::Tier::current())?;
        let boot = self.boot_migrate()?;
        // Migrations, and wait mode's head check, on `[migrate] database_url`.
        let own = if boot == BootMigrate::Skip {
            None
        } else {
            self.migrator_pool().await?
        };
        let migrator = own.clone().unwrap_or_else(|| pool.clone());
        let v2 = boot != BootMigrate::Skip
            && project_is_v2(&migrator, &self.migrations_dir, self.declared_engine()?).await?;
        if boot == BootMigrate::Wait && !v2 {
            return Err(wait_needs_v2().into());
        }
        if !v2 || boot == BootMigrate::Skip {
            boot.run(auto_migrate(&migrator, &self.migrations_dir))
                .await?;
            if let Some(own) = own {
                own.close().await;
            }
            // The hooks' error is `Send + Sync` (so a hook can hold an error
            // across an `.await` without the future losing `Send`); coerce to
            // this fn's `Box<dyn Error>` at the boundary.
            run_boot_hooks(self.seed.take(), self.before_serve.take(), &pool)
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e })?;
            let (app, running) = start_services(app, pool, services).await?;
            let served: Result<(), Box<dyn std::error::Error>> =
                match crate::server::bind_announced(
                    &self.bind,
                    None,
                    crate::server::shutdown::AddrFrom::RunServer,
                )
                .await
                {
                    Ok(listener) => {
                        crate::server::shutdown::serve_app(options, listener, app.into_app(), drain)
                            .await
                            .map_err(Into::into)
                    }
                    Err(e) => Err(e.into()),
                };
            return finish_serve(served, running, self.on_shutdown.take()).await;
        }
        let gate = boot_gate::BootGate::default();
        let listener = crate::server::bind_announced(
            &self.bind,
            None,
            crate::server::shutdown::AddrFrom::RunServer,
        )
        .await?;
        let serving = tokio::spawn(crate::server::shutdown::serve_app(
            options,
            listener,
            gate.clone(),
            drain,
        ));
        let on_signal = crate::server::shutdown::StopOnSignal::listen();
        let dir = self.migrations_dir.clone();
        let stale_after = self.boot_stale_after();
        let booted = async {
            if boot == BootMigrate::Wait {
                boot_wait_v2(&migrator, &dir, &on_signal.flag()).await?;
            } else {
                boot.run(boot_migrate_v2(
                    &migrator,
                    &dir,
                    on_signal.flag(),
                    stale_after,
                ))
                .await?;
            }
            if let Some(own) = &own {
                own.close().await;
            }
            run_boot_hooks(self.seed.take(), self.before_serve.take(), &pool)
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e })?;
            start_services(app, pool.clone(), services).await
        }
        .await;
        drop(on_signal);
        let running = match booted {
            Ok((app, running)) => {
                gate.open(app.into_app());
                running
            }
            Err(e) => {
                // `/ready` never turns true; the next start resumes.
                serving.abort();
                return Err(e);
            }
        };
        let served = serving
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
            .and_then(|r| r.map_err(Into::into));
        finish_serve(served, running, self.on_shutdown.take()).await
    }

    /// `run-workers` on one database: wait for it to reach this binary's head
    /// (never migrate), start the queue and scheduler, hold until a stop
    /// signal, then stop them. The seed and `before_serve` hooks do not run.
    fn workers_after_boot(
        self,
        pool: crate::sql::Pool,
        services: Option<super::app_services::AppServices>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Box<dyn std::error::Error>>>>> {
        Box::pin(self.workers_after_boot_inner(pool, services))
    }

    async fn workers_after_boot_inner(
        mut self,
        pool: crate::sql::Pool,
        services: Option<super::app_services::AppServices>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        crate::server::refuse_unsealed_key()?;
        let on_signal = crate::server::shutdown::StopOnSignal::listen();
        let probes = super::workers::Probes::bind(self.probe_addr.as_deref()).await?;
        if self.boot_migrate()? != BootMigrate::Skip {
            let own = self.migrator_pool().await?;
            let migrator = own.clone().unwrap_or_else(|| pool.clone());
            if !project_is_v2(&migrator, &self.migrations_dir, self.declared_engine()?).await? {
                return Err(WorkersError::NeedsEngineV2.into());
            }
            boot_wait_v2(&migrator, &self.migrations_dir, &on_signal.flag()).await?;
            if let Some(own) = own {
                own.close().await;
            }
        }
        let running = match services {
            Some(s) => Some(
                s.start(pool.clone())
                    .await
                    .map_err(|e| -> Box<dyn std::error::Error> { e })?,
            ),
            None => None,
        };
        crate::observe::announce();
        let stop = stop_services(running);
        super::workers::run_until_stopped(&on_signal.flag(), probes, pool, Vec::new(), stop).await;
        run_shutdown_hook(self.on_shutdown.take()).await;
        Ok(())
    }

    /// The tenancy server on the registry the database URL names. Its
    /// backend comes from the scheme, as for every tenancy verb, so a
    /// feature another crate turns on cannot change it.
    #[cfg(feature = "tenancy")]
    async fn runserver_tenancy(
        self,
        services: Option<super::app_services::AppServices>,
        role: Role,
        options: ServeOptions,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let url =
            crate::env::database_url_from_env().map_err(|e| -> Box<dyn std::error::Error> {
                format!(
                    "{e} — tenancy needs the registry's URL (e.g. `postgres://…`, \
                 `mysql://…` or `sqlite:./var/registry.db`), or build the server \
                 yourself with `Builder::from_pool`."
                )
                .into()
            })?;
        // Lazy: only the scheme is read here, and a URL for a backend this
        // build lacks names the feature instead of timing out.
        match open_registry(&url, true).await? {
            #[cfg(feature = "postgres")]
            crate::sql::Pool::Postgres(_) => {
                self.runserver_tenancy_on::<sqlx::Postgres>(url, services, role, options)
                    .await
            }
            #[cfg(feature = "mysql")]
            crate::sql::Pool::Mysql(_) => {
                self.runserver_tenancy_on::<sqlx::MySql>(url, services, role, options)
                    .await
            }
            #[cfg(feature = "sqlite")]
            crate::sql::Pool::Sqlite(_) => {
                self.runserver_tenancy_on::<sqlx::Sqlite>(url, services, role, options)
                    .await
            }
        }
    }

    /// [`Self::runserver_tenancy`] on a `DB` registry at `registry_url`.
    /// Schema-mode tenants need Postgres; on the others they are refused
    /// at request time.
    #[cfg(feature = "tenancy")]
    async fn runserver_tenancy_on<DB: crate::tenancy::TenantDb>(
        mut self,
        registry_url: String,
        services: Option<super::app_services::AppServices>,
        role: Role,
        options: ServeOptions,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Tenant logins are always mounted; refuse before the fleet migrates.
        #[cfg(feature = "admin")]
        if role == Role::Server {
            crate::auth::account_lockout::require_shared_on(&crate::env::Tier::current())?;
        }
        // Taken before `self` is picked apart below, so the hook still
        // runs on this path too: the tenancy server drains via
        // its own `shutdown_signal`.
        let on_shutdown = self.on_shutdown.take();
        let boot = self.boot_migrate()?;
        // Workers never migrate: they wait for the fleet, unless boot is off.
        let boot = match (role, boot) {
            (Role::Workers, BootMigrate::Run { .. }) => BootMigrate::Wait,
            _ => boot,
        };
        let declared = self.declared_engine()?;
        let error_format = self.resolved_error_format()?;
        let (migrations_dir, fleet_opts) = (self.migrations_dir.clone(), self.boot_fleet_options());
        // The registry and schema-mode tenants migrate on `[migrate] database_url`.
        let migrator = match self.migrator_url().filter(|_| boot != BootMigrate::Skip) {
            Some(url) => {
                let shown = crate::sql::connect_diagnosis::redact(&url);
                tracing::info!(target: "rustango::migrate", url = %shown, "migrating through [migrate] database_url");
                let pool = DB::connect_registry(&url)
                    .await
                    .map_err(|e| format!("[migrate] database_url ({shown}): {e}"))?;
                Some((pool, url))
            }
            None => None,
        };
        // `take` rather than a move: `mount_observability` below needs
        // `&self`, and moving the field out would partially move `self`.
        let api = crate::observe::routes(std::mem::take(&mut self.api));
        #[cfg(feature = "_http_layers")]
        let api = if self.welcome_page {
            try_mount_welcome(api)
        } else {
            api
        };
        // Inside CORS; the builder catches the admin and console routes.
        let guards = self.guard_layers();
        #[cfg(feature = "config")]
        let settings = self.settings_for_layers.as_ref();
        #[cfg(feature = "config")]
        let (api, outer) = apply_settings_layers_or_warn(api, settings, guards);
        #[cfg(not(feature = "config"))]
        let (api, outer) = (api.layer(guards), None);
        // Not `mount_observability` here: this router is about to be
        // merged with the tenant admin and dispatched beside the
        // operator console, and layers applied now would reach neither.
        // The builder applies them to the outermost router instead.
        let tenant_pools = self.tenant_pools_config();
        let apex_flag = self.apex.take();
        let apex = apex_flag
            .clone()
            .unwrap_or_else(crate::tenancy::server::apex_domain);
        let registry = DB::connect_registry(&registry_url).await?;
        let registry_pool = DB::into_pool(registry.clone());
        let engine_pool = migrator
            .as_ref()
            .map_or_else(|| registry_pool.clone(), |(p, _)| DB::into_pool(p.clone()));
        let mut builder =
            crate::server::Builder::<DB>::from_pool(registry, registry_url, apex).observed_api(api);
        if let Some(apex) = apex_flag {
            builder = builder.with_apex(apex);
        }
        builder = self.tenancy_builder(builder, outer);
        builder = builder.error_format(error_format);
        if self.health_endpoints {
            builder = builder.with_health();
        }
        if let Some(dir) = self.provisioning_dir.clone() {
            builder = builder.with_tenant_provisioning(dir);
        }
        for (prefix, files) in self.static_dirs {
            builder = builder.with_static_files(prefix, files);
        }
        if let Some(routes) = self.routes {
            builder = builder.routes(routes);
        }
        if let Some(r) = self.secrets.clone() {
            builder = builder.secrets(r);
        }
        if self.require_sealed_secrets {
            builder = builder.require_sealed_secrets();
        }
        // Same reason as the dispatch path above.
        if let Some(cfg) = tenant_pools {
            builder = builder.tenant_pools(cfg);
        }
        #[cfg(feature = "jobs-postgres")]
        if let Some(jobs) = self.tenant_jobs.take() {
            builder = builder.tenant_jobs(jobs);
        }
        if !self.migrated_hooks.is_empty() {
            builder = builder.migrated_hooks(&self.migrated_hooks);
        }
        if !self.provision_hooks.is_empty() {
            builder = builder.provision_hooks(&self.provision_hooks);
        }
        if let Some(start) = self.tenant_tasks.take() {
            builder = builder.tenant_tasks(start);
        }
        if let Some((pool, url)) = migrator {
            builder = builder.migrate_through(pool, url);
        }
        // The one mailer also mails a new tenant's first admin: no second SMTP pool.
        #[cfg(all(feature = "email", feature = "config"))]
        if let Some((mailer, from)) = services.as_ref().and_then(|s| s.mailer.clone()).zip(
            self.settings_for_layers
                .as_ref()
                .and_then(|s| s.mail.from_address.clone()),
        ) {
            builder = builder.first_admin_mailer(mailer, from);
        }
        builder = builder.app_services(services);
        // A v2 project migrates its registry and fleet before it serves (8.3),
        // or waits for another process to; a v1 one never migrates on boot.
        // It waits on a live holder's heartbeat, never a flat lock timeout (6.11).
        let fleet_boot = if boot == BootMigrate::Skip {
            None
        } else {
            match (
                boot,
                project_is_v2(&engine_pool, &migrations_dir, declared).await?,
            ) {
                (BootMigrate::Wait, false) if role == Role::Workers => {
                    return Err(WorkersError::NeedsEngineV2.into())
                }
                (BootMigrate::Wait, false) => return Err(wait_needs_v2().into()),
                (_, false) => None,
                (BootMigrate::Wait, true) => {
                    Some((migrations_dir, fleet_opts, crate::server::FleetBoot::Wait))
                }
                (_, true) => Some((
                    migrations_dir,
                    fleet_opts,
                    crate::server::FleetBoot::Migrate,
                )),
            }
        };
        if role == Role::Workers {
            let fleet = fleet_boot.map(|(dir, opts, _)| (dir, opts));
            builder.run_workers(fleet, self.probe_addr.take()).await?;
            run_shutdown_hook(on_shutdown).await;
            return Ok(());
        }
        let hooks = (self.seed.take(), self.before_serve.take());
        serve_tenancy(builder, &self.bind, fleet_boot, options, hooks).await?;
        run_shutdown_hook(on_shutdown).await;
        Ok(())
    }
}

/// Serve the tenancy server. [`Cli::seed`] and [`Cli::before_serve`] run
/// on the registry before it serves; with a boot fleet, after it migrated
/// the registry and tenants (8.3), never on the old schema.
#[cfg(feature = "tenancy")]
async fn serve_tenancy<DB: crate::tenancy::TenantDb>(
    mut builder: crate::server::Builder<DB>,
    bind: &str,
    fleet_boot: Option<(
        std::path::PathBuf,
        crate::tenancy::migrate_v2::FleetOptions,
        crate::server::FleetBoot,
    )>,
    options: ServeOptions,
    (seed, before_serve): (Option<SeedFn>, Option<SeedFn>),
) -> Result<(), Box<dyn std::error::Error>> {
    let any = seed.is_some() || before_serve.is_some();
    // The builder's hook gets the registry pool; ours take it as `Pool`.
    let hooks = move |registry: crate::sql::DbPool<DB>| async move {
        let registry = DB::into_pool(registry);
        // The hooks may read tenants.
        crate::tenancy::upgrade::refuse_old_registry(&registry).await?;
        run_boot_hooks(seed, before_serve, &registry).await
    };
    match fleet_boot {
        Some((dir, fleet, mode)) => {
            builder.fleet = fleet;
            builder
                .serve_after_fleet(bind, dir, mode, options, hooks)
                .await
        }
        None => {
            if any {
                builder = builder
                    .seed_with(move |_pools, registry, _url| hooks(registry))
                    .await?;
            }
            builder
                .serve_from(bind, crate::server::shutdown::AddrFrom::RunServer, options)
                .await
        }
    }
}

impl Default for Cli {
    fn default() -> Self {
        Self::new()
    }
}

/// Nest each (prefix, root_dir) pair from [`Cli::with_static`] into
/// the API router. Pure function so the runserver path stays linear
/// and unit tests can assert on the post-mount Router without
/// spinning up a TCP listener.
/// Try to merge `welcome_router()` into the user's API router.
/// `Router::merge` panics when both sides claim the same route
/// (for example a tenancy project whose `urls::api()` already routes
/// `GET /` for a per-tenant index handler, while welcome's
/// `GET /` triggers axum's "Overlapping method route" panic).
///
/// Wrap the merge in `catch_unwind` so the conflict
/// surfaces as a `tracing::warn!` instead of a process abort.
/// `Router` implements `UnwindSafe` so the catch is sound; the
/// fallback returns the original router unchanged.
#[cfg(feature = "_http_layers")]
fn try_mount_welcome(api: Router) -> Router {
    let api_for_probe = api.clone();
    // axum's `Router::merge` panics with "Overlapping
    // method route" when both sides route `GET /`. We use
    // `catch_unwind` to convert that panic into a friendly tracing
    // warn. The default Rust panic hook still prints the panic line
    // to stderr though, which is confusing for users — looks like a
    // crash. Install a noop hook for the merge probe so the stderr
    // stays clean; restore the previous hook immediately after.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {})); // suppress
    let merged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        api_for_probe.merge(crate::server::welcome::welcome_router())
    }));
    std::panic::set_hook(prev_hook);
    match merged {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!(
                target: "rustango::manage",
                "Cli::with_welcome() skipped: the API router already routes GET / \
                 (axum: \"Overlapping method route\"). Drop the .with_welcome() call \
                 once you wire your own root handler to silence this warning."
            );
            api
        }
    }
}

#[cfg(feature = "_http_layers")]
fn mount_static_dirs(
    api: Router,
    dirs: &[(String, crate::http::static_files::StaticFiles)],
) -> Router {
    let mut r = api;
    for (prefix, files) in dirs {
        r = r.nest(
            prefix,
            crate::http::static_files::static_router(files.clone()),
        );
    }
    r
}

/// Apply security_headers + CORS + access_log + body_limit layers
/// derived from a loaded [`crate::config::Settings`] handle to the
/// user's API router. Called from `runserver` /
/// `runserver_tenancy` when the user threaded settings via
/// [`Cli::with_settings`] / [`Cli::with_settings_from_env`].
///
/// Layer order (innermost → outermost), matching the canonical
/// recommendation in the README's Production checklist:
///
///   request → access_log → body_limit → CORS → security_headers → handler
///
/// `from_settings` constructors decide whether each layer mounts
/// at all — most return `None` (or are no-ops) when the section
/// has nothing configured, so `with_settings` on a near-empty
/// `default.toml` doesn't surprise the user with unexpected
/// middleware.
/// Apply the settings-driven layers, or — when no settings were installed —
/// warn if the environment nonetheless *configures* some of them.
///
/// A setting that is absent is a bug you find; a setting that is present,
/// parsed and ignored is a bug you ship. Without
/// [`Cli::with_settings_from_env`] in the builder chain, CORS, the body
/// limit, the request timeout and the security headers are read from the
/// environment and then silently do nothing — reading the config and
/// concluding the headers are being sent is entirely reasonable, and wrong.
/// Naming the missing builder call turns that into a one-line fix.
#[cfg(feature = "config")]
fn apply_settings_layers_or_warn<L>(
    api: Router,
    settings: Option<&crate::config::Settings>,
    inner: L,
) -> (Router, Option<OuterLayers>)
where
    L: tower::Layer<Route, Service: App> + Clone + Send + Sync + 'static,
{
    match settings {
        Some(s) => {
            let (api, outer) = apply_settings_layers(api, s, inner);
            (api, Some(outer))
        }
        None => {
            warn_if_settings_inert();
            (api.layer(inner), None)
        }
    }
}

/// The layer-driving settings that `s` configures, by dotted name.
///
/// Only settings that would actually install a layer count — a configured
/// `database.url` is not evidence that anyone expected CORS. Pure, so the
/// warning's precision is unit-testable.
#[cfg(feature = "config")]
fn inert_layer_settings(s: &crate::config::Settings) -> Vec<&'static str> {
    let mut inert: Vec<&'static str> = Vec::new();
    if s.server.request_timeout_secs.is_some() {
        inert.push("server.request_timeout_secs");
    }
    if s.server.max_body_bytes.is_some() {
        inert.push("server.max_body_bytes");
    }
    if s.server.compression_level.is_some() {
        inert.push("server.compression_level");
    }
    if !s.server.routes.is_empty() {
        inert.push("server.routes");
    }
    if s.security.headers_preset.is_some() {
        inert.push("security.headers_preset");
    }
    if s.security.csp.is_some() {
        inert.push("security.csp");
    }
    if s.security.hsts_max_age_secs.is_some() {
        inert.push("security.hsts_max_age_secs");
    }
    if !s.security.cors_allowed_origins.is_empty() {
        inert.push("security.cors_allowed_origins");
    }
    if !s.security.allowed_hosts.is_empty() {
        inert.push("security.allowed_hosts");
    }
    if s.security.secure_ssl_redirect == Some(true) {
        inert.push("security.secure_ssl_redirect");
    }
    if !s.security.secure_proxy_ssl_header.is_empty() {
        inert.push("security.secure_proxy_ssl_header");
    }
    if !s.security.secure_redirect_exempt.is_empty() {
        inert.push("security.secure_redirect_exempt");
    }
    if !s.security.csrf_trusted_origins.is_empty() {
        inert.push("security.csrf_trusted_origins");
    }
    // The access log is mounted either way, but reads these only from applied settings.
    if !s.audit.redact_query_params.is_empty() {
        inert.push("audit.redact_query_params");
    }
    if !s.audit.redact_paths.is_empty() {
        inert.push("audit.redact_paths");
    }
    if s.logging.access_log == Some(false) {
        inert.push("logging.access_log");
    }
    inert
}

/// Emit a `WARN` naming every layer-driving setting that is configured in the
/// environment while no settings layer is installed. Silent when nothing is
/// configured (the common case for projects that never used `Settings`).
#[cfg(feature = "config")]
fn warn_if_settings_inert() {
    let s = match crate::config::Settings::load_from_env() {
        Ok(s) => s,
        Err(e) if e.is_missing_config() => return,
        Err(e) => {
            tracing::warn!(target: "rustango::manage", error = %e, "the config does not load; none of it is applied");
            return;
        }
    };
    let inert = inert_layer_settings(&s);
    if inert.is_empty() {
        return;
    }
    tracing::warn!(
        target: "rustango::manage",
        settings = %inert.join(", "),
        "these settings are configured but NOT being applied — no settings layer is \
         installed. Add `.with_settings_from_env()` to the `Cli` builder chain to \
         activate them (CORS, compression, body limit, request timeout, security headers, \
         access-log switch, redacted query params). \
         A `[security] csp` you set also takes effect then, and can break \
         pages that use inline script."
    );
}

/// Put `inner` and, around it, the opt-in `[server]`/`[security]` layers on
/// `api`: one `Router::layer` for all, since axum copies and boxes each one
/// per request. They stay inside the router because a route's own limits need
/// its matched pattern.
#[cfg(feature = "config")]
fn apply_settings_layers<L>(
    api: Router,
    s: &crate::config::Settings,
    inner: L,
) -> (Router, OuterLayers)
where
    L: tower::Layer<Route, Service: App> + Clone + Send + Sync + 'static,
{
    use crate::middleware::body_limit::BodyLimitLayer;
    use crate::middleware::cors::{AnswerCors, CorsLayer};
    use crate::middleware::request_timeout::{BoundLayer, RequestTimeoutLayer};

    #[cfg(feature = "compression")]
    let compress = crate::middleware::compression::CompressionLayer::from_settings(&s.server)
        .map(|l| crate::middleware::compression::Compressor::of(&l));
    #[cfg(not(feature = "compression"))]
    let compress = None::<Identity>;
    // Outermost first. The timeout is next to the handler, so a wedged one
    // holds no other layer's state. The access log is not here:
    // `Cli::mount_observability` mounts it with or without settings.
    let stack = tower::ServiceBuilder::new()
        .option_layer(CorsLayer::from_settings(&s.security).map(AnswerCors::from))
        .option_layer(compress)
        .option_layer(BodyLimitLayer::from_settings(&s.server).map(GateLayer::new))
        .option_layer(RequestTimeoutLayer::from_settings(&s.server).map(BoundLayer::from))
        .layer(inner);
    // The caller owns where the outer ones go: the whole router for one
    // tenant, the builder's outermost router under tenancy.
    (api.layer(stack), outer_layers(&s.security))
}

/// The `[security]` outer layers the settings produced, if any.
#[cfg(feature = "config")]
type Outer = Option<OuterLayers>;
#[cfg(not(feature = "config"))]
type Outer = Option<std::convert::Infallible>;

/// [`OuterLayers::stack`]: each step mounted or not.
#[cfg(feature = "config")]
type OuterStack = Stack<
    Either<crate::middleware::security_headers::OwnHeaders, Identity>,
    Stack<
        Either<NonceStep, Identity>,
        Stack<
            Either<GateLayer<crate::middleware::ssl_redirect::SslRedirectLayer>, Identity>,
            Stack<
                Either<GateLayer<crate::middleware::host_validation::AllowedHostsLayer>, Identity>,
                Identity,
            >,
        >,
    >,
>;

#[cfg(all(feature = "config", feature = "admin"))]
type NonceStep = crate::middleware::csp_nonce::NonceLayer;
#[cfg(all(feature = "config", not(feature = "admin")))]
type NonceStep = Identity;

/// The `[security]` layers that must wrap every route, the tenant login,
/// admin and operator console included.
#[cfg(any(feature = "config", feature = "tenancy"))]
#[must_use = "these must wrap the served router, or the server has none of them"]
pub(crate) struct OuterLayers {
    headers: crate::middleware::security_headers::SecurityHeadersLayer,
    allowed_hosts: Option<crate::middleware::host_validation::AllowedHostsLayer>,
    ssl_redirect: Option<crate::middleware::ssl_redirect::SslRedirectLayer>,
}

#[cfg(any(feature = "config", feature = "tenancy"))]
impl OuterLayers {
    /// Outermost first: the Host allowlist, the HTTPS redirect, then the
    /// headers, so a bad Host is refused before it is redirected to. `None`
    /// (no settings) mounts none of them.
    #[cfg(feature = "config")]
    fn stack(outer: Option<Self>) -> OuterStack {
        let (hosts, ssl, headers) = match outer {
            Some(o) => (o.allowed_hosts, o.ssl_redirect, Some(o.headers)),
            None => (None, None, None),
        };
        // Fills the CSP nonce placeholder; the bundled admin nonces its tags.
        #[cfg(feature = "admin")]
        let nonce = headers.as_ref().map(|_| {
            crate::middleware::csp_nonce::NonceLayer::from(
                crate::middleware::csp_nonce::CspNonceLayer::default(),
            )
        });
        #[cfg(not(feature = "admin"))]
        let nonce = None::<tower::layer::util::Identity>;
        tower::ServiceBuilder::new()
            .option_layer(hosts.map(GateLayer::new))
            .option_layer(ssl.map(GateLayer::new))
            .option_layer(nonce)
            .option_layer(headers.map(crate::middleware::security_headers::OwnHeaders::from))
            .into_inner()
    }

    /// Let `/health` and `/ready` past the Host check and the redirect:
    /// probes send the pod IP over plain HTTP.
    #[cfg(feature = "config")]
    fn exempt_probes(mut self) -> Self {
        use crate::middleware::host_validation::AllowedHostsLayer;
        use crate::middleware::ssl_redirect::SslRedirectLayer;
        self.allowed_hosts = self.allowed_hosts.map(AllowedHostsLayer::exempt_probes);
        self.ssl_redirect = self.ssl_redirect.map(SslRedirectLayer::exempt_probes);
        self
    }

    #[cfg(feature = "tenancy")]
    fn apply_to<DB: crate::tenancy::TenantDb>(
        self,
        mut b: crate::server::Builder<DB>,
    ) -> crate::server::Builder<DB> {
        b = b.security_headers(self.headers);
        if let Some(l) = self.ssl_redirect {
            b = b.ssl_redirect(l);
        }
        if let Some(l) = self.allowed_hosts {
            b = b.allowed_hosts(l);
        }
        b
    }
}

/// The settings layers, with `/health` and `/ready` let past the Host check
/// and the redirect when the server mounts them.
#[cfg(feature = "config")]
fn exempt_probes_if(
    on: bool,
    (app, outer): (Router, Option<OuterLayers>),
) -> (Router, Option<OuterLayers>) {
    (
        app,
        if on {
            outer.map(OuterLayers::exempt_probes)
        } else {
            outer
        },
    )
}

#[cfg(feature = "config")]
fn outer_layers(s: &crate::config::SecuritySettings) -> OuterLayers {
    use crate::middleware::host_validation::AllowedHostsLayer;
    use crate::middleware::ssl_redirect::SslRedirectLayer;
    // An empty list is the opt-out; the layer would enforce nothing.
    let allowed_hosts = (!s.allowed_hosts.is_empty())
        .then(|| AllowedHostsLayer::from_settings_list(s.allowed_hosts.iter().map(String::as_str)));
    // Opt-in: behind a TLS-terminating LB it is usually not wanted.
    let ssl_redirect = matches!(s.secure_ssl_redirect, Some(true)).then(|| {
        let mut layer = SslRedirectLayer::new();
        // Expect `[header, value]`; `check --deploy` flags other shapes.
        if s.secure_proxy_ssl_header.len() == 2 {
            layer = layer
                .proxy_ssl_header(&s.secure_proxy_ssl_header[0], &s.secure_proxy_ssl_header[1]);
        }
        if !s.secure_redirect_exempt.is_empty() {
            layer = layer.exempt(s.secure_redirect_exempt.iter().cloned());
        }
        layer
    });
    OuterLayers {
        // `SecuritySettings::default()` is strict(), so this always mounts.
        headers: crate::middleware::security_headers::SecurityHeadersLayer::from_settings(s),
        allowed_hosts,
        ssl_redirect,
    }
}

/// Install the `[auth]` login limits, lockout policy and hash-slot wait,
/// each only when one of its keys is set. A value the app installed in
/// code wins; the ignored keys are logged.
#[cfg(feature = "config")]
fn apply_login_settings(a: &crate::config::AuthSettings) {
    let ignored = |what: &str| {
        tracing::warn!(
            target: "rustango::manage",
            "[auth] {what} keys are ignored: the app already configured it in code"
        );
    };
    #[cfg(feature = "passwords")]
    if let Some(ms) = a.hash_wait_ms {
        let wait = std::time::Duration::from_millis(ms);
        if !crate::auth::passwords::configure_hash_wait_from_settings(wait) {
            ignored("hash_wait_ms");
        }
    }
    #[cfg(feature = "passwords")]
    if a.argon2_memory_kib.is_some()
        || a.argon2_iterations.is_some()
        || a.argon2_parallelism.is_some()
    {
        use crate::auth::passwords::{configure_argon2_from_settings, Argon2Params};
        let d = Argon2Params::DEFAULT;
        match Argon2Params::new(
            a.argon2_memory_kib.unwrap_or(d.memory_kib()),
            a.argon2_iterations.unwrap_or(d.iterations()),
            a.argon2_parallelism.unwrap_or(d.parallelism()),
        ) {
            Ok(p) if !configure_argon2_from_settings(p) => ignored("argon2_*"),
            Ok(_) => {}
            // An invalid combination keeps the default cost.
            Err(e) => tracing::error!(
                target: "rustango::manage",
                error = %e,
                "[auth] argon2_* keys are invalid; keeping the default cost"
            ),
        }
    }
    #[cfg(feature = "admin")]
    if a.login_ip_limit.is_some()
        || a.login_ip_window_secs.is_some()
        || a.login_global_limit.is_some()
        || a.login_global_window_secs.is_some()
    {
        use crate::auth::login_throttle::{configure_from_settings, LoginLimits, LoginThrottle};
        if !configure_from_settings(LoginThrottle::on_shared_cache(LoginLimits::from_settings(
            a,
        ))) {
            ignored("login_*");
        }
    }
    #[cfg(feature = "cache")]
    if a.lockout_threshold.is_some() || a.lockout_duration_secs.is_some() {
        use crate::auth::account_lockout::{
            configure_from_settings, Lockout, DEFAULT_LOCKOUT_DURATION_SECS, DEFAULT_MAX_ATTEMPTS,
        };
        let lockout = Lockout::on_shared_cache()
            .max_attempts(a.lockout_threshold.unwrap_or(DEFAULT_MAX_ATTEMPTS))
            .lockout_duration(std::time::Duration::from_secs(
                a.lockout_duration_secs
                    .unwrap_or(DEFAULT_LOCKOUT_DURATION_SECS),
            ));
        if !configure_from_settings(lockout) {
            ignored("lockout_*");
        }
    }
    #[cfg(feature = "tenancy")]
    if let Some(field) = a.login_field {
        if !crate::tenancy::login::configure_login_field_from_settings(field) {
            ignored("login_field");
        }
    }
    #[cfg(not(any(feature = "passwords", feature = "admin", feature = "cache")))]
    let _ = (a, ignored);
}

/// Build a [`crate::tenancy::RouteConfig`] from a
/// [`crate::config::RoutesSettings`] section. Used by
/// [`Cli::with_settings`] to translate the declarative TOML
/// (`legacy_preset = true` + per-field overrides) into the
/// runtime config.
///
/// Resolution order:
/// 1. Pick the base preset — `legacy()` if `legacy_preset = true`,
///    `default()` (friendly) otherwise.
/// 2. If `existing` is supplied (the user already called
///    [`Cli::routes`]), use it as the base instead — explicit
///    code-side calls win over `with_settings`.
/// 3. Apply each per-field override that's `Some(...)`.
///
/// This way TOML-only projects don't need any code wiring;
/// projects that want code-side construction can keep doing it; and
/// hybrid projects can mix (e.g. set the apex via env, override
/// just `admin_url` in TOML).
#[cfg(all(feature = "config", feature = "tenancy"))]
pub(crate) fn routes_from_settings(
    s: &crate::config::RoutesSettings,
    existing: Option<crate::tenancy::RouteConfig>,
) -> crate::tenancy::RouteConfig {
    use crate::tenancy::RouteConfig;
    let mut rc = if let Some(rc) = existing {
        // Explicit `.routes(...)` call already happened; honor it
        // as the base + just layer per-field TOML overrides.
        rc
    } else if matches!(s.legacy_preset, Some(true)) {
        RouteConfig::legacy()
    } else {
        RouteConfig::default()
    };
    if let Some(v) = s.login_url.as_deref() {
        rc.login_url = v.to_owned();
    }
    if let Some(v) = s.logout_url.as_deref() {
        rc.logout_url = v.to_owned();
    }
    if let Some(v) = s.admin_url.as_deref() {
        rc.admin_url = v.to_owned();
    }
    if let Some(v) = s.audit_url.as_deref() {
        rc.audit_url = v.to_owned();
    }
    if let Some(v) = s.static_url.as_deref() {
        rc.static_url = v.to_owned();
    }
    if let Some(v) = s.brand_url.as_deref() {
        rc.brand_url = v.to_owned();
    }
    if let Some(v) = s.change_password_url.as_deref() {
        rc.change_password_url = v.to_owned();
    }
    if let Some(v) = s.account_totp_url.as_deref() {
        rc.account_totp_url = v.to_owned();
    }
    if let Some(v) = s.impersonation_handoff_url.as_deref() {
        rc.impersonation_handoff_url = v.to_owned();
    }
    rc
}

/// The tenancy registry at `url`, its backend picked from the scheme alone,
/// whatever other backends the build has; `lazy` opens it without dialling.
#[cfg(feature = "tenancy")]
async fn open_registry(
    url: &str,
    lazy: bool,
) -> Result<crate::sql::Pool, Box<dyn std::error::Error>> {
    use crate::sql::{Pool, PoolError};
    let opened = if lazy {
        Pool::connect_lazy(url)
    } else {
        Pool::connect(url).await
    };
    opened.map_err(|e| match e {
        PoolError::UnsupportedScheme(_) | PoolError::FeatureNotEnabled { .. } => format!(
            "`Cli::tenancy()` registry: {e}. Database-mode tenancy works on every compiled-in \
             backend (`postgres`, `mysql`, `sqlite`); schema-mode tenancy, many tenants in one \
             database through `SET search_path`, is Postgres-only"
        )
        .into(),
        other => other.into(),
    })
}

/// The `[admin]` keys the tenant admin honours: title, subtitle, the
/// visible tables, the read-only ones and `require_access_admin`.
#[cfg(all(feature = "config", feature = "tenancy"))]
fn tenant_admin_settings<DB: crate::tenancy::TenantDb>(
    mut builder: crate::server::Builder<DB>,
    s: &crate::config::Settings,
) -> crate::server::Builder<DB> {
    let set = |t: &&String| !t.is_empty();
    if let Some(title) = admin_title_setting(s) {
        builder = builder.admin_title(title);
    }
    if let Some(sub) = s.admin.subtitle.as_ref().filter(set).or(s
        .brand
        .tagline
        .as_ref()
        .filter(set))
    {
        builder = builder.admin_subtitle(sub.clone());
    }
    if !s.admin.allowed_tables.is_empty() {
        builder = builder.admin_show_only(s.admin.allowed_tables.iter().cloned());
    }
    if !s.admin.read_only_tables.is_empty() {
        builder = builder.admin_read_only(s.admin.read_only_tables.iter().cloned());
    }
    if let Some(required) = s.admin.require_access_admin {
        builder = builder.admin_console_access(
            crate::tenancy::admin::ConsoleAccess::from_required(required),
        );
    }
    builder
}

/// `[admin] title`, else `[brand] name`: the admin title the settings name.
#[cfg(all(feature = "config", feature = "tenancy"))]
fn admin_title_setting(s: &crate::config::Settings) -> Option<String> {
    let set = |t: &&String| !t.is_empty();
    s.admin
        .title
        .as_ref()
        .filter(set)
        .or(s.brand.name.as_ref().filter(set))
        .cloned()
}

/// `{path}/` answers 308 to `{path}`, query kept: a nested router does not
/// match its own prefix with a trailing slash.
fn with_trailing_slash_redirect(api: Router, path: &str) -> Router {
    let target = path.trim_end_matches('/').to_owned();
    if target.is_empty() {
        return api;
    }
    let slash = format!("{target}/");
    api.route(
        &slash,
        axum::routing::get(move |uri: axum::http::Uri| async move {
            let to = match uri.query() {
                Some(q) => format!("{target}?{q}"),
                None => target.clone(),
            };
            axum::response::Redirect::permanent(&to)
        }),
    )
}

/// What to say when settings turn `Secure` off and nobody named the tier: an
/// unset `RUSTANGO_ENV` loads `dev_settings.toml`, on a server too.
#[cfg(all(
    feature = "config",
    any(feature = "admin", feature = "tenancy", feature = "csrf")
))]
fn plain_cookies_warning(turned_off: bool, env: Option<&str>) -> Option<&'static str> {
    let unset = env.is_none_or(|raw| raw.trim().is_empty());
    (turned_off && unset).then_some(
        "RUSTANGO_ENV is unset, so the dev settings are loaded, and [security] secure_cookies = \
         false sends login cookies over plain HTTP. On a server set RUSTANGO_ENV=prod; for \
         local work set RUSTANGO_ENV=dev",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tenancy runserver opens the registry by its URL scheme, so a
    /// SQLite registry serves on a build with `postgres` on too.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn tenancy_runserver_opens_the_registry_by_its_scheme() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = tmp.path().join("registry.db");
        let mut env = crate::error::test_env::lock();
        env.set("DATABASE_URL", format!("sqlite:{}?mode=rwc", db.display()));
        let err = Cli::new()
            .tenancy()
            .migrations_dir(tmp.path().join("migrations"))
            .migrate_on_boot(false)
            .bind("not-an-address")
            .run_with_args(vec!["runserver".into()])
            .await
            .expect_err("the bind address is invalid");
        assert!(db.exists(), "the registry was not opened as SQLite: {err}");
    }

    /// A registry URL for a backend this build lacks names the feature
    /// instead of timing out.
    #[cfg(all(feature = "tenancy", not(feature = "postgres")))]
    #[tokio::test]
    async fn tenancy_runserver_names_a_missing_backend_feature() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = crate::error::test_env::lock();
        env.set("DATABASE_URL", "postgres://u:p@127.0.0.1:1/db");
        let err = Cli::new()
            .tenancy()
            .migrations_dir(tmp.path().join("migrations"))
            .migrate_on_boot(false)
            .run_with_args(vec!["runserver".into()])
            .await
            .expect_err("no postgres feature");
        assert!(
            err.to_string().contains("`postgres` Cargo feature"),
            "{err}"
        );
    }

    /// Code beats the setting; on by default, with a bounded lock wait.
    #[test]
    fn boot_migrate_can_be_turned_off_and_waits_bounded() {
        use std::time::Duration;
        let run = |secs| BootMigrate::Run {
            lock_timeout: Duration::from_secs(secs),
        };
        let on = |b: bool| Some(MigrateOnBoot::from(b));
        assert_eq!(BootMigrate::resolve(None, None, None), run(300));
        assert_eq!(
            BootMigrate::resolve(None, on(false), None),
            BootMigrate::Skip
        );
        assert_eq!(BootMigrate::resolve(on(true), on(false), Some(5)), run(5));
        assert_eq!(
            BootMigrate::resolve(on(false), on(true), None),
            BootMigrate::Skip
        );
        assert_eq!(
            BootMigrate::resolve(Some(MigrateOnBoot::Wait), on(true), None),
            BootMigrate::Wait
        );
    }

    /// `[migrate] boot` names the mode; with `[server] migrate_on_boot` too,
    /// or an unknown value, boot refuses.
    #[cfg(feature = "config")]
    #[test]
    fn migrate_boot_is_one_setting() {
        let mut s = crate::config::Settings::default();
        s.migrate.boot = Some("wait".into());
        assert_eq!(
            Cli::new().with_settings(&s).boot_migrate().unwrap(),
            BootMigrate::Wait
        );
        s.server.migrate_on_boot = Some(true);
        assert!(Cli::new().with_settings(&s).boot_migrate().is_err());
        s.server.migrate_on_boot = None;
        s.migrate.boot = Some("later".into());
        assert!(Cli::new().with_settings(&s).boot_migrate().is_err());
        s.migrate.boot = None;
        s.server.migrate_on_boot = Some(false);
        assert_eq!(
            Cli::new().with_settings(&s).boot_migrate().unwrap(),
            BootMigrate::Skip
        );
        s.migrate.engine = Some("v3".into());
        assert!(Cli::new().with_settings(&s).declared_engine().is_err());
    }

    /// Boot wait mode: `/ready` stays 503 and the replica migrates nothing
    /// while the database is behind; another process applies, it opens.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_wait_opens_after_another_process_applies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let file = serde_json::json!({"engine": 2, "format": 1, "id": "0001_t", "app": "project",
            "parents": [], "target": "tenant", "operations": [{"op": "create_table", "v": 1,
            "table": {"name": "bw_t", "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
        std::fs::write(dir.join("0001_t.json"), file.to_string()).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        let port = free_port();
        let _w = Replica::start_with(&dir, &url, port, &[(BOOT_WAIT, "1")]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while http_status(port, "/health").await != Some(200) {
            assert!(std::time::Instant::now() < deadline, "never bound");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        for _ in 0..10 {
            assert_eq!(http_status(port, "/ready").await, Some(503));
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            !crate::migrate::try_table_exists_here(&pool, "bw_t")
                .await
                .unwrap(),
            "the waiting replica migrated"
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        boot_migrate_v2(&pool, &dir, stop, BOOT_STALE_AFTER)
            .await
            .expect("another process applies");
        while http_status(port, "/ready").await != Some(200) {
            assert!(std::time::Instant::now() < deadline, "never opened");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// `[migrate] boot_stale_after_secs` sets the boot waiter's staleness; 120 s by default.
    #[cfg(feature = "config")]
    #[test]
    fn boot_stale_after_comes_from_the_migrate_section() {
        assert_eq!(Cli::new().boot_stale_after(), BOOT_STALE_AFTER);
        let mut s = crate::config::Settings::default();
        s.migrate.boot_stale_after_secs = Some(7);
        assert_eq!(
            Cli::new().with_settings(&s).boot_stale_after(),
            std::time::Duration::from_secs(7)
        );
    }

    /// `[migrate] table_lock_timeout_secs` is read and checked; 0 is refused.
    #[cfg(feature = "config")]
    #[test]
    fn table_lock_setting_comes_from_the_migrate_section() {
        use crate::migrate::TableLockTimeout;
        assert_eq!(Cli::new().table_lock_setting().unwrap(), None);
        let mut s = crate::config::Settings::default();
        s.migrate.table_lock_timeout_secs = Some(9);
        assert_eq!(
            Cli::new().with_settings(&s).table_lock_setting().unwrap(),
            Some(TableLockTimeout::from_secs(9).unwrap())
        );
        s.migrate.table_lock_timeout_secs = Some(0);
        assert!(Cli::new().with_settings(&s).table_lock_setting().is_err());
    }

    /// `--table-lock-timeout` is taken out of the arguments; 0 is refused.
    #[test]
    fn table_lock_flag_is_taken_out_of_the_args() {
        use crate::migrate::{take_table_lock_flag, TableLockTimeout};
        let args = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut flagged = args(&["dbmigrate", "apply", "--table-lock-timeout", "2"]);
        assert_eq!(
            take_table_lock_flag(&mut flagged).unwrap(),
            Some(TableLockTimeout::from_secs(2).unwrap())
        );
        assert_eq!(flagged, args(&["dbmigrate", "apply"]));
        let mut plain = args(&["migrate"]);
        assert_eq!(take_table_lock_flag(&mut plain).unwrap(), None);
        assert!(
            take_table_lock_flag(&mut args(&["migrate", "--table-lock-timeout", "0"])).is_err()
        );
    }

    /// Skip never runs the migrate.
    #[tokio::test]
    async fn boot_migrate_skip_does_not_migrate() {
        let ran = std::sync::atomic::AtomicBool::new(false);
        let migrate = async {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };
        BootMigrate::Skip.run(migrate).await.expect("skip");
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// `runserver`'s auto-migrate sends `pre_migrate` and `post_migrate`.
    #[cfg(all(feature = "sqlite", feature = "signals"))]
    #[tokio::test]
    async fn auto_migrate_fires_pre_and_post_migrate() {
        use crate::orm::signals::migrate as sig;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let db = tmp.path().join("app.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        // Receivers are global: record only runs on this test's database.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ours = move |pool: &crate::sql::Pool| {
            pool.as_sqlite()
                .is_some_and(|p| p.connect_options().get_filename() == db.as_path())
        };
        let (pre_seen, pre_ours) = (seen.clone(), ours.clone());
        let pre = sig::connect_pre_migrate(move |ctx| {
            if pre_ours(&ctx.pool) {
                pre_seen.lock().unwrap().push("pre");
            }
            async {}
        });
        let post_seen = seen.clone();
        let post = sig::connect_post_migrate(move |ctx| {
            if ours(&ctx.pool) {
                post_seen.lock().unwrap().push("post");
            }
            async {}
        });
        let res = auto_migrate(&pool, &dir).await;
        sig::disconnect_pre_migrate(pre);
        sig::disconnect_post_migrate(post);
        res.expect("auto-migrate");
        assert_eq!(*seen.lock().unwrap(), ["pre", "post"]);
    }

    /// `runserver`'s auto-migrate applies the system chain, like `manage migrate`.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn auto_migrate_applies_the_system_chain() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        auto_migrate(&pool, &dir).await.expect("auto-migrate");
        let applied: i64 =
            crate::sql::sqlx::query_scalar("SELECT COUNT(*) FROM __rustango_system_migrations__")
                .fetch_one(pool.as_sqlite().unwrap())
                .await
                .expect("system ledger");
        assert!(applied > 0, "no system migration applied");
    }

    /// Every `runserver` arm migrates through `auto_migrate`, so the engine
    /// checks there cover boot on every backend.
    #[test]
    fn one_cli_boot_route() {
        let src = include_str!("cli.rs");
        let body = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        assert_eq!(body.matches("migrate_with_framework(").count(), 1);
        assert_eq!(body.matches("migrate_pool_locked(").count(), 1);
    }

    /// Boot on a project holding engine v2 files refuses before it writes.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v1_refuses_v2_boot_auto_migrate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0001_a.json"), r#"{"engine": 2, "format": 1}"#).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        let err = auto_migrate(&pool, &dir).await.expect_err("v2 project");
        assert!(
            matches!(err, crate::migrate::MigrateError::EngineV2 { .. }),
            "{err}"
        );
        assert!(!tmp.path().join("system").exists(), "system chain written");
        assert!(
            !crate::migrate::try_table_exists_here(&pool, "__rustango_system_migrations__")
                .await
                .unwrap()
        );
    }

    /// A failing engine v2 boot migrate is an error: the process exits
    /// non-zero and the gate never opens (6.11).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_migrate_failure_is_an_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let file = serde_json::json!({"engine": 2, "format": 1, "id": "0001_t", "app": "project",
            "parents": [], "target": "tenant", "operations": [{"op": "create_table", "v": 1,
            "table": {"name": "bt_t", "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
        std::fs::write(dir.join("0001_t.json"), file.to_string()).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        crate::sql::raw_execute_pool("CREATE TABLE bt_t (id INTEGER)", Vec::new(), &pool)
            .await
            .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        boot_migrate_v2(&pool, &dir, stop.clone(), BOOT_STALE_AFTER)
            .await
            .expect_err("the unit fails");
        crate::sql::raw_execute_pool("DROP TABLE bt_t", Vec::new(), &pool)
            .await
            .unwrap();
        boot_migrate_v2(&pool, &dir, stop, BOOT_STALE_AFTER)
            .await
            .expect("the next start runs it");
    }

    #[cfg(feature = "sqlite")]
    const BOOT_CHILD: &str = "RUSTANGO_TEST_V2_BOOT_CHILD";

    /// Set: the boot child runs in wait mode.
    #[cfg(feature = "sqlite")]
    const BOOT_WAIT: &str = "RUSTANGO_TEST_V2_BOOT_WAIT";

    /// A missing data step makes `runserver` exit non-zero before any
    /// statement: a real process, run as this test binary's child.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_with_a_missing_step_exits_non_zero() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let file = serde_json::json!({"engine": 2, "format": 1, "id": "0001_t", "app": "project",
            "parents": [], "target": "tenant", "operations": [
            {"op": "create_table", "v": 1, "table": {"name": "bx_t", "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}},
            {"op": "data_rust", "v": 1, "id": "no_such_step_v1", "tables": {"write": ["bx_t"]},
             "down": {"noop": "dropped"}}]});
        std::fs::write(dir.join("0001_t.json"), file.to_string()).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--ignored",
                "--exact",
                "manage::cli::tests::v2_boot_child",
                "--nocapture",
            ])
            .env(BOOT_CHILD, &dir)
            .env("DATABASE_URL", &url)
            .env("RUSTANGO_BIND", "127.0.0.1:0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut proc = child.spawn().unwrap();
        // A server that started would never exit: give up after 60 s.
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(s) = proc.try_wait().unwrap() {
                break s;
            }
            if started.elapsed() > std::time::Duration::from_secs(60) {
                let _ = proc.kill();
                panic!("the booting process did not exit");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        let mut err = String::new();
        std::io::Read::read_to_string(proc.stderr.as_mut().unwrap(), &mut err).unwrap();
        assert_eq!(status.code(), Some(3), "{err}");
        assert!(err.contains("MV2-E029"), "{err}");
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        for t in [
            "bx_t",
            "__rustango_migrations_v2",
            crate::migrate::SYSTEM_LEDGER_TABLE,
        ] {
            assert!(
                !crate::migrate::try_table_exists_here(&pool, t)
                    .await
                    .unwrap(),
                "{t}"
            );
        }
    }

    /// The child of [`v2_boot_with_a_missing_step_exits_non_zero`]: an app's
    /// `main`, running `runserver`; exit 3 when it returns an error.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    #[ignore = "run by v2_boot_with_a_missing_step_exits_non_zero"]
    async fn v2_boot_child() {
        let Some(dir) = std::env::var_os(BOOT_CHILD) else {
            return;
        };
        let mut cli = Cli::new()
            .migrations_dir(std::path::PathBuf::from(dir))
            .with_health();
        if std::env::var_os(BOOT_WAIT).is_some() {
            cli = cli.migrate_on_boot(MigrateOnBoot::Wait);
        }
        let res = cli.run_with_args(vec!["runserver".into()]).await;
        if let Err(e) = res {
            eprintln!("{e}");
            std::process::exit(3);
        }
    }

    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    const MIGRATOR_CHILD: &str = "RUSTANGO_TEST_MIGRATOR_CHILD";
    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    const MIGRATOR_URL: &str = "RUSTANGO_TEST_MIGRATOR_URL";
    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    const MIGRATOR_VERB: &str = "RUSTANGO_TEST_MIGRATOR_VERB";

    /// `MIGRATOR_VERB` run by [`migrator_url_child`] on `app`, with
    /// `[migrate] database_url` set to `migrator`, if given; its stderr
    /// goes to `err` (a pipe could fill and stall it).
    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    fn migrator_child(
        dir: &std::path::Path,
        app: &str,
        migrator: Option<&str>,
        verb: &str,
        port: u16,
        err: &std::path::Path,
    ) -> std::process::Child {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--ignored",
                "--exact",
                "manage::cli::tests::migrator_url_child",
                "--nocapture",
            ])
            .env(MIGRATOR_CHILD, dir)
            .env(MIGRATOR_VERB, verb)
            .env("DATABASE_URL", app)
            .env("RUSTANGO_BIND", format!("127.0.0.1:{port}"))
            .env_remove(MIGRATOR_URL)
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(err).unwrap());
        if let Some(m) = migrator {
            child.env(MIGRATOR_URL, m);
        }
        child.spawn().unwrap()
    }

    /// The child's exit code and stderr; `None` once it ran 60 s.
    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    async fn exited(
        child: &mut std::process::Child,
        err: &std::path::Path,
    ) -> Option<(Option<i32>, String)> {
        let started = std::time::Instant::now();
        loop {
            if let Some(s) = child.try_wait().unwrap() {
                return Some((s.code(), std::fs::read_to_string(err).unwrap()));
            }
            if started.elapsed() > std::time::Duration::from_secs(60) {
                let _ = child.kill();
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// The app's URL goes through PgBouncer in transaction mode and
    /// `[migrate] database_url` straight to the server: boot migrate and
    /// `dbmigrate` succeed; without the setting the boot is refused.
    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    #[tokio::test]
    async fn a_migrator_url_migrates_past_a_transaction_pooler() {
        let live = crate::testkit::matrix::live_url;
        let (Some(direct), Some(pooled)) = (
            live("DATABASE_URL", "postgres"),
            live("PGBOUNCER_TEST_URL", "pgbouncer"),
        ) else {
            return;
        };
        let name = format!("rgo_migrator_{}", std::process::id());
        let admin = crate::sql::Pool::connect(&direct).await.unwrap();
        let drop_db = format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)");
        crate::sql::raw_execute_pool(&drop_db, Vec::new(), &admin)
            .await
            .unwrap();
        crate::sql::raw_execute_pool(&format!("CREATE DATABASE \"{name}\""), Vec::new(), &admin)
            .await
            .unwrap();
        let on = |url: &str| format!("{}/{name}", url.rsplit_once('/').unwrap().0);
        let (direct_db, pooled_db) = (on(&direct), on(&pooled));
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let file = |id: &str, parents: Vec<&str>, table: &str| {
            serde_json::json!({"engine": 2, "format": 1, "id": id, "app": "project",
                "parents": parents, "target": "tenant", "operations": [{"op": "create_table",
                "v": 1, "table": {"name": table, "scope": "tenant", "fields": [
                    {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]})
        };
        std::fs::write(
            dir.join("0001_a.json"),
            file("0001_a", vec![], "mu_a").to_string(),
        )
        .unwrap();
        let db = crate::sql::Pool::connect(&direct_db).await.unwrap();
        let exists = |t: &'static str| {
            let db = db.clone();
            async move { crate::migrate::try_table_exists_here(&db, t).await.unwrap() }
        };
        // No migrator URL: the boot is refused, nothing applied.
        let log = |n: &str| tmp.path().join(format!("{n}.err"));
        let mut refused = migrator_child(
            &dir,
            &pooled_db,
            None,
            "runserver",
            free_port(),
            &log("refused"),
        );
        let (code, err) = exited(&mut refused, &log("refused"))
            .await
            .expect("a refused boot exits");
        assert_eq!(code, Some(3), "{err}");
        assert!(err.contains("transaction-mode pooler"), "{err}");
        assert!(!exists("mu_a").await);
        // The migrator URL: boot migrates directly and serves through the pooler.
        let port = free_port();
        let mut boot = migrator_child(
            &dir,
            &pooled_db,
            Some(&direct_db),
            "runserver",
            port,
            &log("boot"),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while http_status(port, "/ready").await != Some(200) {
            if let Some(s) = boot.try_wait().unwrap() {
                let err = std::fs::read_to_string(log("boot")).unwrap();
                panic!("the boot exited ({s}): {err}");
            }
            assert!(std::time::Instant::now() < deadline, "never ready");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let _ = boot.kill();
        let _ = boot.wait();
        assert!(exists("mu_a").await);
        // `dbmigrate apply` connects through it too.
        std::fs::write(
            dir.join("0002_b.json"),
            file("0002_b", vec!["0001_a"], "mu_b").to_string(),
        )
        .unwrap();
        let mut cli = migrator_child(
            &dir,
            &pooled_db,
            Some(&direct_db),
            "dbmigrate apply",
            0,
            &log("cli"),
        );
        let (code, err) = exited(&mut cli, &log("cli"))
            .await
            .expect("dbmigrate exits");
        assert_eq!(code, Some(0), "{err}");
        assert!(exists("mu_b").await);
        db.close().await;
        crate::sql::raw_execute_pool(&drop_db, Vec::new(), &admin)
            .await
            .unwrap();
    }

    /// The child of [`a_migrator_url_migrates_past_a_transaction_pooler`].
    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "config"))]
    #[tokio::test]
    #[ignore = "run by a_migrator_url_migrates_past_a_transaction_pooler"]
    async fn migrator_url_child() {
        let Some(dir) = std::env::var_os(MIGRATOR_CHILD) else {
            return;
        };
        let mut s = crate::config::Settings::default();
        s.migrate.database_url = std::env::var(MIGRATOR_URL).ok();
        let verb = std::env::var(MIGRATOR_VERB).unwrap_or_default();
        let res = Cli::new()
            .with_settings(&s)
            .migrations_dir(std::path::PathBuf::from(dir))
            .with_health()
            .run_with_args(verb.split(' ').map(str::to_owned).collect())
            .await;
        if let Err(e) = res {
            eprintln!("{e}");
            std::process::exit(3);
        }
    }

    /// A boot stopped by a shutdown signal is an error that says it resumes.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_stop_says_it_resumes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        for (id, parents, name) in [
            ("0001_a", vec![], "bs_a"),
            ("0002_b", vec!["0001_a"], "bs_b"),
        ] {
            let file = serde_json::json!({"engine": 2, "format": 1, "id": id, "app": "project",
                "parents": parents, "target": "tenant", "operations": [{"op": "create_table",
                "v": 1, "table": {"name": name, "scope": "tenant", "fields": [
                    {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
            std::fs::write(dir.join(format!("{id}.json")), file.to_string()).unwrap();
        }
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let e = boot_migrate_v2(&pool, &dir, stop, BOOT_STALE_AFTER)
            .await
            .expect_err("a stopped boot never serves");
        assert!(
            e.to_string().starts_with(crate::migrate::v2::run::STOPPED),
            "{e}"
        );
        assert!(
            matches!(e, crate::migrate::MigrateError::Stopped(_)),
            "{e:?}"
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        boot_migrate_v2(&pool, &dir, stop, BOOT_STALE_AFTER)
            .await
            .expect("the next start resumes");
    }

    /// Boot never resumes a half rolled back migration: it stops with
    /// "finish `manage dbmigrate down` first" (7.6).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_refuses_a_rolling_back_row() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        for (id, parents, name) in [
            ("0001_a", vec![], "br_a"),
            ("0002_b", vec!["0001_a"], "br_b"),
        ] {
            let file = serde_json::json!({"engine": 2, "format": 1, "id": id, "app": "project",
                "parents": parents, "target": "tenant", "operations": [{"op": "create_table",
                "v": 1, "table": {"name": name, "scope": "tenant", "fields": [
                    {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
            std::fs::write(dir.join(format!("{id}.json")), file.to_string()).unwrap();
        }
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        let stop = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        boot_migrate_v2(&pool, &dir, stop(), BOOT_STALE_AFTER)
            .await
            .unwrap();
        let killed = crate::migrate::v2::run::Options {
            crash: Some(crate::migrate::v2::run::Crash::BeforeUnit(0)),
            ..crate::migrate::v2::run::Options::default()
        };
        crate::migrate::v2::run::downgrade(&pool, &dir, 1, &killed)
            .await
            .expect_err("killed mid rollback");
        let e = boot_migrate_v2(&pool, &dir, stop(), BOOT_STALE_AFTER)
            .await
            .expect_err("refused");
        assert!(
            e.to_string()
                .contains("finish `manage dbmigrate down` first"),
            "{e}"
        );
    }

    /// One plain HTTP/1.0 GET: the status code, or `None` when nothing listens.
    #[cfg(feature = "sqlite")]
    async fn http_status(port: u16, path: &str) -> Option<u16> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        s.write_all(format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .ok()?;
        let mut buf = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut buf))
            .await
            .ok()?
            .ok()?;
        String::from_utf8_lossy(&buf)
            .split(' ')
            .nth(1)?
            .parse()
            .ok()
    }

    /// A booting `runserver` child on `port`, killed when dropped.
    #[cfg(feature = "sqlite")]
    struct Replica(std::process::Child);

    #[cfg(feature = "sqlite")]
    impl Replica {
        fn start(dir: &std::path::Path, url: &str, port: u16) -> Self {
            Self::start_with(dir, url, port, &[])
        }

        fn start_with(dir: &std::path::Path, url: &str, port: u16, env: &[(&str, &str)]) -> Self {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "manage::cli::tests::v2_boot_child"])
                .env(BOOT_CHILD, dir)
                .env("DATABASE_URL", url)
                .env("RUSTANGO_BIND", format!("127.0.0.1:{port}"))
                .envs(env.iter().copied())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }
    }

    #[cfg(feature = "sqlite")]
    impl Drop for Replica {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(feature = "sqlite")]
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A batched move at boot keeps `/ready` and every route at 503; the
    /// migrating replica is killed mid-batch and a waiting one finishes the
    /// move, every row once, then opens its gate (6.11).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_gate_holds_a_batched_move_and_a_waiter_finishes_it() {
        const ROWS: i64 = 30;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let create = serde_json::json!({"engine": 2, "format": 1, "id": "0001_t",
            "app": "project", "parents": [], "target": "tenant", "operations": [
            {"op": "create_table", "v": 1, "table": {"name": "bg_t", "scope": "tenant",
             "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                        {"column": "street", "ty": "string", "max_length": 40,
                         "nullable": true}]}}]});
        std::fs::write(dir.join("0001_t.json"), create.to_string()).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        boot_migrate_v2(&pool, &dir, stop, BOOT_STALE_AFTER)
            .await
            .expect("0001");
        let values: Vec<String> = (1..=ROWS).map(|i| format!("({i}, 's')")).collect();
        crate::sql::raw_execute_pool(
            &format!("INSERT INTO bg_t (id, street) VALUES {}", values.join(", ")),
            Vec::new(),
            &pool,
        )
        .await
        .unwrap();
        let mov = serde_json::json!({"engine": 2, "format": 1, "id": "0002_move",
            "app": "project", "parents": ["0001_t"], "target": "tenant", "operations": [
            {"op": "data_sql", "v": 1, "id": "move_v1",
             "tables": {"read": ["bg_t"], "write": ["bg_t.street"]},
             "up": {"any": "UPDATE {{t:bg_t}} SET {{c:street}} = {{?}} WHERE {{batch_range}}"},
             "binds": [{"ty": "string", "value": "moved"}],
             "batch": {"table": "bg_t", "key": "id", "size": 1, "sleep_ms": 150},
             "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"},
                                                {"code": "MV2-W010", "reason": "test"}]}]});
        std::fs::write(dir.join("0002_move.json"), mov.to_string()).unwrap();
        let ledger = crate::migrate::v2::ledger::Ledger::default_names();
        let batches = || async {
            crate::migrate::v2::ledger::Ledger::default_names()
                .event_kinds(&pool, ("project", "0002_move"))
                .await
                .unwrap()
                .iter()
                .filter(|k| *k == "batch")
                .count()
        };
        let moved = || async {
            let n: Vec<(i64,)> = crate::sql::raw_query_pool(
                "SELECT COUNT(*) FROM bg_t WHERE street = 'moved'",
                Vec::new(),
                &pool,
            )
            .await
            .unwrap();
            n[0].0
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let (pa, pb) = (free_port(), free_port());
        let a = Replica::start(&dir, &url, pa);
        // A binds at once and keeps the gate shut while it moves rows.
        while batches().await < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "A never moved 3 batches"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(http_status(pa, "/health").await, Some(200));
        assert_eq!(http_status(pa, "/ready").await, Some(503));
        assert_eq!(http_status(pa, "/anything").await, Some(503));
        let b = Replica::start(&dir, &url, pb);
        while http_status(pb, "/health").await != Some(200) {
            assert!(std::time::Instant::now() < deadline, "B never bound");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(http_status(pb, "/ready").await, Some(503));
        // Kill -9 the migrating replica mid-move.
        drop(a);
        let at_kill = moved().await;
        assert!(at_kill < ROWS, "the move ended before the kill");
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "B never opened its gate"
            );
            match http_status(pb, "/ready").await {
                Some(200) => break,
                Some(503) => match http_status(pb, "/anything").await {
                    Some(503) => {}
                    // B opened its gate between the two calls.
                    Some(404) => assert_eq!(http_status(pb, "/ready").await, Some(200)),
                    other => panic!("/anything on B: {other:?}"),
                },
                other => panic!("/ready on B: {other:?}"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(moved().await, ROWS);
        // One committed batch per row: none ran twice.
        assert_eq!(batches().await, usize::try_from(ROWS).unwrap());
        let rows = ledger.rows(&pool).await.unwrap();
        assert!(rows
            .iter()
            .all(|r| r.state == crate::migrate::v2::ledger::RowState::Applied));
        drop(b);
    }

    /// A data step with nothing to run here stops boot before any statement.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v2_boot_refuses_a_missing_data_step_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let file = serde_json::json!({"engine": 2, "format": 1, "id": "0001_t", "app": "project",
            "parents": [], "target": "tenant", "operations": [
            {"op": "create_table", "v": 1, "table": {"name": "bm_t", "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}},
            {"op": "data_sql", "v": 1, "id": "pg_only_v1", "tables": {"write": ["bm_t"]},
             "up": {"postgres": "DELETE FROM {{t:bm_t}}"}, "down": {"noop": "dropped"}}]});
        std::fs::write(dir.join("0001_t.json"), file.to_string()).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let e = boot_migrate_v2(&pool, &dir, stop, BOOT_STALE_AFTER)
            .await
            .expect_err("refused");
        assert!(e.to_string().contains("MV2-E029"), "{e}");
        assert!(!crate::migrate::try_table_exists_here(&pool, "bm_t")
            .await
            .unwrap());
        assert!(
            !crate::migrate::try_table_exists_here(&pool, crate::migrate::SYSTEM_LEDGER_TABLE)
                .await
                .unwrap()
        );
    }

    /// Boot on a database switched to engine v2 warns and serves; the CLI
    /// verb refuses.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn v1_boot_serves_on_switched_db() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("app.db").display());
        let pool = crate::sql::Pool::connect(&url).await.expect("connect");
        crate::sql::raw_execute_pool(
            "CREATE TABLE __rustango_migrations_v2 (id TEXT)",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap();
        auto_migrate(&pool, &dir).await.expect("boot serves");
        let mut out = Vec::new();
        let err =
            crate::manage::migrate::run_with_writer(&pool, &dir, ["migrate".into()], &mut out)
                .await
                .expect_err("CLI refuses");
        assert!(
            matches!(err, crate::migrate::MigrateError::SwitchedToV2 { .. }),
            "{err}"
        );
        let v1 = crate::migrate::LEDGER_TABLE;
        assert!(!crate::migrate::try_table_exists_here(&pool, v1)
            .await
            .unwrap());
    }

    /// The registry's backend comes from the URL's scheme alone, whatever
    /// else is compiled in; an unknown scheme gets the tenancy hint.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn the_registry_backend_follows_the_url_scheme() {
        use crate::sql::Pool;
        #[cfg(feature = "mysql")]
        assert!(matches!(
            open_registry("mysql://u:pw@db.example/app", true).await,
            Ok(Pool::Mysql(_))
        ));
        #[cfg(feature = "sqlite")]
        assert!(matches!(
            open_registry("sqlite::memory:", true).await,
            Ok(Pool::Sqlite(_))
        ));
        #[cfg(feature = "postgres")]
        assert!(matches!(
            open_registry("postgres://u:pw@db.example/app", true).await,
            Ok(Pool::Postgres(_))
        ));
        let err = open_registry("mariadb://u:pw@db.example/app", true)
            .await
            .err()
            .expect("an unknown scheme")
            .to_string();
        assert!(err.contains("schema-mode tenancy"), "{err}");
        assert!(!err.contains("pw"), "{err}");
    }

    /// `with_tenant_pools` reaches a SQLite tenancy verb: cap 0
    /// skips the one tenant; the default config would warm it.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn sqlite_tenancy_verbs_honour_with_tenant_pools() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let tenant_url = format!("sqlite://{}?mode=rwc", tmp.path().join("t.db").display());
        let cli = Cli::new()
            .tenancy()
            .migrations_dir(tmp.path().join("migrations"))
            .with_tenant_pools(crate::tenancy::TenantPoolsConfig {
                max_cached_database_pools: 0,
                ..Default::default()
            });
        let registry = crate::sql::Pool::connect_sqlite(&url)
            .await
            .expect("connect");
        let run = |args: &[&str]| args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut out: Vec<u8> = Vec::new();
        for args in [
            run(&["migrate-registry"]),
            run(&[
                "create-tenant",
                "acme",
                "--mode",
                "database",
                "--backend",
                "sqlite",
                "--database-url",
                &tenant_url,
                "--host-pattern",
                "acme.localhost",
                "--no-migrate",
            ]),
            run(&["prewarm-pools"]),
        ] {
            cli.run_tenancy_verb_to(registry.clone(), &url, args, &mut out)
                .await
                .expect("verb");
        }
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("skipped (cap) 1"), "{out}");
    }

    /// `check --deploy` warns while a `[tenancy]` pool cap is below the
    /// active tenants, whichever of settings and code named the cap.
    #[cfg(all(feature = "tenancy", feature = "sqlite", feature = "config"))]
    #[tokio::test]
    async fn check_deploy_warns_about_a_pool_cap_below_the_tenants() {
        use crate::core::tenant::StorageMode;
        use crate::tenancy::TenantPoolsConfig;
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let registry = crate::sql::Pool::connect_sqlite(&url)
            .await
            .expect("connect");
        let new = || {
            Cli::new()
                .tenancy()
                .migrations_dir(tmp.path().join("migrations"))
        };
        let run = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        new()
            .run_tenancy_verb_to(
                registry.clone(),
                &url,
                run(&["migrate-registry"]),
                &mut Vec::new(),
            )
            .await
            .expect("migrate-registry");
        for (slug, active) in [("a", true), ("b", true), ("gone", false)] {
            let mut org = crate::testkit::org_with(|o| {
                o.slug = slug.into();
                o.storage_mode = StorageMode::Database;
                o.database_url = Some(url.clone());
                o.host_pattern = Some(format!("{slug}.localhost"));
                o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
                o.active = active;
            });
            org.insert(&crate::sql::Pool::from(registry.clone()))
                .await
                .expect("org");
        }
        let settings = |cap| {
            let mut s = crate::config::Settings::default();
            s.tenancy.max_cached_database_pools = std::num::NonZeroUsize::new(cap);
            s
        };
        let code = |cap| TenantPoolsConfig {
            max_cached_database_pools: cap,
            ..Default::default()
        };
        for (cli, warned) in [
            (new(), false),
            (new().with_settings(&settings(1)), true),
            (new().with_settings(&settings(2)), false),
            // Code wins over the setting, in either call order.
            (
                new().with_tenant_pools(code(5)).with_settings(&settings(1)),
                false,
            ),
            (
                new().with_settings(&settings(5)).with_tenant_pools(code(1)),
                true,
            ),
            // The rest of a code config stays when a setting fills in a cap.
            (
                new()
                    .with_settings(&settings(1))
                    .with_tenant_pools(TenantPoolsConfig::default()),
                true,
            ),
        ] {
            let mut out: Vec<u8> = Vec::new();
            // Errors on the test env's unset settings; the report is still written.
            let _ = cli
                .run_tenancy_verb_to(
                    registry.clone(),
                    &url,
                    run(&["check", "--deploy"]),
                    &mut out,
                )
                .await;
            let out = String::from_utf8_lossy(&out);
            assert_eq!(
                out.contains("max_cached_database_pools is 1, but 2 tenants"),
                warned,
                "{out}"
            );
            assert!(!out.contains("max_cached_scoped_pools"), "{out}");
        }
    }

    /// `check --deploy` reports the secret key only when provisioning is mounted.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn check_deploy_reports_the_secret_key_with_provisioning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let registry = crate::sql::Pool::connect_sqlite(&url)
            .await
            .expect("connect");
        let args = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        for provisioning in [false, true] {
            let mut cli = Cli::new()
                .tenancy()
                .migrations_dir(tmp.path().join("migrations"));
            if provisioning {
                cli = cli.with_tenant_provisioning(tmp.path().join("migrations"));
            }
            let mut out: Vec<u8> = Vec::new();
            cli.run_tenancy_verb_to(
                registry.clone(),
                &url,
                args(&["migrate-registry"]),
                &mut out,
            )
            .await
            .expect("migrate-registry");
            let mut out: Vec<u8> = Vec::new();
            // Errors on the test env's unset settings; the report is still written.
            let _ = cli
                .run_tenancy_verb_to(
                    registry.clone(),
                    &url,
                    args(&["check", "--deploy"]),
                    &mut out,
                )
                .await;
            let out = String::from_utf8_lossy(&out);
            assert_eq!(out.contains("RUSTANGO_SECRET_KEY"), provisioning, "{out}");
        }
    }

    #[test]
    fn defaults_are_sensible() {
        let cli = Cli::new().bind("0.0.0.0:8080"); // pin past any inherited RUSTANGO_BIND
        assert_eq!(cli.bind, "0.0.0.0:8080");
        assert_eq!(cli.migrations_dir, std::path::PathBuf::from("./migrations"));
        assert!(!cli.tenancy);
        #[cfg(feature = "postgres")]
        assert!(cli.seed.is_none());
    }

    #[test]
    fn builder_methods_chain() {
        let cli = Cli::new()
            .bind("127.0.0.1:7777")
            .migrations_dir("custom/migrations")
            .tenancy();
        assert_eq!(cli.bind, "127.0.0.1:7777");
        assert_eq!(
            cli.migrations_dir,
            std::path::PathBuf::from("custom/migrations")
        );
        assert!(cli.tenancy);
    }

    #[test]
    fn seed_hook_stored() {
        let cli = Cli::new().seed(|_pool| async { Ok(()) });
        assert!(cli.seed.is_some());
    }

    /// `before_serve` runs after `seed`, and its error stops the boot.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn before_serve_runs_after_seed_and_its_error_stops_the_boot() {
        use std::sync::{Arc, Mutex};
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let (o1, o2) = (Arc::clone(&order), Arc::clone(&order));
        let mut cli = Cli::new()
            .before_serve(move |_pool| async move {
                o2.lock().unwrap().push("before_serve");
                Err("tenant key does not open".into())
            })
            .seed(move |_pool| async move {
                o1.lock().unwrap().push("seed");
                Ok(())
            });
        let err = run_boot_hooks(cli.seed.take(), cli.before_serve.take(), &pool)
            .await
            .expect_err("a failing before_serve must stop the boot");
        assert_eq!(err.to_string(), "tenant key does not open");
        assert_eq!(*order.lock().unwrap(), ["seed", "before_serve"]);
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// `run-server --bind` beats `RUSTANGO_BIND` and `[server] bind`.
    #[test]
    fn run_server_flags_beat_env_and_settings() {
        for tenancy in [false, true] {
            let mut cli = Cli::new().bind("127.0.0.1:9090");
            if tenancy {
                cli = cli.tenancy();
            }
            #[cfg(feature = "config")]
            {
                let mut s = crate::config::Settings::default();
                s.server.bind = Some("127.0.0.1:9091".into());
                cli = cli.with_settings(&s);
            }
            let flags = args(&["--bind", "127.0.0.1:8099"]);
            assert_eq!(cli.take_serve_args(&flags), Ok(None));
            assert_eq!(cli.bind, "127.0.0.1:8099", "tenancy={tenancy}");
        }
        #[cfg(feature = "tenancy")]
        {
            let mut cli = Cli::new().tenancy();
            assert_eq!(
                cli.take_serve_args(&args(&["--apex", "shop.test"])),
                Ok(None)
            );
            assert_eq!(cli.apex.as_deref(), Some("shop.test"));
        }
    }

    /// An unknown flag is refused before any database is opened, on both paths.
    #[tokio::test]
    async fn run_server_refuses_unknown_flags() {
        for tenancy in [false, true] {
            for verb in ["run-server", "runserver"] {
                let cli = if tenancy {
                    Cli::new().tenancy()
                } else {
                    Cli::new()
                };
                let err = cli
                    .run_with_args(args(&[verb, "--bogus"]))
                    .await
                    .expect_err("unknown flag accepted");
                assert!(err.to_string().contains("unknown flag `--bogus`"), "{err}");
            }
        }
        let err = Cli::new()
            .run_with_args(args(&["run-server", "--apex", "x"]))
            .await
            .expect_err("--apex without tenancy");
        assert!(err.to_string().contains("tenancy"), "{err}");
        // `--help` prints the usage and opens nothing.
        Cli::new()
            .tenancy()
            .run_with_args(args(&["run-server", "--help"]))
            .await
            .expect("help");
    }

    /// A project that loads no settings (the api template) still binds
    /// loopback in dev.
    #[test]
    fn unconfigured_dev_binds_loopback() {
        if std::env::var("RUSTANGO_BIND").is_ok() || std::env::var("RUSTANGO_ENV").is_ok() {
            return;
        }
        assert_eq!(Cli::new().bind, "127.0.0.1:8080");
    }

    /// `Cli::with_settings` honors `Settings.server.bind` when
    /// `RUSTANGO_BIND` env isn't set.
    #[cfg(feature = "config")]
    #[test]
    fn with_settings_picks_up_server_bind() {
        // We can't unset RUSTANGO_BIND mid-test (the workspace bans
        // unsafe std::env::set_var). Skip the assertion when the
        // test runner has it set — the priority guard is exercised
        // separately via the `_env_wins_over_settings` test.
        if std::env::var("RUSTANGO_BIND").is_ok() {
            return;
        }
        let mut s = crate::config::Settings::default();
        s.server.bind = Some("127.0.0.1:9090".into());
        let cli = Cli::new().with_settings(&s);
        assert_eq!(cli.bind, "127.0.0.1:9090");
    }

    /// `[tenancy.schema_aliases]` installs the rule; a bad one stops `run`
    /// and installs nothing.
    #[cfg(all(feature = "config", feature = "tenancy"))]
    #[test]
    fn with_settings_installs_the_schema_alias_rule() {
        use crate::sql::schema_alias::{schema_alias_rule, test_rule, uninstall_for_tests};
        let _rule = test_rule::LOCK.blocking_lock();
        uninstall_for_tests();
        let mut s = crate::config::Settings::default();
        let rule = |pattern: &str| {
            crate::config::SchemaAliasSettings::new(pattern)
                .with_map([("warehouse".to_owned(), "{p}_dw".to_owned())].into())
        };
        s.tenancy.schema_aliases = Some(rule("(?P<p>"));
        let bad = Cli::new().with_settings(&s);
        let e = bad.boot_settings_error().expect("a bad rule stops boot");
        assert!(e.to_string().contains("does not compile"), "{e}");
        assert!(schema_alias_rule().is_none());
        s.tenancy.schema_aliases = Some(rule(r"^(?P<p>app_[0-9a-f]{12})_web$"));
        let good = Cli::new().with_settings(&s);
        assert!(good.boot_settings_error().is_none());
        assert!(schema_alias_rule().is_some_and(|r| r.maps("warehouse")));
        uninstall_for_tests();
    }

    /// `[server] trusted_proxies` installs the real-IP layer, a bad entry
    /// stops `run`, and `with_trusted_proxies` in code wins.
    #[cfg(feature = "config")]
    #[test]
    fn with_settings_trusts_the_configured_proxies() {
        let mut s = crate::config::Settings::default();
        s.server.trusted_proxies = vec!["10.0.0.0/8".into()];
        let cli = Cli::new().with_settings(&s);
        assert!(cli.real_ip.is_some());
        assert!(cli.boot_settings_error().is_none());

        let code = Cli::new()
            .with_trusted_proxies(["192.168.0.1"])
            .unwrap()
            .with_settings(&s);
        let peer = std::net::IpAddr::from([192, 168, 0, 1]);
        assert!(code.real_ip.as_ref().is_some_and(|l| l.trusts(peer)));

        s.server.trusted_proxies = vec!["not-a-cidr".into()];
        let bad = Cli::new().with_settings(&s);
        assert!(bad.real_ip.is_none());
        assert!(bad.boot_settings_error().is_some());
    }

    /// `[database] url` reaches the one URL resolver; env vars still win there.
    #[cfg(feature = "config")]
    #[test]
    fn with_settings_hands_the_database_url_to_the_resolver() {
        let mut s = crate::config::Settings::default();
        s.database.url = Some("sqlite::memory:".into());
        let _cli = Cli::new().with_settings(&s);
        assert_eq!(crate::env::settings_database_url(), Some("sqlite::memory:"));
    }

    /// `[tenancy] apex_domain` reaches the apex the server uses.
    #[cfg(all(feature = "config", feature = "tenancy"))]
    #[test]
    fn with_settings_sets_the_tenancy_apex() {
        use crate::tenancy::server as srv;
        let _g = srv::APEX_TEST_LOCK.blocking_lock();
        let mut env = crate::error::test_env::lock();
        env.remove("RUSTANGO_APEX_DOMAIN");
        srv::reset_apex_domain_setting();
        let mut s = crate::config::Settings::default();
        s.tenancy.apex_domain = Some("apex.example.com".into());
        let _cli = Cli::new().with_settings(&s);
        // Checked on the recorded value, so a set RUSTANGO_APEX_DOMAIN cannot hide it.
        assert_eq!(
            srv::apex_domain_setting().as_deref(),
            Some("apex.example.com")
        );
        assert_eq!(
            srv::ServerConfig::from_env().apex_domain,
            "apex.example.com"
        );
        srv::reset_apex_domain_setting();
    }

    /// Settings.server.bind = None doesn't clobber the existing
    /// bind value — the field is `Option`-typed, missing keys fall
    /// through.
    #[cfg(feature = "config")]
    #[test]
    fn with_settings_unset_bind_preserves_existing() {
        let s = crate::config::Settings::default(); // .server.bind == None
        let cli = Cli::new().bind("127.0.0.1:5555").with_settings(&s);
        assert_eq!(cli.bind, "127.0.0.1:5555");
    }

    /// Explicit `.bind(...)` after `.with_settings(...)` wins —
    /// the most-specific call site beats any earlier resolution.
    #[cfg(feature = "config")]
    #[test]
    fn explicit_bind_after_with_settings_wins() {
        let mut s = crate::config::Settings::default();
        s.server.bind = Some("127.0.0.1:9090".into());
        let cli = Cli::new().with_settings(&s).bind("127.0.0.1:1111");
        assert_eq!(cli.bind, "127.0.0.1:1111");
    }

    /// `Settings.routes.legacy_preset = true` makes
    /// `Cli::with_settings` produce a RouteConfig matching the legacy
    /// `__`-prefixed shape — without any code-side .routes() call.
    #[cfg(all(feature = "config", feature = "tenancy"))]
    #[test]
    fn with_settings_routes_legacy_preset() {
        let mut s = crate::config::Settings::default();
        s.routes.legacy_preset = Some(true);
        let cli = Cli::new().tenancy().with_settings(&s);
        let rc = cli.routes.expect("routes set by with_settings");
        assert_eq!(rc.login_url, "/__login");
        assert_eq!(rc.admin_url, "/__admin");
    }

    /// Per-field overrides in TOML layer on top of the chosen preset.
    #[cfg(all(feature = "config", feature = "tenancy"))]
    #[test]
    fn with_settings_routes_per_field_override() {
        let mut s = crate::config::Settings::default();
        s.routes.admin_url = Some("/manage".into());
        s.routes.login_url = Some("/sign-in".into());
        let cli = Cli::new().tenancy().with_settings(&s);
        let rc = cli.routes.expect("routes set");
        assert_eq!(rc.admin_url, "/manage");
        assert_eq!(rc.login_url, "/sign-in");
        // Non-overridden fields fall through to the friendly default.
        assert_eq!(rc.audit_url, "/audit");
        assert_eq!(rc.impersonation_handoff_url, "/_impersonation_handoff");
    }

    /// An explicit `.routes(custom)` call BEFORE `.with_settings(...)`
    /// is preserved as the base — TOML overrides layer on top.
    #[cfg(all(feature = "config", feature = "tenancy"))]
    #[test]
    fn explicit_routes_then_with_settings_layers_overrides() {
        use crate::tenancy::RouteConfig;
        let mut base = RouteConfig::legacy();
        base.tenant_session_ttl = std::time::Duration::from_secs(60);
        let mut s = crate::config::Settings::default();
        s.routes.admin_url = Some("/console".into());
        let cli = Cli::new().tenancy().routes(base).with_settings(&s);
        let rc = cli.routes.expect("routes set");
        assert_eq!(
            rc.tenant_session_ttl.as_secs(),
            60,
            "explicit .routes() base preserved"
        );
        assert_eq!(rc.admin_url, "/console", "TOML override applied");
        assert_eq!(
            rc.login_url, "/__login",
            "non-overridden legacy field preserved"
        );
    }

    #[test]
    fn default_impl_matches_new() {
        let a = Cli::default();
        let b = Cli::new();
        assert_eq!(a.bind, b.bind);
        assert_eq!(a.migrations_dir, b.migrations_dir);
        assert_eq!(a.tenancy, b.tenancy);
    }

    /// `Cli::with_settings` stashes the Settings clone so runserver
    /// can apply security/cors/access_log/body_limit layers on top
    /// of the user's API router. Without `.with_settings`, the
    /// handle stays None — projects not using the layered loader
    /// pay no overhead.
    /// One bad value must not boot on Cli defaults, with no allowed_hosts,
    /// headers or login limits. Only a missing file falls back.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn a_bad_settings_value_fails_boot_but_a_missing_file_does_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("default.toml"),
            "[security]\nsecure_ssl_redirect = 1\n",
        )
        .unwrap();
        let bad = crate::config::Settings::load_from(dir.path(), "dev");
        assert!(matches!(bad, Err(crate::config::ConfigError::Shape(_))));
        let cli = Cli::new().with_loaded_settings(bad);
        assert!(cli.settings_for_layers.is_none());
        let err = cli
            .boot_settings_error()
            .expect("a bad value must fail boot");
        assert!(err.to_string().contains("secure_ssl_redirect"), "{err}");

        let empty = tempfile::tempdir().unwrap();
        let missing = crate::config::Settings::load_from(empty.path(), "dev");
        assert!(Cli::new()
            .with_loaded_settings(missing)
            .boot_settings_error()
            .is_none());
    }

    /// A missing config only warns, prod included: env-only containers must boot.
    #[cfg(feature = "config")]
    #[test]
    fn a_missing_config_does_not_fail_boot_even_on_prod() {
        let empty = tempfile::tempdir().unwrap();
        let missing = || crate::config::Settings::load_from(empty.path(), "prod");
        let prod = Cli::new().with_loaded_settings_on_tier(missing(), "production");
        assert!(prod.boot_settings_error().is_none());
        let dev = Cli::new().with_loaded_settings_on_tier(missing(), "dev");
        assert!(dev.boot_settings_error().is_none());
    }

    #[cfg(feature = "config")]
    #[test]
    fn with_settings_stashes_handle_for_runtime_layering() {
        let s = crate::config::Settings::default();
        let cli = Cli::new().with_settings(&s);
        assert!(
            cli.settings_for_layers.is_some(),
            "with_settings must stash the handle so runserver can apply layers"
        );

        let cli_no_settings = Cli::new();
        assert!(cli_no_settings.settings_for_layers.is_none());
    }

    /// Plain cookies are named only where nobody said this is a dev machine.
    #[cfg(all(
        feature = "config",
        any(feature = "admin", feature = "tenancy", feature = "csrf")
    ))]
    #[test]
    fn plain_cookies_without_a_tier_are_warned_about() {
        for env in [None, Some(""), Some("  ")] {
            let warning = plain_cookies_warning(true, env).expect("warned");
            assert!(warning.contains("RUSTANGO_ENV=prod"), "{warning}");
            assert_eq!(plain_cookies_warning(false, env), None);
        }
        for env in ["dev", "test", "prod", "staging"] {
            assert_eq!(plain_cookies_warning(true, Some(env)), None, "{env}");
        }
    }

    /// `apply_settings_layers` runs to completion on default
    /// settings without panicking on axum layer-stacking
    /// constraints. End-to-end header-presence assertions live in
    /// the per-module smoke tests for each layer.
    /// The detector must name exactly the layer-driving settings that
    /// are configured, and stay quiet when none are. A false positive would
    /// train people to ignore the warning; a false negative is the original bug.
    #[cfg(feature = "config")]
    #[test]
    fn inert_settings_detector_names_only_configured_layers() {
        use crate::config::Settings;

        // Nothing configured → nothing to warn about.
        assert!(inert_layer_settings(&Settings::default()).is_empty());

        // Each layer-driving field is reported, and only that field.
        let mut s = Settings::default();
        s.security.headers_preset = Some("strict".into());
        assert_eq!(inert_layer_settings(&s), vec!["security.headers_preset"]);

        let mut s = Settings::default();
        s.server.max_body_bytes = Some(1024);
        s.security.cors_allowed_origins = vec!["https://example.com".into()];
        assert_eq!(
            inert_layer_settings(&s),
            vec!["server.max_body_bytes", "security.cors_allowed_origins"]
        );

        // A setting that drives no layer must NOT trigger the warning.
        let mut s = Settings::default();
        s.database.url = Some("irrelevant".into());
        assert!(inert_layer_settings(&s).is_empty());

        // The outer `[security]` layers and the CSRF origins count too.
        let mut s = Settings::default();
        s.security.allowed_hosts = vec!["example.com".into()];
        s.security.secure_ssl_redirect = Some(true);
        s.security.secure_proxy_ssl_header = vec!["x-forwarded-proto".into(), "https".into()];
        s.security.secure_redirect_exempt = vec!["/health".into()];
        s.security.csrf_trusted_origins = vec!["https://spa.example.com".into()];
        assert_eq!(
            inert_layer_settings(&s),
            vec![
                "security.allowed_hosts",
                "security.secure_ssl_redirect",
                "security.secure_proxy_ssl_header",
                "security.secure_redirect_exempt",
                "security.csrf_trusted_origins",
            ]
        );

        // Read by the always-mounted access log, but only from applied settings.
        let mut s = Settings::default();
        s.audit.redact_query_params = vec!["token".into()];
        s.logging.access_log = Some(false);
        assert_eq!(
            inert_layer_settings(&s),
            vec!["audit.redact_query_params", "logging.access_log"]
        );
        // `true` is the default: nothing is lost.
        let mut s = Settings::default();
        s.logging.access_log = Some(true);
        assert!(inert_layer_settings(&s).is_empty());
    }

    /// `Cli::tenant_header` reaches the builder's resolver chain.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn tenant_header_reaches_the_builder() {
        use crate::server::resolver_tests::{registry, x_org_pick};
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = registry().await;
        let builder = |cli: Cli| {
            let b = crate::server::Builder::from_pool(sq.clone(), url.clone(), "localhost");
            cli.tenancy_builder(b, None)
        };
        assert_eq!(x_org_pick(&builder(Cli::new()), &sq).await, None);
        let cli = Cli::new().tenant_header(crate::tenancy::HeaderResolver::default());
        assert_eq!(
            x_org_pick(&builder(cli), &sq).await.as_deref(),
            Some("acme")
        );
    }

    /// `Cli::unresolved_tenant` reaches the builder.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn unresolved_tenant_reaches_the_builder() {
        use crate::server::resolver_tests::{get, hosted_registry, setup_router};
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let b = crate::server::Builder::from_pool(sq, url, "localhost");
        let app = Cli::new()
            .unresolved_tenant(setup_router())
            .tenancy_builder(b, None)
            .into_router()
            .await
            .expect("assemble");
        assert_eq!(
            get(&app, "ghost.localhost", "/").await,
            (200, "unresolved:true".into())
        );
    }

    /// The unresolved router gets the api layers: CORS from `[security]`.
    #[cfg(all(feature = "tenancy", feature = "config", feature = "sqlite"))]
    #[tokio::test]
    async fn unresolved_tenant_gets_the_api_layers() {
        use crate::server::resolver_tests::{hosted_registry, setup_router};
        use tower::ServiceExt as _;
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let mut s = crate::config::Settings::default();
        s.security.cors_allowed_origins = vec!["https://app.example".into()];
        let b = crate::server::Builder::from_pool(sq, url, "localhost");
        let app = Cli::new()
            .with_settings(&s)
            .unresolved_tenant(setup_router())
            .tenancy_builder(b, None)
            .into_router()
            .await
            .expect("assemble");
        let req = axum::http::Request::get("/")
            .header("host", "ghost.localhost")
            .header("origin", "https://app.example")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.headers()["access-control-allow-origin"],
            "https://app.example"
        );
    }

    /// The tenant admin's title is `[admin] title`, else `[brand] name`.
    #[cfg(all(feature = "tenancy", feature = "config"))]
    #[test]
    fn the_admin_title_setting_falls_back_to_the_brand_name() {
        let mut s = crate::config::Settings::default();
        assert_eq!(admin_title_setting(&s), None);
        s.brand.name = Some("Acme".into());
        assert_eq!(admin_title_setting(&s).as_deref(), Some("Acme"));
        s.admin.title = Some("Acme Admin".into());
        assert_eq!(admin_title_setting(&s).as_deref(), Some("Acme Admin"));
        s.admin.title = Some(String::new());
        assert_eq!(admin_title_setting(&s).as_deref(), Some("Acme"));
    }

    /// What both tenancy paths hand the builder, checked
    /// by request: headers, Host allowlist outermost, HTTPS redirect with
    /// its proxy header and exempt paths.
    #[cfg(all(feature = "tenancy", feature = "config", feature = "sqlite"))]
    #[tokio::test]
    async fn tenancy_builder_hands_over_every_outer_layer() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt as _;

        // Its registry has no `rustango_orgs`, so it opens the global breaker.
        let _iso = crate::tenancy::isolated_resolver().await;

        let mut s = crate::config::Settings::default();
        s.security.allowed_hosts = vec![".localhost".into()];
        s.security.secure_ssl_redirect = Some(true);
        s.security.secure_proxy_ssl_header = vec!["x-forwarded-proto".into(), "https".into()];
        s.security.secure_redirect_exempt = vec!["/app".into()];
        let cli = Cli::new().with_settings(&s);

        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let (_, outer) = apply_settings_layers(Router::new(), &s, Identity::new());
        let builder = crate::server::Builder::from_pool(pool, url, "localhost");
        let app = cli
            .tenancy_builder(builder, Some(outer))
            .into_router()
            .await
            .expect("assemble");

        let send = |host: &str, uri: &str, https: bool| {
            let mut req = Request::builder().uri(uri).header("host", host);
            if https {
                req = req.header("x-forwarded-proto", "https");
            }
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        // Refused, not redirected to: the allowlist is outermost.
        let r = send("evil.example", "/login", false).await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // Plain HTTP is redirected; the proxy header and exempt path are not.
        let r = send("acme.localhost", "/login", false).await.unwrap();
        assert_eq!(r.status(), StatusCode::MOVED_PERMANENTLY);
        let r = send("acme.localhost", "/login", true).await.unwrap();
        assert_ne!(r.status(), StatusCode::MOVED_PERMANENTLY);
        assert!(r.headers().contains_key("x-frame-options"));
        let r = send("acme.localhost", "/app", false).await.unwrap();
        assert_ne!(r.status(), StatusCode::MOVED_PERMANENTLY);
    }

    /// `[server] shutdown_timeout_secs` reaches the tenancy server's drain.
    #[cfg(all(feature = "tenancy", feature = "config", feature = "sqlite"))]
    #[tokio::test]
    async fn tenancy_builder_hands_over_the_drain_timeout() {
        let mut s = crate::config::Settings::default();
        s.server.shutdown_timeout_secs = Some(7);
        let pool = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("connect");
        let builder = crate::server::Builder::from_pool(pool, "sqlite::memory:", "localhost");
        let builder = Cli::new().with_settings(&s).tenancy_builder(builder, None);
        assert_eq!(builder.drain_timeout, std::time::Duration::from_secs(7));
    }

    /// `[admin]` and `[server] request_timeout_secs` reach the tenancy server,
    /// and `[admin] url_prefix` its routes.
    #[cfg(all(feature = "tenancy", feature = "config", feature = "sqlite"))]
    #[tokio::test]
    async fn tenancy_builder_hands_over_the_admin_settings() {
        let mut s = crate::config::Settings::default();
        s.admin.subtitle = Some("Back office".into());
        s.admin.allowed_tables = vec!["orders".into(), "items".into()];
        s.admin.read_only_tables = vec!["orders".into()];
        s.admin.url_prefix = Some("/backoffice/".into());
        s.admin.docs_link = Some(crate::server::DocsLink::hidden());
        s.admin.session_timeout_minutes = Some(15);
        s.routes.admin_url = Some("/control".into());
        s.server.request_timeout_secs = Some(9);
        let pool = crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy");
        let builder = crate::server::Builder::from_pool(pool, "sqlite::memory:", "localhost");
        let cli = Cli::new().tenancy().with_settings(&s);
        let routes = cli.routes.as_ref().unwrap();
        assert_eq!(routes.admin_url, "/backoffice");
        assert_eq!(routes.docs_link, crate::server::DocsLink::hidden());
        let quarter = std::time::Duration::from_secs(15 * 60);
        assert_eq!(routes.tenant_idle_timeout, Some(quarter));
        let b = cli.tenancy_builder(builder, None);
        assert_eq!(b.admin_subtitle.as_deref(), Some("Back office"));
        assert_eq!(b.show_only, ["orders", "items"]);
        assert_eq!(b.read_only, ["orders"]);
        assert!(b.request_timeout.is_some());
    }

    /// `[server] max_body_bytes` reaches the operator console and tenant admin.
    #[cfg(all(feature = "tenancy", feature = "config", feature = "sqlite"))]
    #[tokio::test]
    async fn tenancy_builder_hands_over_the_body_limit() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt as _;
        let _iso = crate::tenancy::isolated_resolver().await;
        let mut s = crate::config::Settings::default();
        s.server.max_body_bytes = Some(64);
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let builder = crate::server::Builder::from_pool(pool, url, "localhost");
        let app = Cli::new()
            .with_settings(&s)
            .tenancy_builder(builder, None)
            .into_router()
            .await
            .expect("assemble");
        for host in ["localhost", "acme.localhost"] {
            let req = Request::post("/login")
                .header("host", host)
                .header("content-length", "1000")
                .body(Body::from(vec![b'a'; 1000]))
                .unwrap();
            let r = app.clone().oneshot(req).await.unwrap();
            assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE, "{host}");
        }
    }

    /// `with_trusted_proxies` reaches the tenancy builder: the
    /// access log names the client behind the proxy, not the proxy.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[test]
    fn tenancy_builder_hands_over_the_trusted_proxies() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        let _serial = super::tracing_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_iso, app) = rt.block_on(async {
            let iso = crate::tenancy::isolated_resolver().await;
            let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
            let pool = crate::sql::SqlitePool::connect(&url)
                .await
                .expect("connect");
            let builder = crate::server::Builder::from_pool(pool, url, "localhost");
            let app = Cli::new()
                .with_trusted_proxies(["10.0.0.0/8"])
                .expect("valid CIDR")
                .tenancy_builder(builder, None)
                .into_router()
                .await
                .expect("assemble");
            (iso, app)
        });
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(buf.clone()),
        );
        tracing::callsite::rebuild_interest_cache();
        tracing::subscriber::with_default(subscriber, || {
            let mut req = Request::builder()
                .uri("/whoami")
                .header("host", "localhost")
                .header("x-forwarded-for", "203.0.113.9")
                .body(Body::empty())
                .unwrap();
            let peer: std::net::SocketAddr = "10.0.0.5:4000".parse().unwrap();
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            rt.block_on(app.oneshot(req)).expect("request");
        });
        let out = buf.contents();
        let line = out
            .lines()
            .find(|l| l.contains("rustango::access_log") && l.contains("/whoami"));
        assert!(
            line.is_some_and(|l| l.contains("203.0.113.9") && !l.contains("10.0.0.5")),
            "access log does not name the client: {out}"
        );
    }

    #[cfg(feature = "config")]
    #[test]
    fn apply_settings_layers_smoke() {
        let s = crate::config::Settings::default();
        let router: Router = Router::new();
        let _ = apply_settings_layers(router, &s, Identity::new());
    }

    /// `apply_settings_layers` mounts host_validation +
    /// ssl_redirect when the new `SecuritySettings` fields are set.
    /// Smoke test: the layer chain composes without panicking when
    /// every new field is populated.
    #[cfg(all(feature = "config", feature = "admin"))]
    #[test]
    fn apply_settings_layers_with_security_middlewares_composes() {
        let mut s = crate::config::Settings::default();
        s.security.allowed_hosts = vec!["example.com".into(), ".example.com".into()];
        s.security.secure_ssl_redirect = Some(true);
        s.security.secure_proxy_ssl_header = vec!["X-Forwarded-Proto".into(), "https".into()];
        s.security.secure_redirect_exempt = vec!["/health".into()];
        let router: Router = Router::new();
        let _ = apply_settings_layers(router, &s, Identity::new());
    }

    /// Both layers are opt-in — defaults don't mount them. The
    /// smoke test above proves they CAN mount; this one proves
    /// they DON'T mount unsolicited.
    #[cfg(all(feature = "config", feature = "admin"))]
    #[test]
    fn apply_settings_layers_default_does_not_force_opt_in_layers() {
        // Default Settings → empty allowed_hosts + secure_ssl_redirect = None.
        // The function returns a Router; we can't introspect the
        // tower-layer stack directly, but we can assert that
        // building it with defaults succeeds (host_validation +
        // ssl_redirect branches are skipped without panicking).
        let s = crate::config::Settings::default();
        assert!(s.security.allowed_hosts.is_empty());
        assert!(s.security.secure_ssl_redirect.is_none());
        let _ = apply_settings_layers(Router::new(), &s, Identity::new());
    }

    /// `Cli::with_health` flips the flag for the runserver path.
    #[test]
    fn with_health_flips_flag() {
        let cli_default = Cli::new();
        assert!(!cli_default.health_endpoints, "default off");
        let cli_with = Cli::new().with_health();
        assert!(cli_with.health_endpoints);
    }

    /// `Cli::with_static` accumulates `(prefix, root_dir)` entries —
    /// repeating the call mounts more than one directory and the
    /// order is preserved.
    #[cfg(feature = "_http_layers")]
    #[test]
    fn with_static_accumulates_in_order() {
        let cli = Cli::new()
            .with_static("/static", "./assets")
            .with_static("/uploads", "./var/uploads");
        assert_eq!(cli.static_dirs.len(), 2);
        assert_eq!(cli.static_dirs[0].0, "/static");
        assert_eq!(
            cli.static_dirs[0].1.root(),
            std::path::Path::new("./assets")
        );
        assert_eq!(cli.static_dirs[1].0, "/uploads");
        assert_eq!(
            cli.static_dirs[1].1.root(),
            std::path::PathBuf::from("./var/uploads")
        );
    }

    /// `with_uploads` serves uploaded HTML as a download, `with_static` inline.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn with_uploads_downloads_html() {
        use tower::ServiceExt as _;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.html"), "<script></script>").unwrap();
        let cli = Cli::new()
            .with_static("/static", dir.path())
            .with_uploads("/uploads", dir.path());
        let app = mount_static_dirs(Router::new(), &cli.static_dirs);
        let get = |uri: &str| {
            axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let r = app.clone().oneshot(get("/uploads/x.html")).await.unwrap();
        assert_eq!(r.headers()["content-disposition"], "attachment");
        let r = app.oneshot(get("/static/x.html")).await.unwrap();
        assert!(r.headers().get("content-disposition").is_none());
    }

    /// `Cli::with_welcome()` flips the flag for the runserver path.
    #[test]
    fn with_welcome_flips_flag() {
        let cli_default = Cli::new();
        assert!(!cli_default.welcome_page, "default off");
        let cli_with = Cli::new().with_welcome();
        assert!(cli_with.welcome_page);
    }

    /// `try_mount_welcome` returns the original
    /// router unchanged (no panic) when the user's api already
    /// routes `GET /`, so a tenancy project with a per-tenant `/` handler
    /// still boots.
    // `try_mount_welcome` is `#[cfg(feature = "admin")]`, so these two follow
    // it. Only visible once `postgres,manage` compiled at all.
    #[cfg(feature = "admin")]
    #[test]
    fn try_mount_welcome_skips_on_root_collision_no_panic() {
        use axum::routing::get;
        async fn user_root() -> &'static str {
            "user index"
        }
        let api = Router::new().route("/", get(user_root));
        // Returns without panicking — the inner merge would have.
        let _ = try_mount_welcome(api);
    }

    /// `try_mount_welcome` mounts welcome cleanly when no
    /// conflict exists (the common case for fresh projects with
    /// no root handler).
    #[cfg(feature = "admin")]
    #[test]
    fn try_mount_welcome_succeeds_on_empty_router() {
        let api = Router::new();
        let _ = try_mount_welcome(api);
    }

    /// `Cli::with_logging()` flips the install flag — the actual
    /// install only happens at `run()` time so this is a pure
    /// builder check.
    #[cfg(all(feature = "config", feature = "runtime"))]
    #[test]
    fn with_logging_flips_install_flag() {
        let cli_default = Cli::new();
        assert!(!cli_default.install_logging, "default off");
        let cli_with = Cli::new().with_logging();
        assert!(cli_with.install_logging);
    }

    /// `with_csrf()` follows the session cookie policy, so plain-HTTP dev
    /// with `secure_cookies = false` gets a cookie the browser sends back.
    #[cfg(feature = "csrf")]
    #[tokio::test]
    async fn with_csrf_cookie_follows_the_session_policy() {
        assert!(Cli::new().csrf.is_none(), "default off");
        // The policy is a write-once global; assert against whatever it holds.
        let _ = crate::auth::signed_cookie::set_secure_cookies(false);
        let mount = Cli::new().with_csrf().csrf.expect("set");
        assert!(matches!(mount, CsrfMount::SessionPolicy));
        assert!(mount.layer(&[], &[], &[]).follows_session_policy());
        let cookie = csrf_cookie(CsrfMount::SessionPolicy).await;
        assert_eq!(
            cookie.contains("Secure"),
            crate::auth::signed_cookie::secure_cookies(),
            "{cookie}"
        );
    }

    /// An explicit config sets `Secure` itself, on and off.
    #[cfg(feature = "csrf")]
    #[tokio::test]
    async fn with_csrf_config_cookie_keeps_its_secure_flag() {
        for secure in [true, false] {
            let cfg = crate::forms::csrf::CsrfConfig {
                secure,
                ..Default::default()
            };
            assert!(!CsrfMount::Explicit(cfg.clone())
                .layer(&[], &[], &[])
                .follows_session_policy());
            let cookie = csrf_cookie(CsrfMount::Explicit(cfg)).await;
            assert_eq!(cookie.contains("Secure"), secure, "{cookie}");
        }
    }

    #[cfg(feature = "csrf")]
    async fn csrf_cookie(mount: CsrfMount) -> String {
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .layer(mount.layer(&[], &[], &[]));
        let req = axum::http::Request::get("/")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        resp.headers()[axum::http::header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[cfg(feature = "csrf")]
    #[test]
    fn allow_insecure_for_dev_clears_secure_flag() {
        use crate::forms::csrf::CsrfConfig;
        let cfg = CsrfConfig::default().allow_insecure_for_dev();
        assert!(!cfg.secure, "dev opt-out should clear Secure");
    }

    /// `with_csrf_config` overrides the default — verify the explicit
    /// values land on the stored config.
    #[cfg(feature = "csrf")]
    #[test]
    fn with_csrf_config_threads_overrides() {
        let cli = Cli::new().with_csrf_config(crate::forms::csrf::CsrfConfig {
            cookie_name: "custom_csrf".into(),
            header_name: "X-Custom-CSRF".into(),
            secure: true,
            trusted_origins: Vec::new(),
            exempt_prefixes: Vec::new(),
            ..Default::default()
        });
        let Some(CsrfMount::Explicit(csrf)) = cli.csrf else {
            panic!("with_csrf_config should store its config");
        };
        assert_eq!(csrf.cookie_name, "custom_csrf");
        assert_eq!(csrf.header_name, "X-Custom-CSRF");
        assert!(csrf.secure);
    }

    /// `mount_static_dirs` actually serves a file from the configured
    /// prefix end-to-end. Catches regressions like nesting the wrong
    /// router or forgetting the leading slash on the prefix.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn mount_static_dirs_serves_a_file() {
        use axum::body::Body;
        use axum::http::Request;
        use std::io::Write;
        use tempfile::TempDir;
        use tower::ServiceExt;

        let dir = TempDir::new().unwrap();
        let p = dir.path().join("hello.txt");
        std::fs::File::create(&p).unwrap().write_all(b"hi").unwrap();

        let app = mount_static_dirs(
            Router::new(),
            &[(
                "/static".into(),
                crate::http::static_files::StaticFiles::new(dir.path()),
            )],
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/static/hello.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    /// A tenancy project's `startapp` is the tenancy scaffolder, which
    /// knows `--with-bootstrap-migration`; the plain one shadowed it.
    #[cfg(feature = "tenancy")]
    #[test]
    fn tenancy_startapp_reaches_the_tenancy_scaffolder() {
        let args: Vec<String> = ["startapp", "blog", "--help"].map(String::from).into();
        let mut out = Vec::new();
        Cli::new()
            .tenancy()
            .run_pool_free(&args, &mut out)
            .expect("pool-free verb")
            .expect("help");
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("--with-bootstrap-migration"), "{out}");
    }

    crate::register_command!("zz-crate-cmd", "A crate's command", |_ctx, _args| async {
        Ok(())
    });

    /// `--help` lists registered and app commands, in both modes.
    #[test]
    fn help_lists_added_commands() {
        let modes: &[fn(Cli) -> Cli] = &[|c| c, |c| c.tenancy()];
        for mode in modes {
            let mut cli =
                mode(Cli::new()).command("zz-app-cmd", "An app command", |_, _| async { Ok(()) });
            cli.command_set = command::CommandSet::build(&cli.commands).unwrap();
            let mut out = Vec::new();
            cli.run_pool_free(&["--help".to_owned()], &mut out)
                .expect("pool-free")
                .expect("help");
            let out = String::from_utf8_lossy(&out);
            for needle in [
                "zz-crate-cmd",
                "A crate's command",
                "zz-app-cmd",
                "this app",
            ] {
                assert!(out.contains(needle), "{needle} missing:\n{out}");
            }
        }
    }

    /// The single-database `--help` lists the verbs of the project's engine:
    /// `dbmigrate` on engine v2, where `migrate` and `makemigrations` refuse.
    #[test]
    fn help_follows_the_project_engine() {
        let project = tempfile::tempdir().expect("tempdir");
        let dir = project.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let help = || {
            let mut out = Vec::new();
            Cli::new()
                .migrations_dir(&dir)
                .run_pool_free(&["--help".to_owned()], &mut out)
                .expect("pool-free")
                .expect("help");
            String::from_utf8(out).expect("utf8")
        };
        let lists =
            |text: &str, verb: &str| text.lines().any(|l| l.starts_with(&format!("  {verb}")));
        let v1 = help();
        assert!(
            lists(&v1, "migrate") && lists(&v1, "makemigrations"),
            "{v1}"
        );

        std::fs::write(
            dir.join("0001_initial.json"),
            r#"{"app": "project", "engine": 2, "format": 1, "id": "0001_initial", "operations": []}"#,
        )
        .unwrap();
        let v2 = help();
        assert!(lists(&v2, "dbmigrate apply"), "{v2}");
        for verb in crate::cli_verbs::ENGINE_V1_VERBS {
            assert!(!lists(&v2, verb), "engine v2 help lists `{verb}`:\n{v2}");
        }
    }

    /// A command named like a built-in verb stops the run before any verb.
    #[tokio::test]
    async fn a_command_clashing_with_a_builtin_verb_fails_at_startup() {
        let err = Cli::new()
            .command("migrate", "shadow", |_, _| async { Ok(()) })
            .run_with_args(vec!["--help".to_owned()])
            .await
            .expect_err("clash");
        assert!(err.to_string().contains("built-in verb"), "{err}");
    }
}

/// `Cli::with_health()` must reach every serving path.
///
/// Tested on the assembled router rather than on the source text of one
/// `runserver` arm: a source check tests a proxy, and the property is
/// that a request gets a 200.
#[cfg(all(
    test,
    feature = "admin",
    feature = "sqlite",
    feature = "runserver",
    feature = "manage"
))]
mod assemble_app_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    /// Serializes this module's tests.
    ///
    /// `tracing` caches per callsite whether any subscriber is
    /// interested, and that cache is process-global. The two health
    /// tests issue requests with no subscriber installed, so whichever
    /// reaches `tracing_layer`'s `info_span!` first can cache it as
    /// "nobody cares" — and the request-id test below then finds the
    /// span silently absent. Alone it passed; with the module it failed
    /// every run, and rebuilding the cache was not enough on its own
    /// because a sibling can poison it again a moment later.
    fn global_tracing_state() -> &'static std::sync::Mutex<()> {
        super::tracing_test_lock()
    }

    /// Take the lock, ignoring poisoning from an unrelated failure.
    fn serialized() -> std::sync::MutexGuard<'static, ()> {
        global_tracing_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn status(app: &Router, path: &str) -> StatusCode {
        app.clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .expect("request")
            .status()
    }

    /// A handler's own log event carries the request id, with the
    /// handler doing nothing to put it there.
    ///
    /// This is the property `request_id` existed for and never had:
    /// `RequestIdLayer` was mounted nowhere, and the module's docs told
    /// you to write `req_id = %id.0` on every call site by hand — which
    /// is both tedious and silently misses every event you did not write,
    /// the ORM's included.
    ///
    /// Asserted on captured output rather than on the extension, because
    /// the extension was always there. What was missing is the id
    /// reaching the *log*.
    #[test]
    fn a_handler_log_carries_the_request_id_without_asking() {
        let _serial = serialized();
        use tracing_subscriber::layer::SubscriberExt as _;

        // A plain `#[test]` driving its own runtime, not `#[tokio::test]`.
        //
        // `set_default` installs a thread-local subscriber, and holding
        // that across an `.await` in an async test proved racy: the
        // events reached the test's subscriber while the *span* did not,
        // so the captured lines had no span context maybe one run in six.
        // Driving the whole request inside `with_default` keeps one
        // subscriber current for span creation and every poll alike.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");

        let pool = rt
            .block_on(crate::sql::Pool::connect("sqlite::memory:"))
            .expect("sqlite");
        // A handler that logs and says nothing about request ids.
        let app = Cli::new()
            .api(Router::new().route(
                "/thing",
                axum::routing::get(|| async {
                    tracing::info!(target: "rustango::manage::assemble_app_tests", "handler ran");
                    "ok"
                }),
            ))
            .assemble_app(pool)
            .expect("app");

        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(buf.clone()),
        );

        let sent = "test-request-id-42";
        // Rebuild the interest cache before issuing the request.
        //
        // `tracing` caches, per callsite, whether any subscriber cares.
        // The sibling tests in this module issue requests too, and they
        // run with no subscriber at all — so whichever of them reaches
        // the `info_span!` in `tracing_layer` first gets it cached as
        // "nobody is interested", and this test then finds the span
        // silently absent. Alone it passes; with the module it failed
        // every time. A thread-local default does not invalidate that
        // cache on its own.
        tracing::callsite::rebuild_interest_cache();

        let response = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(
                app.oneshot(
                    Request::builder()
                        .uri("/thing")
                        .header("x-request-id", sent)
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
        })
        .expect("request");

        assert_eq!(response.status(), StatusCode::OK);
        // No trusted proxy, so the client's id is replaced.
        let served = response
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .expect("an id is served");
        assert_ne!(served, sent, "an untrusted inbound id was echoed");
        let sent = served;

        let out = buf.contents();
        assert!(
            out.contains("handler ran"),
            "the handler's event was not captured at all: {out}"
        );
        assert!(
            out.contains(sent),
            "the handler's event does not carry the request id. It is on the \
             request span, so every event under the span should show it without \
             the handler naming it:\n{out}"
        );
    }

    #[tokio::test]
    async fn with_health_mounts_both_endpoints() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let app = Cli::new().with_health().assemble_app(pool).expect("app");

        assert_eq!(
            status(&app, "/health").await,
            StatusCode::OK,
            "`with_health()` set its flag and /health still 404s — the old duplicated-router bug, \
             and it reaches every serving path because they all assemble here"
        );
        assert_eq!(status(&app, "/ready").await, StatusCode::OK);
    }

    /// `Cli::api` handlers get `Extension<sql::Pool>` on a Postgres pool; the
    /// sqlx `PgPool` is no longer injected beside it.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn api_handlers_get_the_pool_not_the_pg_pool() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect_lazy("postgres://u@127.0.0.1:1/none").expect("lazy");
        let api = Router::new()
            .route(
                "/pg",
                axum::routing::get(|_: axum::Extension<crate::sql::PgPool>| async { "ok" }),
            )
            .route(
                "/any",
                axum::routing::get(|_: axum::Extension<crate::sql::Pool>| async { "ok" }),
            );
        let app = Cli::new().api(api).assemble_app(pool).expect("app");
        assert_eq!(status(&app, "/pg").await, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(status(&app, "/any").await, StatusCode::OK);
    }

    /// The other direction. Without this, the test above would pass even
    /// if the endpoints were mounted unconditionally — which would make
    /// it evidence of nothing.
    #[tokio::test]
    async fn without_with_health_they_are_absent() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let app = Cli::new().assemble_app(pool).expect("app");

        assert_eq!(
            status(&app, "/health").await,
            StatusCode::NOT_FOUND,
            "health endpoints must be opt-in; mounting them always would make \
             the positive test above vacuous"
        );
    }

    /// The single-tenant server keeps its `[security]` outer
    /// layers: headers on, and a bad Host refused.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn assemble_app_applies_the_outer_layers() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut s = crate::config::Settings::default();
        s.security.allowed_hosts = vec!["example.com".into()];
        let app = Cli::new()
            .api(Router::new().route("/page", axum::routing::get(|| async { "page" })))
            .with_settings(&s)
            .assemble_app(pool)
            .expect("app");
        let send = |host: &str| {
            let req = Request::builder().uri("/page").header("host", host);
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        let ok = send("example.com").await.expect("request");
        assert_eq!(ok.status(), StatusCode::OK);
        assert!(ok.headers().contains_key("x-frame-options"));
        let bad = send("evil.example").await.expect("request");
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    /// A probe by pod IP over plain HTTP still reaches `/health` and
    /// `/ready`; other paths keep the Host check and the redirect.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn health_probes_skip_the_host_check_and_https_redirect() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut s = crate::config::Settings::default();
        s.security.allowed_hosts = vec!["example.com".into()];
        s.security.secure_ssl_redirect = Some(true);
        let app = Cli::new()
            .api(Router::new().route("/page", axum::routing::get(|| async { "page" })))
            .with_settings(&s)
            .with_health()
            .assemble_app(pool)
            .expect("app");
        let send = |host: &str, path: &str| {
            let req = Request::builder().uri(path).header("host", host);
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        for path in ["/health", "/ready"] {
            let r = send("10.0.0.5:8080", path).await.expect("request");
            assert_eq!(r.status(), StatusCode::OK, "{path}");
        }
        let r = send("10.0.0.5:8080", "/page").await.expect("request");
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = send("example.com", "/page").await.expect("request");
        assert_eq!(r.status(), StatusCode::MOVED_PERMANENTLY);
    }

    /// `[security] csrf_trusted_origins` reaches both CSRF mounts.
    #[cfg(all(feature = "config", feature = "csrf"))]
    #[tokio::test]
    async fn csrf_mount_trusts_the_settings_origins() {
        let _serial = serialized();
        let mut s = crate::config::Settings::default();
        s.security.csrf_trusted_origins = vec!["https://spa.example.com".into()];
        let explicit = Cli::new().with_csrf_config(crate::forms::csrf::CsrfConfig::default());
        for cli in [Cli::new().with_csrf(), explicit] {
            let pool = crate::sql::Pool::connect("sqlite::memory:")
                .await
                .expect("sqlite");
            let mut cli =
                cli.api(Router::new().route("/p", axum::routing::post(|| async { "ok" })));
            cli.settings_for_layers = Some(s.clone());
            let app = cli.assemble_app(pool).expect("app");
            let post = |origin: &str| {
                let req = Request::post("/p")
                    .header("host", "api.example.com")
                    .header("origin", origin)
                    .header("x-csrf-token", "tok")
                    .header("cookie", "rustango_csrf=tok");
                app.clone().oneshot(req.body(Body::empty()).unwrap())
            };
            let ok = post("https://spa.example.com").await.expect("request");
            assert_eq!(ok.status(), StatusCode::OK, "trusted origin refused");
            let bad = post("https://evil.example").await.expect("request");
            assert_eq!(bad.status(), StatusCode::FORBIDDEN);
        }
    }

    /// An app whose POSTs go to `/`, `/p`, every MCP endpoint and a
    /// cookie-auth page beside them, with `[mcp] prefix` set to `prefix`.
    #[cfg(all(feature = "config", feature = "csrf", feature = "mcp"))]
    async fn mcp_csrf_app(prefix: Option<&str>) -> Router {
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let ok = || axum::routing::post(|| async { "ok" });
        let mut api = Router::new().route("/p", ok()).route("/", ok());
        for path in ["/mcp", "/agents"] {
            for tail in ["", "/token", "/oauth/token", "/settings"] {
                api = api.route(&format!("{path}{tail}"), ok());
            }
        }
        api = api.route("/token", ok()).route("/oauth/token", ok());
        let mut cli = Cli::new().with_csrf().api(api);
        cli.settings_for_layers = prefix.map(|p| {
            let mut s = crate::config::Settings::default();
            s.mcp.prefix = Some(p.into());
            s
        });
        cli.assemble_app(pool).expect("app")
    }

    #[cfg(all(feature = "config", feature = "csrf", feature = "mcp"))]
    async fn post_status(app: &Router, path: &str) -> StatusCode {
        let req = Request::post(path).header("host", "localhost");
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .expect("request")
            .status()
    }

    /// MCP clients send no CSRF cookie: the MCP endpoints themselves are
    /// exempt, and nothing else under or beside the prefix is.
    #[cfg(all(feature = "config", feature = "csrf", feature = "mcp"))]
    #[tokio::test]
    async fn csrf_mount_exempts_only_the_mcp_endpoints() {
        let _serial = serialized();
        for (prefix, mcp) in [
            (None, "/mcp"),
            (Some("/agents"), "/agents"),
            (Some("/agents/"), "/agents"),
        ] {
            let app = mcp_csrf_app(prefix).await;
            for tail in ["", "/token", "/oauth/token"] {
                let path = format!("{mcp}{tail}");
                assert_eq!(post_status(&app, &path).await, StatusCode::OK, "{path}");
            }
            for path in ["/p", &format!("{mcp}/settings")] {
                let status = post_status(&app, path).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} lost its CSRF check");
            }
        }
    }

    /// `JwtAuth` clients send no CSRF token: a cookie-less Bearer or JSON
    /// call passes, but one with a session cookie or a form body is checked.
    #[cfg(all(feature = "csrf", feature = "tenancy"))]
    #[tokio::test]
    async fn csrf_mount_takes_cookieless_token_calls_to_jwt_auth() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let ok = || axum::routing::post(|| async { "ok" });
        let api = Router::new()
            .route("/api/auth/login", ok())
            .route("/api/auth/logout", ok())
            .route("/p", ok());
        let mut cli = Cli::new().with_csrf().api(api);
        let app = cli.assemble_app(pool).expect("app");
        async fn send(app: &Router, path: &str, headers: &[(&str, &str)]) -> StatusCode {
            let mut req = Request::post(path).header("host", "localhost");
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let body = Body::from(r#"{"username":"u","password":"p"}"#);
            app.clone()
                .oneshot(req.body(body).unwrap())
                .await
                .expect("request")
                .status()
        }
        let json = ("content-type", "application/json");
        let bearer = ("authorization", "Bearer abc");
        for (path, headers) in [
            ("/api/auth/login", &[json][..]),
            (
                "/api/auth/login",
                &[("content-type", "application/vnd.api+json")],
            ),
            ("/api/auth/logout", &[bearer]),
            // The layer's own cookie is no credential.
            ("/api/auth/login", &[json, ("cookie", "rustango_csrf=x")]),
        ] {
            let status = send(&app, path, headers).await;
            assert_eq!(status, StatusCode::OK, "{path} {headers:?}");
        }
        for (path, headers) in [
            // A cookie rides on it: the token check stays.
            (
                "/api/auth/login",
                &[json, ("cookie", "rustango_session=s")][..],
            ),
            (
                "/api/auth/logout",
                &[bearer, ("cookie", "rustango_csrf=x; sid=s")],
            ),
            // Shapes a page on another site can send without a preflight.
            (
                "/api/auth/login",
                &[
                    ("content-type", "application/x-www-form-urlencoded"),
                    ("origin", "https://evil.example"),
                ],
            ),
            ("/api/auth/login", &[("content-type", "text/plain")]),
            ("/api/auth/login", &[]),
            ("/api/auth/logout", &[("authorization", "Basic dTpw")]),
            // Not under the prefix.
            ("/p", &[json]),
        ] {
            let status = send(&app, path, headers).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} {headers:?}");
        }
    }

    /// The settings default and the no-settings default are one prefix.
    #[cfg(all(feature = "config", feature = "mcp"))]
    #[test]
    fn mcp_default_prefix_matches_the_settings_default() {
        let unset = crate::config::McpSettings::default();
        assert_eq!(unset.prefix(), crate::mcp::DEFAULT_PREFIX);
    }

    /// A root `[mcp] prefix` would exempt `/` and `/token`: exempt nothing.
    #[cfg(all(feature = "config", feature = "csrf", feature = "mcp"))]
    #[tokio::test]
    async fn csrf_mount_refuses_a_root_mcp_prefix() {
        let _serial = serialized();
        for prefix in ["/", ""] {
            let app = mcp_csrf_app(Some(prefix)).await;
            for path in ["/", "/token", "/oauth/token", "/p"] {
                let status = post_status(&app, path).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "prefix {prefix:?}: {path}");
            }
        }
    }

    /// A panic's 500 still carries CORS and the security headers.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn a_panic_500_carries_cors_and_security_headers() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut s = crate::config::Settings::default();
        s.security.cors_allowed_origins = vec!["https://app.example".into()];
        let app = Cli::new()
            .with_settings(&s)
            .api(Router::new().route(
                "/boom",
                axum::routing::get(|| async {
                    if std::hint::black_box(true) {
                        panic!("boom");
                    }
                    "unreachable"
                }),
            ))
            .assemble_app(pool)
            .expect("app");
        let req = Request::builder()
            .uri("/boom")
            .header("origin", "https://app.example")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.expect("request");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let h = resp.headers();
        assert_eq!(h["access-control-allow-origin"], "https://app.example");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert!(h.contains_key("x-frame-options"));
        // In the error format.
        assert_eq!(h["content-type"], "application/json");
    }

    /// `[security] csp` runs the nonce layer: the header's
    /// placeholder becomes the nonce a handler renders.
    #[cfg(all(feature = "config", feature = "admin"))]
    #[tokio::test]
    async fn security_csp_fills_the_nonce_a_page_renders() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut s = crate::config::Settings::default();
        s.security.csp = Some(format!(
            "script-src {}",
            crate::middleware::csp_nonce::CSP_NONCE_PLACEHOLDER
        ));
        let app = Cli::new()
            .with_settings(&s)
            .api(Router::new().route(
                "/page",
                axum::routing::get(|| async {
                    let n = crate::middleware::csp_nonce::current().unwrap_or_default();
                    axum::response::Html(format!(r#"<script nonce="{n}"></script>"#))
                }),
            ))
            .assemble_app(pool)
            .expect("app");
        let req = Request::builder().uri("/page").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.expect("request");
        crate::testkit::assert_strict_csp_page(resp, "/page").await;
    }
}

/// Shared by every test module here that installs a subscriber or sends
/// a request: `tracing`'s per-callsite interest cache is process-global.
#[cfg(all(test, feature = "sqlite", feature = "manage"))]
fn tracing_test_lock() -> &'static std::sync::Mutex<()> {
    static M: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(()))
}

/// The request id, span and access log reach a build without
/// `admin` (the `api` template's `manage` alone), not only the batteries ones.
#[cfg(all(test, feature = "sqlite", feature = "manage"))]
mod observability_without_admin_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    fn serialized() -> std::sync::MutexGuard<'static, ()> {
        super::tracing_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A plain `#[test]` on its own runtime, so one subscriber is current
    /// for the span and every poll (see `assemble_app_tests`).
    #[test]
    fn assembled_app_logs_the_request_with_its_id() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let _serial = serialized();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let pool = rt
            .block_on(crate::sql::Pool::connect("sqlite::memory:"))
            .expect("sqlite");
        let api = Router::new().route(
            "/x",
            axum::routing::get(|| async {
                tracing::info!(target: "rustango::manage::observability_without_admin_tests", "handler ran");
                "ok"
            }),
        );
        let app = Cli::new().api(api).assemble_app(pool).expect("app");
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(buf.clone()),
        );
        tracing::callsite::rebuild_interest_cache();
        let sent = "req-1514";
        let res = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(
                app.oneshot(
                    Request::builder()
                        .uri("/x")
                        .header("x-request-id", sent)
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
        })
        .expect("request");
        let sent = res
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .expect("no X-Request-Id on the assembled router: observability is gated off");
        let out = buf.contents();
        let handler_line = out.lines().find(|l| l.contains("handler ran"));
        assert!(
            handler_line.is_some_and(|l| l.contains(sent)),
            "the handler's event is not in the request span: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l.contains("rustango::access_log") && l.contains("/x")),
            "no access-log line: {out}"
        );
    }

    /// Behind a trusted proxy the per-IP limit and the access log
    /// key on the client; a forwarded header from any other peer is ignored.
    #[test]
    fn trusted_proxies_resolve_the_client_for_limits_and_the_log() {
        use crate::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt as _};
        use tracing_subscriber::layer::SubscriberExt as _;
        let _serial = serialized();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let pool = rt
            .block_on(crate::sql::Pool::connect("sqlite::memory:"))
            .expect("sqlite");
        let api = Router::new()
            .route("/x", axum::routing::get(|| async { "ok" }))
            .rate_limit(RateLimitLayer::per_ip(
                1,
                std::time::Duration::from_secs(60),
            ));
        let app = Cli::new()
            .with_trusted_proxies(["10.0.0.0/8"])
            .expect("valid CIDR")
            .api(api)
            .assemble_app(pool)
            .expect("app");
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(buf.clone()),
        );
        tracing::callsite::rebuild_interest_cache();
        let send = |peer: &str, xff: &str| {
            let mut req = Request::builder()
                .uri("/x")
                .header("x-forwarded-for", xff)
                .body(Body::empty())
                .unwrap();
            let addr: std::net::SocketAddr = format!("{peer}:4000").parse().unwrap();
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(addr));
            let res = rt.block_on(app.clone().oneshot(req)).expect("request");
            res.status().as_u16()
        };
        let statuses = tracing::subscriber::with_default(subscriber, || {
            [
                // Two clients behind one trusted proxy: one bucket each.
                send("10.0.0.5", "203.0.113.1"),
                send("10.0.0.5", "203.0.113.2"),
                send("10.0.0.5", "203.0.113.1"),
                // An untrusted peer's header is ignored: it keys on the peer.
                send("198.51.100.9", "203.0.113.3"),
                send("198.51.100.9", "203.0.113.4"),
            ]
        });
        assert_eq!(statuses, [200, 200, 429, 200, 429]);
        let out = buf.contents();
        let logged = |ip: &str| {
            out.lines()
                .any(|l| l.contains("rustango::access_log") && l.contains(ip))
        };
        assert!(logged("203.0.113.1"), "client IP not logged: {out}");
        assert!(logged("198.51.100.9"), "untrusted peer not logged: {out}");
        assert!(!logged("203.0.113.3"), "spoofed header logged: {out}");
    }

    /// A failing `try_nest_with` builder is an error the caller reports, not a panic.
    #[tokio::test]
    async fn a_failing_nested_router_is_an_error() {
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let err = Cli::new()
            .try_nest_with("/admin", |_| Err::<Router, _>("no session key"))
            .assemble_app(pool.clone())
            .expect_err("the builder failed");
        assert_eq!(err.to_string(), "no session key");
        let mut cli = Cli::new().try_nest_with("/x", |_| Err::<Router, _>("nope"));
        assert!(cli.build_nested(&pool).is_err());
    }

    /// `check --deploy` sees an ungated admin mounted by `nest_with`.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn check_builds_the_nested_admin() {
        let _serial = serialized();
        let _g = crate::admin::ungated_flag_lock().lock().await;
        crate::admin::reset_ungated_admin_built();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        Cli::new()
            .nest_with("/admin", |p| crate::admin::router(p))
            .build_nested(&pool)
            .expect("build");
        let flagged = crate::admin::ungated_admin_built();
        crate::admin::reset_ungated_admin_built();
        assert!(flagged, "the nested admin was never built for the audit");
    }

    /// `.with_welcome()` / `.with_health()` mount on a manage-only build.
    #[tokio::test]
    async fn welcome_and_health_mount_without_admin() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let app = Cli::new()
            .with_welcome()
            .with_health()
            .assemble_app(pool)
            .expect("app");
        for path in ["/", "/health"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .expect("request");
            assert_eq!(
                res.status(),
                axum::http::StatusCode::OK,
                "{path} not mounted"
            );
        }
    }

    /// A typo in the serve runtime stops the boot before it opens a database.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_unknown_serve_runtime_is_refused_before_the_database() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("app.db");
        let mut env = crate::error::test_env::lock();
        env.set("DATABASE_URL", format!("sqlite:{}?mode=rwc", db.display()));
        env.set("RUSTANGO_SERVE_RUNTIME", "percore");
        let err = Cli::new()
            .bind("not-an-address")
            .serve(Role::Server)
            .await
            .expect_err("a typo must not serve");
        assert!(err.to_string().contains("RUSTANGO_SERVE_RUNTIME"), "{err}");
        assert!(!db.exists(), "the database was opened first");
    }

    /// A root `nest_with` (`[admin] url_prefix = "/"`) is a boot error, not an axum panic.
    #[tokio::test]
    async fn nest_with_at_the_root_is_refused() {
        let _serial = serialized();
        for path in ["", "/"] {
            let err = Cli::new()
                .nest_with(path, |_| Router::new())
                .serve(Role::Server)
                .await
                .expect_err("a root nest must not serve");
            assert!(
                err.to_string().contains("cannot mount at the root"),
                "{err}"
            );
        }
    }

    /// Tenant job workers on a single-database app would never start: refused.
    #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
    #[tokio::test]
    async fn tenant_jobs_without_tenancy_is_refused() {
        let _serial = serialized();
        let err = Cli::new()
            .tenant_jobs(crate::jobs::TenantJobs::new())
            .serve(Role::Server)
            .await
            .expect_err("tenant jobs without tenancy must not serve");
        assert!(err.to_string().contains("needs .tenancy()"), "{err}");
    }

    /// Without tenancy there are no tenant pools to hand over: refused.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn tenant_tasks_without_tenancy_is_refused() {
        let _serial = serialized();
        let err = Cli::new()
            .tenant_tasks(|_| async { Ok(()) })
            .serve(Role::Server)
            .await
            .expect_err("tenant tasks without tenancy must not serve");
        assert!(err.to_string().contains("needs .tenancy()"), "{err}");
    }

    /// `nest_with` builds its router from the serving pool, at assembly.
    #[tokio::test]
    async fn nest_with_builds_from_the_serving_pool() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let app = Cli::new()
            .nest_with("/n", |p: crate::sql::Pool| {
                let name = p.dialect().name();
                Router::new().route("/x", axum::routing::get(move || async move { name }))
            })
            .assemble_app(pool)
            .expect("app");
        let res = app
            .oneshot(Request::builder().uri("/n/x").body(Body::empty()).unwrap())
            .await
            .expect("request");
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"sqlite");
    }

    /// `/admin/` redirects to the mount, keeping the query; `/admin` serves.
    #[tokio::test]
    async fn a_nested_mount_redirects_its_trailing_slash() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let app = Cli::new()
            .nest_with("/admin", |_| {
                Router::new().route("/", axum::routing::get(|| async { "home" }))
            })
            .assemble_app(pool)
            .expect("app");
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/?q=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("request");
        assert_eq!(res.status(), axum::http::StatusCode::PERMANENT_REDIRECT);
        assert_eq!(res.headers()[axum::http::header::LOCATION], "/admin?q=1");
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("request");
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"home");
    }

    /// The tenancy boot hooks see the registry the boot fleet migrated:
    /// on a fresh registry they never run against missing tables.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn tenancy_boot_hooks_run_after_the_fleet() {
        static SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn marks(pool: &crate::sql::Pool) -> SeedFut<'_> {
            Box::pin(async move {
                crate::sql::raw_query_pool::<(i64,)>(
                    "SELECT COUNT(*) FROM reg_marks",
                    Vec::new(),
                    pool,
                )
                .await?;
                SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        }
        let tmp = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite:{}?mode=rwc",
            tmp.path().join("registry.db").display()
        );
        let registry = crate::sql::SqlitePool::connect(&url).await.unwrap();
        let root = tmp.path().join("project");
        let dir = root.join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let reg = serde_json::json!({"engine": 2, "format": 1, "id": "0001_marks",
            "app": "project", "parents": [], "target": "registry", "operations": [
            {"op": "create_table", "v": 1, "table": {"name": "reg_marks", "scope": "registry",
             "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
        std::fs::write(dir.join("0001_marks.json"), reg.to_string()).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let b = crate::server::Builder::from_pool(registry, url, "localhost").with_health();
        let addr = format!("127.0.0.1:{port}");
        let seed: SeedFn = Box::new(marks);
        let fleet = Some((
            root,
            crate::tenancy::migrate_v2::FleetOptions::default(),
            crate::server::FleetBoot::Migrate,
        ));
        let server = serve_tenancy(b, &addr, fleet, ServeOptions::default(), (Some(seed), None));
        let ready = async {
            for _ in 0..200 {
                if let Ok(mut s) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let req = "GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
                    if s.write_all(req.as_bytes()).await.is_ok() {
                        let mut buf = Vec::new();
                        let _ = s.read_to_end(&mut buf).await;
                        if String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200") {
                            return;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("/ready never opened");
        };
        tokio::select! {
            r = server => panic!("the server ended: {:?}", r.err().map(|e| e.to_string())),
            () = ready => {}
        }
        assert!(SEEN.load(std::sync::atomic::Ordering::SeqCst));
    }
}

#[cfg(all(
    test,
    feature = "sqlite",
    feature = "manage",
    any(feature = "email", feature = "admin", feature = "jobs")
))]
mod app_services_tests {
    // Unused when only the `admin` test is compiled in.
    #[allow(unused_imports)]
    use super::*;

    /// The prod tier refuses a mailer that keeps mail in the process,
    /// given in code or by `[mail] backend`; a sending one boots.
    #[cfg(all(feature = "email", feature = "config"))]
    #[test]
    fn prod_refuses_a_mailer_that_keeps_mail_in_the_process() {
        use crate::email::{ConsoleMailer, FileMailer};
        let prod = crate::env::Tier::new("prod");
        let err = Cli::new()
            .mailer(std::sync::Arc::new(ConsoleMailer))
            .app_services(&prod)
            .err()
            .expect("a console mailer must not boot on prod");
        assert!(err.to_string().contains("mailer keeps mail"), "{err}");
        let mut s = crate::config::Settings::default();
        s.mail.backend = Some("memory".into());
        assert!(Cli::new().with_settings(&s).app_services(&prod).is_err());
        let sends = Cli::new()
            .mailer(std::sync::Arc::new(FileMailer::new("unused")))
            .app_services(&prod)
            .expect("a file mailer boots");
        assert!(sends.is_some());
        // No mailer and no queue: nothing to start.
        assert!(Cli::new().app_services(&prod).unwrap().is_none());
    }

    /// `[mail] allow_recipients` limits the mailer given in code and the
    /// one from the settings; a bad entry stops the boot.
    #[cfg(all(feature = "email", feature = "config"))]
    #[tokio::test]
    async fn the_recipient_allow_list_limits_every_mailer() {
        use crate::email::{Email, InMemoryMailer, MailError};
        let tier = crate::env::Tier::new("dev");
        let mut s = crate::config::Settings::default();
        s.mail.allow_recipients = Some(vec!["*@example.com".into()]);
        let memory = std::sync::Arc::new(InMemoryMailer::new());
        let given = Cli::new().with_settings(&s).mailer(memory.clone());
        s.mail.backend = Some("null".into());
        for mut cli in [given, Cli::new().with_settings(&s)] {
            let m = cli.resolve_mailer(&tier).unwrap().expect("a mailer");
            let mail = |to: &str| Email::new().to(to).subject("s").body("b");
            m.send(&mail("a@example.com")).await.unwrap();
            let e = m.send(&mail("a@live.test")).await.unwrap_err();
            assert!(matches!(e, MailError::RecipientNotAllowed(_)), "{e}");
        }
        assert_eq!(memory.count(), 1);
        s.mail.allow_recipients = Some(vec!["example.com".into()]);
        let mut bad = Cli::new().with_settings(&s).mailer(memory);
        let e = bad.resolve_mailer(&tier).err().expect("a bad entry");
        assert!(e.to_string().contains("`example.com`"), "{e}");
    }

    /// A per-process lockout stops a prod boot that mounts a login route, and
    /// only that one, before anything migrates.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn prod_refuses_a_per_process_lockout_when_a_login_is_mounted() {
        let mut env = crate::error::test_env::lock();
        env.set("RUSTANGO_ENV", "prod");
        let prod = crate::env::Tier::current();
        assert!(crate::auth::account_lockout::require_shared_if_mounted(&prod).is_ok());
        crate::auth::account_lockout::mark_login_mounted();
        let err = crate::auth::account_lockout::require_shared_if_mounted(&prod)
            .expect_err("a per-process lockout must not boot on prod");
        assert!(err.to_string().contains("account lockout"), "{err}");
        env.set("RUSTANGO_ENV", "dev");
        let dev = crate::env::Tier::current();
        assert!(crate::auth::account_lockout::require_shared_if_mounted(&dev).is_ok());
    }

    /// `Cli::jobs` under `Cli::tenancy` is refused, with a typed error.
    #[cfg(all(feature = "tenancy", feature = "jobs"))]
    #[tokio::test]
    async fn jobs_under_tenancy_is_refused() {
        for role in [Role::Server, Role::Workers] {
            let err = Cli::new()
                .tenancy()
                .jobs(|_| async { Ok(crate::jobs::InMemoryJobQueue::new()) })
                .serve(role)
                .await
                .expect_err("a queue in the registry must not start");
            assert!(
                err.downcast_ref::<crate::manage::workers::JobsUnderTenancy>()
                    .is_some(),
                "{err}"
            );
        }
    }

    /// The queue gets the one mailer the handlers get, its dispatch runs,
    /// and stopping the services shuts it down.
    #[cfg(all(feature = "jobs", feature = "email"))]
    #[tokio::test]
    async fn one_mailer_reaches_the_queue_and_the_handlers() {
        use crate::email::{BoxedMailer, Email, InMemoryMailer};
        #[allow(unused_imports)]
        use crate::jobs::{InMemoryJobQueue, Job, JobError, JobQueue, JobRegistry, JobSink};
        use axum::{body::Body, http::Request, Extension};
        use std::sync::{Arc, Mutex};
        use tower::ServiceExt as _;

        #[derive(serde::Serialize, serde::Deserialize)]
        struct Hello;
        impl Job for Hello {
            const NAME: &'static str = "cli_test:hello";
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }

        let memory = Arc::new(InMemoryMailer::new());
        let mailer: BoxedMailer = memory.clone();
        let seen: Arc<Mutex<Option<BoxedMailer>>> = Arc::default();
        let seen_in = Arc::clone(&seen);
        let services = Cli::new()
            .mailer(mailer.clone())
            .jobs(move |init| async move {
                let m = init.mailer().cloned().expect("the queue gets the mailer");
                *seen_in.lock().unwrap() = Some(m.clone());
                let q = InMemoryJobQueue::new();
                q.register_with(move |_: Hello, _| {
                    let m = m.clone();
                    async move {
                        Email::new()
                            .to("ada@example.com")
                            .subject("hi")
                            .body("b")
                            .send(&*m)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))
                    }
                })
                .await;
                Ok(q)
            })
            .app_services(&crate::env::Tier::new("dev"))
            .unwrap()
            .expect("a queue and a mailer");
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let mut running = services.start(pool).await.unwrap();
        let app = running.layer(Router::new().route(
            "/send",
            axum::routing::get(
                |Extension(q): Extension<Arc<InMemoryJobQueue>>,
                 Extension(m): Extension<BoxedMailer>| async move {
                    q.dispatch(&Hello).await.unwrap();
                    m.is_process_local().to_string()
                },
            ),
        ));
        let res = app
            .oneshot(Request::builder().uri("/send").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let given = seen.lock().unwrap().clone().unwrap();
        assert!(Arc::ptr_eq(&given, &mailer), "one mailer per process");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while memory.sent().is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(memory.sent().len(), 1, "the dispatch ran with the mailer");
        running.stop().await;
    }
}

/// Every framework error path through the single-tenant router, in each
/// built-in format; the app's own responses untouched.
#[cfg(all(test, feature = "sqlite", feature = "manage", feature = "config"))]
mod error_format_tests {
    use super::*;
    use crate::http::error_format::ErrorFormat;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::response::Response;
    use tower::ServiceExt as _;

    fn serialized() -> std::sync::MutexGuard<'static, ()> {
        super::tracing_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn routes() -> Router {
        use crate::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt as _};
        let limited = Router::new()
            .route("/limited", axum::routing::get(|| async { "ok" }))
            .rate_limit(RateLimitLayer::global(
                1,
                std::time::Duration::from_secs(60),
            ));
        Router::new()
            .route("/posts/{id}", axum::routing::get(|| async { "post" }))
            .route(
                "/own",
                axum::routing::get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/own400",
                axum::routing::get(|| async { (StatusCode::BAD_REQUEST, "mine") }),
            )
            .route(
                "/boom",
                axum::routing::get(|| async {
                    panic!("secret cause");
                    #[allow(unreachable_code)]
                    "never"
                }),
            )
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    "late"
                }),
            )
            .route("/upload", axum::routing::post(|| async { "ok" }))
            .route(
                "/invalid",
                axum::routing::get(|| async {
                    crate::http::api_errors::ApiError::validation("title is empty")
                        .with_field("title")
                }),
            )
            .merge(limited)
            .merge(typed())
    }

    #[cfg(any(feature = "admin", feature = "template_views"))]
    fn typed() -> Router {
        Router::new().route(
            "/typed",
            axum::routing::post(
                |crate::http::Json(v): crate::http::Json<serde_json::Value>| async move {
                    v.to_string()
                },
            ),
        )
    }

    #[cfg(not(any(feature = "admin", feature = "template_views")))]
    fn typed() -> Router {
        Router::new()
    }

    fn settings(format: Option<&str>) -> crate::config::Settings {
        let mut s = crate::config::Settings::default();
        s.server.request_timeout_secs = Some(1);
        s.server.max_body_bytes = Some(16);
        s.errors.format = format.map(str::to_owned);
        s
    }

    async fn app(cli: Cli, format: Option<&str>) -> Router {
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut cli = cli.api(routes());
        cli.settings_for_layers = Some(settings(format));
        cli.assemble_app(pool).expect("app")
    }

    /// `[server] compression_level` compresses the app's routes; unset does not.
    #[cfg(feature = "compression")]
    #[tokio::test]
    async fn the_compression_level_setting_compresses_answers() {
        let sizes =
            futures_util::future::join_all([None, Some(1), Some(9)].map(|level| async move {
                let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
                let long = (0..300)
                    .map(|n| {
                        format!(
                            "{{\"id\":{n},\"name\":\"item {}\",\"active\":true}},",
                            n * n
                        )
                    })
                    .collect::<String>();
                let mut cli = Cli::new()
                    .api(Router::new().route("/long", axum::routing::get(|| async { long })));
                let mut s = crate::config::Settings::default();
                s.server.compression_level = level;
                cli.settings_for_layers = Some(s);
                let app = cli.assemble_app(pool).unwrap();
                let req = axum::http::Request::get("/long").header("accept-encoding", "gzip");
                let res = send(&app, req, Body::empty()).await;
                let gzip = res.headers().contains_key("content-encoding");
                assert_eq!(gzip, level.is_some());
                let body = axum::body::to_bytes(res.into_body(), 1 << 20)
                    .await
                    .unwrap();
                body.len()
            }))
            .await;
        assert!(sizes[0] > sizes[1] && sizes[1] > sizes[2], "{sizes:?}");
    }

    async fn send(app: &Router, req: axum::http::request::Builder, body: Body) -> Response {
        app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
    }

    async fn body_of(res: Response) -> (StatusCode, axum::http::HeaderMap, String) {
        let (parts, body) = res.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    /// `(status, path, request)` for each framework error path.
    fn cases() -> Vec<(u16, &'static str, axum::http::request::Builder, Body)> {
        #[allow(unused_mut)]
        let mut cases = vec![
            (
                404,
                "/nope",
                Request::get("/nope?token=s3cret"),
                Body::empty(),
            ),
            (405, "/posts/1", Request::delete("/posts/1"), Body::empty()),
            (500, "/boom", Request::get("/boom"), Body::empty()),
            (504, "/slow", Request::get("/slow"), Body::empty()),
            (
                413,
                "/upload",
                Request::post("/upload").header(header::CONTENT_LENGTH, "64"),
                Body::from(vec![b'x'; 64]),
            ),
            (422, "/invalid", Request::get("/invalid"), Body::empty()),
        ];
        // A rejected body through the public extractor.
        #[cfg(any(feature = "admin", feature = "template_views"))]
        cases.push((
            415,
            "/typed",
            Request::post("/typed").header(header::CONTENT_TYPE, "text/plain"),
            Body::from("{}"),
        ));
        cases
    }

    #[tokio::test]
    async fn rustango_format_covers_every_path() {
        let _serial = serialized();
        let app = app(Cli::new(), None).await;
        // The 413 and the 422 are this JSON already, renderer or not.
        let cases = cases().into_iter().filter(|c| ![413, 422].contains(&c.0));
        for (status, _, req, body) in cases {
            let (got, headers, text) = body_of(send(&app, req, body).await).await;
            assert_eq!(got.as_u16(), status, "{text}");
            assert_eq!(
                headers[header::CONTENT_TYPE],
                "application/json",
                "{status}"
            );
            let v: serde_json::Value = serde_json::from_str(&text).expect("json");
            assert_eq!(v["status"], status, "{text}");
            assert!(v["error"].is_string(), "{text}");
        }
    }

    #[tokio::test]
    async fn problem_format_covers_every_path() {
        let _serial = serialized();
        let app = app(Cli::new(), Some("problem")).await;
        for (status, path, req, body) in cases() {
            let (got, headers, text) = body_of(send(&app, req, body).await).await;
            assert_eq!(got.as_u16(), status, "{text}");
            assert_eq!(
                headers[header::CONTENT_TYPE],
                "application/problem+json",
                "{status}"
            );
            let v: serde_json::Value = serde_json::from_str(&text).expect("json");
            assert_eq!(v["type"], "about:blank", "{text}");
            assert_eq!(v["status"], status, "{text}");
            assert_eq!(v["instance"], path, "{text}");
            assert!(!text.contains("s3cret"), "query echoed: {text}");
            if status == 405 {
                assert!(headers[header::ALLOW].to_str().unwrap().contains("GET"));
            }
            if status >= 500 {
                assert!(!text.contains("secret cause"), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn the_rate_limit_429_keeps_retry_after() {
        let _serial = serialized();
        let app = app(Cli::new(), Some("problem")).await;
        assert_eq!(
            send(&app, Request::get("/limited"), Body::empty())
                .await
                .status(),
            StatusCode::OK
        );
        let (status, headers, text) =
            body_of(send(&app, Request::get("/limited"), Body::empty()).await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key(header::RETRY_AFTER));
        assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
        assert!(text.contains("retry_after"), "{text}");
    }

    #[tokio::test]
    async fn the_rustango_429_keeps_retry_after() {
        let _serial = serialized();
        let app = app(Cli::new(), None).await;
        let _ = send(&app, Request::get("/limited"), Body::empty()).await;
        let (status, headers, text) =
            body_of(send(&app, Request::get("/limited"), Body::empty()).await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key(header::RETRY_AFTER));
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let v: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            (v["error"].as_str(), v["status"].as_u64()),
            (Some("rate_limited"), Some(429))
        );
    }

    #[tokio::test]
    async fn the_apps_own_responses_pass_through() {
        let _serial = serialized();
        let app = app(Cli::new(), Some("problem")).await;
        let (status, headers, text) =
            body_of(send(&app, Request::get("/own"), Body::empty()).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(headers.get(header::CONTENT_TYPE).is_none());
        assert!(text.is_empty());
        let (status, _, text) =
            body_of(send(&app, Request::get("/own400"), Body::empty()).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(text, "mine");
    }

    #[tokio::test]
    async fn code_wins_over_the_setting_and_a_bad_setting_refuses() {
        let _serial = serialized();
        let app = app(
            Cli::new().error_format(ErrorFormat::Rustango),
            Some("problem"),
        )
        .await;
        let res = send(&app, Request::get("/nope"), Body::empty()).await;
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");

        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut cli = Cli::new();
        cli.settings_for_layers = Some(settings(Some("xml")));
        let err = cli.assemble_app(pool).err().expect("refused");
        assert!(err.to_string().contains("xml"), "{err}");
    }

    #[cfg(feature = "csrf")]
    #[tokio::test]
    async fn the_csrf_403_is_rendered() {
        let _serial = serialized();
        let app = app(Cli::new().with_csrf(), Some("problem")).await;
        let (status, headers, text) = body_of(
            send(
                &app,
                Request::post("/upload").header("host", "api.example.com"),
                Body::empty(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
        assert!(text.contains("csrf_failed"), "{text}");
    }

    /// Pages for page loads need no settings; `[errors] enabled = false` and
    /// `error_pages(None)` turn them off, and the code wins over the settings.
    #[cfg(feature = "template_views")]
    #[tokio::test]
    async fn error_pages_are_on_by_default_for_page_loads() {
        use crate::http::error_pages::ErrorPagesLayer;
        let _serial = serialized();
        let enabled = |on: Option<bool>| {
            let mut s = settings(None);
            s.errors.enabled = on;
            Some(s)
        };
        let cases = [
            ("no settings", Cli::new(), None, true),
            ("unset", Cli::new(), enabled(None), true),
            ("true", Cli::new(), enabled(Some(true)), true),
            ("false", Cli::new(), enabled(Some(false)), false),
            ("off in code", Cli::new().error_pages(None), None, false),
            (
                "code wins",
                Cli::new().error_pages(ErrorPagesLayer::new()),
                enabled(Some(false)),
                true,
            ),
        ];
        for (name, cli, settings, page) in cases {
            let pool = crate::sql::Pool::connect("sqlite::memory:")
                .await
                .expect("sqlite");
            let mut cli = cli.api(routes());
            cli.settings_for_layers = settings;
            let app = cli.assemble_app(pool).expect("app");
            for (accept, want) in [("text/html", page), ("application/json", false)] {
                let req = Request::get("/nope").header(header::ACCEPT, accept);
                let (status, _, text) = body_of(send(&app, req, Body::empty()).await).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{name}");
                assert_eq!(text.contains("<!doctype html>"), want, "{name}: {text}");
            }
        }
    }

    /// With error pages on, a browser still gets the page; an API client
    /// gets the format, with the page layer's `Vary`.
    #[cfg(feature = "template_views")]
    #[tokio::test]
    async fn browsers_keep_the_page_and_vary_is_kept() {
        let _serial = serialized();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let mut s = settings(Some("problem"));
        s.errors.enabled = Some(true);
        let mut cli = Cli::new().api(routes());
        cli.settings_for_layers = Some(s);
        let app = cli.assemble_app(pool).expect("app");
        for path in ["/nope", "/boom"] {
            let (_, headers, text) = body_of(
                send(
                    &app,
                    Request::get(path).header(header::ACCEPT, "text/html"),
                    Body::empty(),
                )
                .await,
            )
            .await;
            assert!(
                headers[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html"),
                "{path}"
            );
            assert!(text.contains("<html"), "{path}");
        }
        let res = send(
            &app,
            Request::get("/nope").header(header::ACCEPT, "application/json"),
            Body::empty(),
        )
        .await;
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let vary: Vec<_> = res
            .headers()
            .get_all(header::VARY)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        assert!(vary.iter().any(|v| v.contains("Accept")), "{vary:?}");
    }
}
