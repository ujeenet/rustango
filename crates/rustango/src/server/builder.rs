//! `rustango::server::Builder` — the runserver assembly.

use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use axum::{Extension, Router};
use tower::ServiceExt as _;

use crate::server::shutdown::BuiltRouter;
use crate::tenancy::extractors::TenantContext;
use crate::tenancy::{
    admin::TenantAdminBuilder, operator_console, ChainResolver, HeaderResolver, ListenerPort,
    TenantDb, TenantPools,
};

/// Stateless API router that the user supplies. The Builder injects
/// `Extension<Arc<TenantContext>>` at serve time so [`crate::tenancy::extractors::Tenant`]
/// works inside every handler.
pub type ApiRouter = Router<()>;

/// What every tenancy app's `main` builds before serving.
///
/// Generic over the backend; `Builder::from_env()` infers it from the URL's pool.
/// Every internal handle (`registry`, `pools`) is per-backend;
/// sqlite + mysql tenancy apps get the same bundled operator-console +
/// tenant-admin shape by constructing via [`Builder::from_pool`].
pub struct Builder<DB: TenantDb> {
    apex: String,
    /// The apex `run-server --apex` gave; console-created tenants default under it.
    apex_flag: Option<String>,
    registry_url: String,
    pools: Arc<TenantPools<DB>>,
    registry: crate::sql::DbPool<DB>,
    /// `[migrate] database_url`'s registry and URL: the boot fleet migrates
    /// and waits through it; the app keeps `registry`.
    migrator: Option<(crate::sql::DbPool<DB>, String)>,
    pub(crate) show_only: Vec<String>,
    pub(crate) read_only: Vec<String>,
    admin_console_access: crate::tenancy::admin::ConsoleAccess,
    admin_title: Option<String>,
    pub(crate) admin_subtitle: Option<String>,
    api: Option<ApiRouter>,
    admin_actions: Vec<PendingAction>,
    /// Bootstrap initializer used by [`Builder::migrate`]. Defaults
    /// to [`crate::tenancy::init_tenancy`]; swapped via
    /// [`Builder::user_model`] for a custom
    /// [`crate::tenancy::TenantUserModel`].
    init_tenancy_fn: crate::tenancy::manage::InitTenancyFn,
    /// Configurable URL prefixes (login, admin,
    /// audit, static, brand) + session TTLs. Defaults to
    /// `RouteConfig::default()` (legacy `__`-prefixed paths).
    routes: crate::tenancy::RouteConfig,
    /// When `true`, the served Router gets `/health` + `/ready`
    /// endpoints merged in (using the registry pool for the
    /// `/ready` `SELECT 1` probe). Set via [`Builder::with_health`]
    /// so projects with custom health JSON can opt out.
    health_endpoints: bool,
    /// Migrations directory to hand a provisioner, set by
    /// [`Builder::with_tenant_provisioning`]. `None` means the
    /// operator console cannot create tenants — see that method for
    /// why this is opt-in rather than on by default.
    provisioning_dir: Option<std::path::PathBuf>,
    /// Mails a new tenant's first admin their set-password link.
    #[cfg(feature = "email")]
    first_admin_mail: Option<(crate::email::BoxedMailer, String)>,
    /// How long `serve` lets open connections finish after SIGTERM.
    pub(crate) drain_timeout: std::time::Duration,
    /// How the boot fleet run goes: `[migrate]` rollout settings (8.3).
    pub(crate) fleet: crate::tenancy::migrate_v2::FleetOptions,
    /// A `running` run silent this long is closed at boot.
    stale_run_after: std::time::Duration,
    /// [`Self::tenant_jobs`]: started after boot, stopped after the drain.
    #[cfg(feature = "jobs-postgres")]
    tenant_jobs: Option<crate::jobs::TenantJobs>,
    /// `Cli::tenant_tasks`: started last, once the workers run.
    #[cfg(feature = "manage")]
    tenant_tasks: Option<TenantTasksFn>,
    /// `Cli::jobs` and `Cli::mailer`: started on the registry after boot.
    #[cfg(feature = "manage")]
    app_services: Option<crate::manage::app_services::AppServices>,
    /// Mounts registered via [`Builder::with_static_files`].
    /// Nested at `serve` time as `Router::nest(prefix, static_router(files))`
    /// before the admin fallback so they take precedence over the
    /// admin's catch-all.
    static_dirs: Vec<(String, crate::http::static_files::StaticFiles)>,
    /// Whether to mount request observability at all, set by
    /// [`Builder::observability`].
    ///
    /// It has to be applied here rather than by the caller. `Cli` used
    /// to layer its api router before handing it over, but this builder
    /// then merges the tenant admin into that router and dispatches the
    /// operator console on a sibling branch — and axum's own rule is
    /// that "routes added after `layer` is called will not have the
    /// middleware added". So the entire tenant-admin surface and the
    /// whole operator console served with no access log and no request
    /// span, on the multi-tenant path.
    ///
    /// Separate from `access_log` on purpose: `[logging] access_log =
    /// false` turns off the log, not the trace context.
    observability: bool,
    /// The access-log layer, when request logging is on. `None` with
    /// `observability == true` means "span and request id, no log line".
    access_log: Option<crate::middleware::access_log::AccessLogLayer>,
    /// The request-id layer `observability` mounts; `None` = the default.
    request_id: Option<crate::middleware::request_id::RequestIdLayer>,
    /// Query params the span redacts, when the caller has named them.
    ///
    /// `None` means **derive from `access_log`**, which is what the
    /// span did before `span_redact` existed. Holding an `Option`
    /// rather than a list is what keeps the two in step: a default of
    /// `default_redact_params()` would silently drop a configured list
    /// whenever `observability()` was called without this setter,
    /// the same silent drop, now with the access log *on*.
    span_redact: Option<Vec<String>>,
    /// Path templates the span redacts; `None` derives them from
    /// `access_log` as `span_redact` does.
    span_redact_paths: Option<Vec<String>>,
    /// Applied to the outermost router, so the tenant login, tenant
    /// admin and operator console carry them too.
    #[cfg(feature = "admin")]
    security_headers: Option<crate::middleware::security_headers::SecurityHeadersLayer>,
    /// Same reason: the Host allowlist and HTTPS redirect must see the
    /// tenant and console routes too.
    #[cfg(feature = "admin")]
    allowed_hosts: Option<crate::middleware::host_validation::AllowedHostsLayer>,
    #[cfg(feature = "admin")]
    ssl_redirect: Option<crate::middleware::ssl_redirect::SslRedirectLayer>,
    /// The api router's own cap, also put on the tenant admin and the
    /// operator console, which it never covered.
    #[cfg(feature = "_http_layers")]
    body_limit: Option<crate::middleware::body_limit::BodyLimitLayer>,
    #[cfg(feature = "_http_layers")]
    pub(crate) request_timeout: Option<crate::middleware::request_timeout::RequestTimeoutLayer>,
    /// Outermost, so the access log and every throttle see its
    /// `TrustedRealIp`.
    #[cfg(feature = "_http_layers")]
    real_ip: Option<crate::middleware::real_ip::RealIpLayer>,
    /// Opt-in `X-Org`-style fallback after the host resolvers.
    header_resolver: Option<HeaderResolver>,
    /// Serves requests that resolve no tenant; `None` routes them as before.
    unresolved: Option<ApiRouter>,
    /// Tenant logos and favicons; `None` is the per-pod local default.
    brand_storage: Option<crate::storage::BoxedStorage>,
    /// Wraps both Host branches, inside the security headers.
    #[cfg(feature = "template_views")]
    error_pages: Option<crate::http::error_pages::ErrorPagesLayer>,
    /// Body format of framework errors, rendered outermost.
    error_format: crate::http::error_format::ErrorFormat,
    /// Wraps the app's own routes in one transaction per write request.
    atomic_requests: Option<crate::middleware::atomic_request::AtomicRequests>,
    /// Framework auth routes merged with `api`, outside `atomic_requests`.
    auth_routes: Option<ApiRouter>,
    _phantom: PhantomData<DB>,
}

struct PendingAction {
    table: &'static str,
    name: &'static str,
    perm: crate::admin::ActionPerm,
    handler: crate::admin::ActionFn,
}

#[cfg(feature = "postgres")]
impl Builder<sqlx::Postgres> {
    /// Connect with the `DB_*` vars (or `DATABASE_URL`), build [`TenantPools`], read
    /// `RUSTANGO_APEX_DOMAIN`, else `[tenancy] apex_domain` if
    /// `Cli::with_settings` already ran in this process. Tracing init is
    /// left to the caller — one `tracing_subscriber::fmt().init()` away.
    ///
    /// PG-only: uses `PgPool::connect`. For sqlite / mysql tenancy apps, use
    /// [`Builder::from_pool`] with the right `rustango::sql::DbPool<DB>` instead.
    ///
    /// # Errors
    /// The [`crate::env::EnvError`] when the database vars are unset or
    /// invalid, an unknown `RUSTANGO_SERVE_RUNTIME`, or the connection failure.
    pub async fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        // `migrate` and the seed may run before `serve` reads it.
        crate::server::shutdown::ServeRuntime::default().or_env()?;
        let apex = crate::tenancy::server::apex_domain();
        let registry_url = crate::env::database_url_from_env()?;
        let registry = sqlx::Postgres::connect_registry(&registry_url).await?;
        Ok(Self::from_pool(registry, registry_url, apex))
    }
}

impl<DB: TenantDb> Builder<DB> {
    /// Construct a Builder from an already-built `rustango::sql::DbPool<DB>` and
    /// the registry URL string. Use this when you've configured the
    /// pool yourself (custom `PoolOptions`, after-connect hooks, etc.)
    /// or when you need a non-default backend (sqlite / mysql).
    ///
    /// `apex` is the apex domain for host-based dispatch; override
    /// via env-aware `Builder::from_env()` on PG, or wire your own
    /// value here.
    pub fn from_pool(
        registry: crate::sql::DbPool<DB>,
        registry_url: impl Into<String>,
        apex: impl Into<String>,
    ) -> Self {
        let pools = Arc::new(TenantPools::<DB>::new(registry.clone()));
        Self {
            apex: apex.into(),
            apex_flag: None,
            registry_url: registry_url.into(),
            pools,
            registry,
            migrator: None,
            show_only: Vec::new(),
            read_only: Vec::new(),
            admin_console_access: crate::tenancy::admin::ConsoleAccess::AccessAdmin,
            admin_title: None,
            admin_subtitle: None,
            api: None,
            admin_actions: Vec::new(),
            init_tenancy_fn: crate::tenancy::init_tenancy,
            routes: crate::tenancy::RouteConfig::default(),
            health_endpoints: false,
            provisioning_dir: None,
            #[cfg(feature = "email")]
            first_admin_mail: None,
            drain_timeout: crate::server::shutdown::DEFAULT_DRAIN_TIMEOUT,
            fleet: crate::tenancy::migrate_v2::FleetOptions::default(),
            stale_run_after: crate::tenancy::provision_store::STALE_RUN_AFTER,
            #[cfg(feature = "jobs-postgres")]
            tenant_jobs: None,
            #[cfg(feature = "manage")]
            tenant_tasks: None,
            #[cfg(feature = "manage")]
            app_services: None,
            static_dirs: Vec::new(),
            observability: false,
            access_log: None,
            span_redact: None,
            span_redact_paths: None,
            request_id: None,
            #[cfg(feature = "admin")]
            security_headers: None,
            #[cfg(feature = "admin")]
            allowed_hosts: None,
            #[cfg(feature = "admin")]
            ssl_redirect: None,
            #[cfg(feature = "_http_layers")]
            body_limit: None,
            #[cfg(feature = "_http_layers")]
            request_timeout: None,
            #[cfg(feature = "_http_layers")]
            real_ip: None,
            header_resolver: None,
            unresolved: None,
            brand_storage: None,
            #[cfg(feature = "template_views")]
            error_pages: Some(crate::http::error_pages::ErrorPagesLayer::new().navigation_only()),
            error_format: crate::http::error_format::ErrorFormat::default(),
            atomic_requests: None,
            auth_routes: None,
            _phantom: PhantomData,
        }
    }

    /// Run each write request to the [`Self::api`] routes in one `atomic`
    /// block on its tenant's pool: a response that is not 2xx/3xx, or a
    /// panic, rolls back every write it made there. The tenant admin, login,
    /// SSO, operator console and [`Self::auth_routes`] are not wrapped. See
    /// [`crate::middleware::atomic_request`].
    ///
    /// Each write request holds one tenant pool connection until it ends;
    /// on Postgres boot warns when `scoped_pool_max_connections` is below 8.
    ///
    /// # Errors (at [`Self::into_router`])
    /// A tenant pool cache cap of 0, which would rebuild a pool per lookup.
    #[must_use]
    pub fn atomic_requests(
        mut self,
        requests: crate::middleware::atomic_request::AtomicRequests,
    ) -> Self {
        self.atomic_requests = Some(requests);
        self
    }

    /// The pages for every 4xx/5xx: the api, login, tenant admin and
    /// console denials, unknown paths, unknown hosts and the framework
    /// layers (panics, body limit, CSRF, timeouts). By default a page load
    /// in a browser gets the built-in page and nothing else changes.
    /// `ErrorPagesLayer::new()` dresses htmx errors too; `None` turns the
    /// pages off.
    #[cfg(feature = "template_views")]
    #[must_use]
    pub fn error_pages(
        mut self,
        layer: impl Into<Option<crate::http::error_pages::ErrorPagesLayer>>,
    ) -> Self {
        self.error_pages = layer.into();
        self
    }

    /// The body format of the errors the framework answers itself, on
    /// every branch: unknown paths, wrong methods, rejected bodies, rate
    /// limits, panics. Default [`ErrorFormat::Rustango`](crate::http::error_format::ErrorFormat::Rustango).
    #[must_use]
    pub fn error_format(mut self, format: crate::http::error_format::ErrorFormat) -> Self {
        self.error_format = format;
        self
    }

    /// Send these security headers on every response, the tenant
    /// login, tenant admin and operator console included.
    /// `Cli` calls this for you from `[security]`.
    #[cfg(feature = "admin")]
    #[must_use]
    pub fn security_headers(
        mut self,
        layer: crate::middleware::security_headers::SecurityHeadersLayer,
    ) -> Self {
        self.security_headers = Some(layer);
        self
    }

    /// Refuse requests whose `Host` is not allowed, on every route
    ///. `Cli` calls this from `[security] allowed_hosts`.
    #[cfg(feature = "admin")]
    #[must_use]
    pub fn allowed_hosts(
        mut self,
        layer: crate::middleware::host_validation::AllowedHostsLayer,
    ) -> Self {
        self.allowed_hosts = Some(layer);
        self
    }

    /// Redirect plain HTTP to HTTPS on every route. `Cli`
    /// calls this from `[security] secure_ssl_redirect`.
    #[cfg(feature = "admin")]
    #[must_use]
    pub fn ssl_redirect(
        mut self,
        layer: crate::middleware::ssl_redirect::SslRedirectLayer,
    ) -> Self {
        self.ssl_redirect = Some(layer);
        self
    }

    /// Cap request bodies on the tenant admin and operator console.
    /// The api router keeps its own layer, inside its CORS. `Cli` calls
    /// this from `[server] max_body_bytes`.
    #[cfg(feature = "_http_layers")]
    #[must_use]
    pub fn body_limit(mut self, layer: crate::middleware::body_limit::BodyLimitLayer) -> Self {
        self.body_limit = Some(layer);
        self
    }

    /// Time out handlers on the tenant admin and operator console. The api
    /// router keeps its own layer. `Cli` calls this from `[server] request_timeout_secs`.
    #[cfg(feature = "_http_layers")]
    #[must_use]
    pub fn request_timeout(
        mut self,
        layer: crate::middleware::request_timeout::RequestTimeoutLayer,
    ) -> Self {
        self.request_timeout = Some(layer);
        self
    }

    /// Resolve the client IP from a trusted proxy on every route. A
    /// `RealIpLayer` on the api router runs after the access log reads it.
    #[cfg(feature = "_http_layers")]
    #[must_use]
    pub fn real_ip(mut self, layer: crate::middleware::real_ip::RealIpLayer) -> Self {
        self.real_ip = Some(layer);
        self
    }

    /// Resolve the tenant from a request header when no host matched.
    ///
    /// Off by default, since the client picks the value. On the
    /// prod tier [`Self::into_router`] refuses it without
    /// [`HeaderResolver::allow_only`] or [`HeaderResolver::allow_any_tenant`].
    #[must_use]
    pub fn header_resolver(mut self, resolver: HeaderResolver) -> Self {
        self.header_resolver = Some(resolver);
        self
    }

    /// Serve `router` for requests that resolve no tenant: an unknown
    /// host, or an apex path the operator console does not serve.
    ///
    /// It gets an `Extension<`[`TenantRegistry`](crate::tenancy::TenantRegistry)`>`,
    /// never a tenant. Anyone who can reach the server reaches it.
    /// Unset, an unknown host reaches the api router, where `Tenant` answers 404.
    ///
    /// ```no_run
    /// use axum::{routing::get, Extension, Router};
    /// use rustango::tenancy::TenantRegistry;
    ///
    /// async fn setup(Extension(reg): Extension<TenantRegistry>) -> &'static str {
    ///     match reg.has_tenants().await {
    ///         Ok(false) => "Create your first site",
    ///         _ => "This site is not set up yet",
    ///     }
    /// }
    /// # use rustango::{server::Builder, tenancy::TenantDb};
    /// # fn demo<DB: TenantDb>(b: Builder<DB>) -> Builder<DB> {
    /// b.unresolved_tenant(Router::new().route("/", get(setup)))
    /// # }
    /// ```
    #[must_use]
    pub fn unresolved_tenant(self, router: ApiRouter) -> Self {
        self.observed_unresolved(crate::observe::routes(router))
    }

    /// [`Self::unresolved_tenant`] for a router the observer has already.
    pub(crate) fn observed_unresolved(mut self, router: ApiRouter) -> Self {
        self.unresolved = Some(router);
        self
    }

    /// Auto-mount `/health` (liveness) + `/ready` (readiness with
    /// `SELECT 1` against the registry pool) on the served
    /// router. Wired by [`crate::manage::Cli::with_health`] when
    /// tenancy mode is on; can also be called directly when
    /// constructing the server outside `Cli`.
    ///
    /// Default off — operators sometimes ship custom health JSON
    /// with additional checks (queue depth, Redis ping) and don't
    /// want the framework's defaults colliding.
    #[must_use]
    pub fn with_health(mut self) -> Self {
        self.health_endpoints = true;
        self
    }

    /// Log every request this server answers, on every serving branch.
    ///
    /// Applied to the **outermost** router in [`Self::into_router`], so
    /// the tenant app, the tenant admin merged into it, the operator
    /// console on the apex branch and the health endpoints all inherit
    /// it. Layering the api router before handing it here does not do
    /// that — the admin is merged in afterwards and the operator
    /// console is a sibling — which is how the multi-tenant path ended
    /// up with the two surfaces that most need attribution being the
    /// two that had none.
    ///
    /// `Cli` calls this for you from `[logging]`. A hand-built server also
    /// needs `security_headers`, `allowed_hosts` and `ssl_redirect`.
    #[must_use]
    pub fn observability(
        mut self,
        access_log: Option<crate::middleware::access_log::AccessLogLayer>,
    ) -> Self {
        self.observability = true;
        self.access_log = access_log;
        self
    }

    /// Settings for the request-id layer `observability` mounts, e.g.
    /// `RequestIdLayer::always_generate()` to ignore ids from upstream.
    /// Don't also add the layer on a router: the outer one wins.
    #[must_use]
    pub fn request_id(mut self, layer: crate::middleware::request_id::RequestIdLayer) -> Self {
        self.request_id = Some(layer);
        self
    }

    /// Override the query params the request span replaces with
    /// `[redacted]`.
    ///
    /// Optional. Without it the span uses the list from
    /// [`Self::observability`]'s access-log layer, and
    /// `default_redact_params()` when there is no layer — so a
    /// configured list reaches the span whether or not `[logging]
    /// access_log` is on. `Cli` calls this for you.
    ///
    /// Reach for it only when the span should redact something the
    /// access log does not.
    #[must_use]
    pub fn span_redact(mut self, params: Vec<String>) -> Self {
        self.span_redact = Some(params);
        self
    }

    /// Override the path templates (`/t/{token}`) the request span
    /// hides. Without it the span uses the access-log layer's
    /// `redact_paths`. `Cli` calls this for you.
    #[must_use]
    pub fn span_redact_paths(mut self, templates: Vec<String>) -> Self {
        self.span_redact_paths = Some(templates);
        self
    }

    /// Store tenant logos and favicons in `storage`, for the operator console
    /// and the tenant admin. The default is a local dir on each pod, so
    /// several replicas or a redeploy lose them: pass a shared disk, e.g.
    /// `StorageRegistry::disk("s3")`.
    #[must_use]
    pub fn brand_storage(mut self, storage: crate::storage::BoxedStorage) -> Self {
        self.brand_storage = Some(storage);
        self
    }

    /// Let operators **create** tenants from the console:
    /// `GET`/`POST /orgs/new`, the connection probe, and the
    /// provisioning run view + SSE stream.
    ///
    /// `migrations_dir` is where the new tenant's migrations come
    /// from — the same directory `migrate` uses, usually
    /// `"migrations"`.
    ///
    /// **Off by default, and deliberately.** Creating a tenant is the
    /// most dangerous thing the console can do: it takes a database
    /// URL and connects to it. Every authenticated operator who can
    /// reach the console can use these routes, because `Operator` has
    /// no permission model — so the meaningful boundary today is
    /// whether the deployment turns this on at all.
    #[must_use]
    pub fn with_tenant_provisioning(
        mut self,
        migrations_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.provisioning_dir = Some(migrations_dir.into());
        self
    }

    /// Mail a new tenant's first admin their set-password link, from
    /// `from`. Without it the console shows the link to the operator once.
    #[cfg(feature = "email")]
    #[must_use]
    pub fn first_admin_mailer(
        mut self,
        mailer: crate::email::BoxedMailer,
        from: impl Into<String>,
    ) -> Self {
        self.first_admin_mail = Some((mailer, from.into()));
        self
    }

    /// Auto-mount a [`crate::http::static_files::static_router`] at `prefix`
    /// serving files under `root_dir` on the tenant subdomain. Repeat
    /// to mount more than one directory. Wired by
    /// [`crate::manage::Cli::with_static`] when tenancy mode is on.
    #[must_use]
    pub fn with_static(
        self,
        prefix: impl Into<String>,
        root_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        let prefix = prefix.into();
        crate::http::static_files::warn_if_uploads_prefix(&prefix);
        let files = crate::http::static_files::StaticFiles::new(root_dir);
        self.with_static_files(prefix, files)
    }

    /// [`Self::with_static`] for files users uploaded: HTML, SVG and XML
    /// download instead of running on the tenant host
    /// ([`crate::http::static_files::StaticFiles::user_content`]).
    #[must_use]
    pub fn with_uploads(
        self,
        prefix: impl Into<String>,
        root_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        let files = crate::http::static_files::StaticFiles::new(root_dir).user_content();
        self.with_static_files(prefix, files)
    }

    /// Mount a configured [`crate::http::static_files::StaticFiles`] at `prefix`.
    #[must_use]
    pub fn with_static_files(
        mut self,
        prefix: impl Into<String>,
        files: crate::http::static_files::StaticFiles,
    ) -> Self {
        self.static_dirs.push((prefix.into(), files));
        self
    }

    /// Override the URL prefixes (login, admin, audit, static,
    /// brand) and session TTLs. Defaults to the
    /// legacy `__`-prefixed paths so upgrades are no-ops.
    /// Friendly preset:
    /// ```ignore
    /// .routes(rustango::tenancy::RouteConfig::friendly())
    /// ```
    /// Custom:
    /// ```ignore
    /// .routes(rustango::tenancy::RouteConfig::default()
    ///     .with_login_url("/sign-in".into())
    ///     .with_admin_url("/manage".into()))
    /// ```
    #[must_use]
    pub fn routes(mut self, routes: crate::tenancy::RouteConfig) -> Self {
        self.routes = routes;
        self
    }

    /// What tenant users sign in with. Process-wide; beats `[auth] login_field`.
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

    /// The tenant pools this builder will hand the server.
    ///
    /// Read access, mirroring [`TenantPools::pool_config`]. Useful for
    /// asserting that a [`Builder::tenant_pools`] call actually reached
    /// the pools — a setter that stores a value nothing reads is the
    /// shape of that bug, so being able to check is worth the method.
    #[must_use]
    pub fn pools(&self) -> &Arc<TenantPools<DB>> {
        &self.pools
    }

    /// Size the per-tenant connection pools.
    ///
    /// `from_pool` builds `TenantPools` with
    /// [`TenantPoolsConfig::default`](crate::tenancy::TenantPoolsConfig),
    /// and until this existed there was
    /// no way to change it: the type was public and documented, but
    /// every route to a running server went through a constructor that
    /// ignored it, and `tenancy/pools.rs` reads no environment
    /// variables. Connection counts multiply by tenant *and* by
    /// process — 20 database-mode tenants at the default 16 across a
    /// web and a worker process is 640 connections, against a stock
    /// `PostgreSQL` limit of 100 — so the only available lever was the
    /// database server's own `max_connections`, which is the wrong
    /// place to size an application's pools and often not the
    /// operator's to change.
    ///
    /// ```no_run
    /// # use rustango::tenancy::TenantPoolsConfig;
    /// # use rustango::{server::Builder, tenancy::TenantDb};
    /// # fn demo<DB: TenantDb>(b: Builder<DB>) -> Builder<DB> {
    /// b.tenant_pools(TenantPoolsConfig::default()
    ///     .with_database_pool_max_connections(4)
    ///     .with_max_cached_database_pools(200))
    /// # }
    /// ```
    #[must_use]
    pub fn tenant_pools(mut self, config: crate::tenancy::TenantPoolsConfig) -> Self {
        // `TenantPools` is behind an `Arc` by this point, so rebuild
        // rather than mutate — the registry pool itself is cheap to
        // clone (it is an `Arc` internally).
        // `fresh` keeps a resolver installed by `secrets`.
        self.pools = Arc::new(self.pools.fresh().config(config));
        self
    }

    /// Run `hook` on each tenant after its migrations succeed, at boot and
    /// when the console provisions or migrates a tenant. See
    /// [`TenantPools::on_tenant_migrated`] for when it runs again.
    #[must_use]
    pub fn on_tenant_migrated<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::TenantMigrated) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
    {
        self.pools = Arc::new(self.pools.fresh().on_tenant_migrated(hook));
        self
    }

    /// [`Self::on_tenant_migrated`] for the `Cli`'s hooks.
    #[cfg(feature = "manage")]
    #[must_use]
    pub(crate) fn migrated_hooks(mut self, hooks: &crate::tenancy::MigratedHooks) -> Self {
        self.pools = Arc::new(self.pools.fresh().with_migrated_hooks(hooks));
        self
    }

    /// Run `hook` on each new tenant the console, the admin or the webhook
    /// provisions, before it goes live. See
    /// [`TenantPools::on_tenant_provisioned`].
    #[must_use]
    pub fn on_tenant_provisioned<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::ProvisionContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
    {
        self.pools = Arc::new(self.pools.fresh().on_tenant_provisioned(hook));
        self
    }

    /// Run `hook` when a tenant is purged. See [`TenantPools::on_tenant_purged`].
    #[must_use]
    pub fn on_tenant_purged<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::TenantPurged) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
    {
        self.pools = Arc::new(self.pools.fresh().on_tenant_purged(hook));
        self
    }

    /// Make a new tenant's first admin in the app's own table. See
    /// [`TenantPools::on_first_admin`].
    #[must_use]
    pub fn on_first_admin<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::FirstAdminRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<
                Output = Result<crate::tenancy::AppAdmin, Box<dyn std::error::Error + Send + Sync>>,
            > + Send
            + 'static,
    {
        self.pools = Arc::new(self.pools.fresh().on_first_admin(hook));
        self
    }

    /// Fill each tenant's status panel. See [`TenantPools::tenant_status`].
    #[must_use]
    pub fn tenant_status<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(crate::tenancy::StatusRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<
                Output = Result<
                    Vec<crate::tenancy::StatusLine>,
                    Box<dyn std::error::Error + Send + Sync>,
                >,
            > + Send
            + 'static,
    {
        self.pools = Arc::new(self.pools.fresh().tenant_status(hook));
        self
    }

    /// Name the database a saved server creates for a new tenant. See
    /// [`TenantPools::tenant_database_name`].
    #[must_use]
    pub fn tenant_database_name<F>(mut self, name: F) -> Self
    where
        F: Fn(&crate::tenancy::provision::ProvisionRequest) -> String + Send + Sync + 'static,
    {
        self.pools = Arc::new(self.pools.fresh().tenant_database_name(name));
        self
    }

    /// The `Cli`'s provisioning hooks.
    #[cfg(feature = "manage")]
    #[must_use]
    pub(crate) fn provision_hooks(
        mut self,
        hooks: &crate::tenancy::provision_hooks::ProvisionHooks,
    ) -> Self {
        self.pools = Arc::new(self.pools.fresh().with_provision_hooks(hooks));
        self
    }

    /// Open tenant `database_url` references with `resolver` instead of
    /// [`ChainSecretsResolver::standard`](crate::tenancy::ChainSecretsResolver::standard).
    #[must_use]
    pub fn secrets(mut self, resolver: impl crate::tenancy::SecretsResolver) -> Self {
        let config = self.pools.pool_config().clone();
        let mut pools = TenantPools::<DB>::with_secrets(self.registry.clone(), resolver)
            .config(config)
            .with_migrated_hooks(self.pools.migrated_hooks())
            .with_provision_hooks(self.pools.provision_hooks());
        if self.pools.secrets().requires_sealed() {
            pools = pools.require_sealed_secrets();
        }
        self.pools = Arc::new(pools);
        self
    }

    /// Refuse to store a tenant URL with a password unsealed (no key set,
    /// or a resolver that cannot open `enc:`). Also on with
    /// `RUSTANGO_REQUIRE_SEALED_SECRETS=1`.
    #[must_use]
    pub fn require_sealed_secrets(mut self) -> Self {
        self.pools = Arc::new(self.pools.fresh().require_sealed_secrets());
        self
    }

    /// Migrate the registry and schema-mode tenants at boot through
    /// `registry`, on `url`, not the app's pool (`[migrate] database_url`).
    #[cfg(feature = "manage")]
    #[must_use]
    pub(crate) fn migrate_through(mut self, registry: crate::sql::DbPool<DB>, url: String) -> Self {
        self.migrator = Some((registry, url));
        self
    }

    /// `Cli::jobs` and `Cli::mailer`, started on the registry after boot.
    #[cfg(feature = "manage")]
    #[must_use]
    pub(crate) fn app_services(
        mut self,
        services: Option<crate::manage::app_services::AppServices>,
    ) -> Self {
        self.app_services = services;
        self
    }

    /// The pools and registry URL the boot fleet migrates through: the
    /// migrator's, configured as the app's, or the app's own.
    fn migrator_pools(&self) -> (Arc<TenantPools<DB>>, String) {
        match &self.migrator {
            Some((registry, url)) => (
                Arc::new(self.pools.on_registry(DB::into_pool(registry.clone()))),
                url.clone(),
            ),
            None => (self.pools.clone(), self.registry_url.clone()),
        }
    }

    /// Check a custom tenant user model at startup. Same as
    /// [`crate::manage::Cli::user_model`].
    #[must_use]
    pub fn user_model<U: crate::tenancy::TenantUserModel>(self) -> Self {
        if let Err(e) = crate::tenancy::validate_tenant_user_schema(U::SCHEMA) {
            panic!("Builder::user_model: {e}");
        }
        self
    }

    /// Set the display name shown in the tenant admin sidebar header.
    /// Defaults to `"Rustango Admin"` when not called.
    #[must_use]
    pub fn admin_title(mut self, title: impl Into<String>) -> Self {
        self.admin_title = Some(title.into());
        self
    }

    /// Set an optional subtitle shown below the admin title in the sidebar.
    #[must_use]
    pub fn admin_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.admin_subtitle = Some(subtitle.into());
        self
    }

    /// Limit the auto-mounted tenant admin to a subset of registered
    /// model tables. Same shape as
    /// [`TenantAdminBuilder::show_only`].
    #[must_use]
    pub fn admin_show_only<I, S>(mut self, models: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.show_only = models.into_iter().map(Into::into).collect();
        self
    }

    /// Who may enter the tenant admin. Same as
    /// [`TenantAdminBuilder::console_access`]; default `AccessAdmin`.
    #[must_use]
    pub fn admin_console_access(mut self, rule: crate::tenancy::admin::ConsoleAccess) -> Self {
        self.admin_console_access = rule;
        self
    }

    /// Shortcut for [`Self::admin_console_access`]: `true` is
    /// `ConsoleAccess::AccessAdmin`, `false` `ConsoleAccess::AnyActiveUser`.
    #[must_use]
    pub fn admin_require_access_admin(self, required: bool) -> Self {
        self.admin_console_access(crate::tenancy::admin::ConsoleAccess::from_required(
            required,
        ))
    }

    /// Make these tables read-only in the tenant admin: its write routes
    /// refuse. Same shape as [`TenantAdminBuilder::read_only`]; calls add up.
    #[must_use]
    pub fn admin_read_only<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.read_only.extend(tables.into_iter().map(Into::into));
        self
    }

    /// Mount user-supplied API routes on the tenant subdomain. The
    /// router must be stateless ([`Router<()>`]); the
    /// [`crate::tenancy::extractors::Tenant`] extractor reads from extensions,
    /// not state. Users with their own state can call
    /// `.with_state(...)` on their router before passing it here.
    #[must_use]
    pub fn api(self, router: ApiRouter) -> Self {
        self.observed_api(crate::observe::routes(router))
    }

    /// [`Self::api`] for a router the observer has already.
    pub(crate) fn observed_api(mut self, router: ApiRouter) -> Self {
        self.api = Some(router);
        self
    }

    /// Mount framework auth routes, such as `JwtAuth::router()`, next to
    /// [`Self::api`] but never inside [`Self::atomic_requests`], so a
    /// failed login is counted and a logout kept.
    #[must_use]
    pub fn auth_routes(mut self, router: ApiRouter) -> Self {
        self.auth_routes = Some(crate::observe::routes(router));
        self
    }

    /// Register a custom bulk admin action that runs against the
    /// tenant pool of whichever tenant the request resolves to. The
    /// action name must also appear in the model's
    /// `#[rustango(admin(actions = "..."))]` allowlist.
    ///
    /// Mirrors [`crate::admin::Builder::register_action`]; the
    /// transaction is on the tenant-scoped pool.
    #[must_use]
    pub fn admin_register_action<F>(
        mut self,
        model_table: &'static str,
        action_name: &'static str,
        perm: crate::admin::ActionPerm,
        handler: F,
    ) -> Self
    where
        F: for<'a> Fn(crate::admin::ActionCtx<'a>) -> crate::admin::AdminActionFuture<'a>
            + Send
            + Sync
            + 'static,
    {
        self.admin_actions.push(PendingAction {
            table: model_table,
            name: action_name,
            perm,
            handler: std::sync::Arc::new(handler),
        });
        self
    }

    /// Run a first-run hook with full access to pools + registry.
    /// Typical use: provision a sample tenant via
    /// `tenancy::manage::api::create_tenant_if_missing`, then seed
    /// rows via the ORM.
    ///
    /// # Errors
    /// Surfaces whatever the hook returns.
    ///
    /// The hook's error type is widened to `Box<dyn Error + Send +
    /// Sync>` so seed closures can hold non-`Send` errors
    /// across `.await` boundaries without losing future-Send-ness.
    /// The return type stays the bare `Box<dyn Error>` shape that
    /// callers propagate through `?` chains; the boundary coercion
    /// happens at the `.await?` point.
    pub async fn seed_with<F, Fut>(self, hook: F) -> Result<Self, Box<dyn std::error::Error>>
    where
        F: FnOnce(Arc<TenantPools<DB>>, crate::sql::DbPool<DB>, String) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
    {
        crate::tenancy::boot_checks(self.pools.as_ref()).await?;
        hook(
            self.pools.clone(),
            self.registry.clone(),
            self.registry_url.clone(),
        )
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })?;
        Ok(self)
    }

    /// Apply every migration discoverable from `project_root` to the
    /// registry + every active tenant. One call sets up a multi-app
    /// project:
    ///
    /// 1. Write the packaged tenancy bootstrap migrations
    ///    (`0001_rustango_registry_initial`, `0001_rustango_tenant_initial`)
    ///    into `<project_root>/migrations/` if they're not already
    ///    present — idempotent.
    /// 2. Discover every migrations directory under `project_root`:
    ///    the flat `<project_root>/migrations/` (project-level
    ///    bootstraps + project-root models) plus every
    ///    `<project_root>/<app>/migrations/` subdir scaffolded by
    ///    `manage startapp`.
    /// 3. For each discovered dir, apply registry-scoped migrations
    ///    against the registry pool, then tenant-scoped migrations
    ///    against every active org's storage. Per-tenant isolation:
    ///    failures on one tenant don't abort the others.
    ///
    /// Flat layout: if `project_root` does **not** contain
    /// a `migrations/` subdir but DOES itself contain `*.json`
    /// migration files, it's treated as the migrations dir directly
    /// (the single-dir shape). Pass the project root for
    /// multi-app discovery; pass the flat `migrations/` dir for the
    /// flat layout.
    ///
    /// # Errors
    /// I/O failures creating directories or writing bootstrap files;
    /// [`crate::tenancy::TenancyError`] from the registry or tenant
    /// migration runners.
    pub async fn migrate<P: AsRef<std::path::Path>>(
        self,
        project_root: P,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        crate::tenancy::boot_checks(self.pools.as_ref()).await?;
        let root = project_root.as_ref();
        // Nothing is created before the engine is known: a read-only image
        // boots, and a missing dir on a v2 registry refuses instead of v1.
        if matches!(
            crate::migrate::ProjectEngine::for_boot(&self.pools.registry_pool(), root, None)
                .await?,
            crate::migrate::ProjectEngine::V2 { .. }
        ) {
            self.migrate_fleet_v2(root).await?;
            return Ok(self);
        }
        // Before `init_tenancy_fn` writes anything.
        crate::migrate::require_v1_project(root)?;

        // Detect which shape the user passed. If `<root>/migrations/`
        // exists OR `<root>/<app>/migrations/` exists, we're a project
        // root. Otherwise (root contains *.json directly), back-compat
        // single-dir mode.
        let dirs = crate::migrate::discover_migration_dirs(root);
        if dirs.is_empty() && root_has_json_files(root) {
            // The user passed the flat migrations dir.
            (self.init_tenancy_fn)(root)?;
            self.migrate_registry_then_tenants(root).await?;
            return Ok(self);
        }

        // 9.0g shape: walk every per-app dir + the flat dir.
        let flat = root.join("migrations");
        std::fs::create_dir_all(&flat)?;
        (self.init_tenancy_fn)(&flat)?;

        // Each runner walks the flat dir and every app dir, with one system chain.
        self.migrate_registry_then_tenants(root).await?;
        Ok(self)
    }

    /// Engine v2 at boot (8.3): the registry chain, then the fleet. A
    /// registry or system failure (or a blocker) stops the boot; a failed
    /// tenant does not: it is logged and serves 503 maintenance.
    async fn migrate_fleet_v2(
        &self,
        root: &std::path::Path,
    ) -> Result<(), crate::tenancy::TenancyError> {
        let (pools, url) = self.migrator_pools();
        let report =
            crate::tenancy::migrate_v2::run_fleet(pools.as_ref(), root, &url, &self.fleet).await?;
        drop(pools);
        {
            use crate::migrate::v2::run::{log_applied, AppliedOn};
            log_applied(AppliedOn::Registry, &report.registry);
            for t in &report.tenants {
                log_applied(AppliedOn::Tenant(&t.slug), &t.applied);
            }
        }
        // A shutdown during the run never opens the gate; the next start resumes.
        if let Some(e) = report.stop_error() {
            return Err(e);
        }
        // Failed tenants, and those a stop left behind, serve 503.
        let failed: Vec<String> = report
            .failed()
            .map(|t| t.slug.clone())
            .chain(report.skipped.iter().cloned())
            .collect();
        for t in report.failed() {
            tracing::error!(
                target: "rustango::tenancy",
                slug = %t.slug,
                class = t.error_class.as_deref().unwrap_or_default(),
                error = t.error.as_deref().unwrap_or_default(),
                "tenant migration failed at boot: migrations must be run; it serves 503 until then"
            );
        }
        // Each parked at its cache run id: a later applied run frees it.
        let runs: std::collections::HashMap<String, Option<String>> =
            crate::migrate::v2::ledger::cache_runs(&self.pools.registry_pool(), &false.into())
                .await
                .map_err(crate::tenancy::TenancyError::Migrate)?
                .into_iter()
                .map(|(slug, _, run)| (slug, run))
                .collect();
        self.pools.set_maintenance(failed.into_iter().map(|slug| {
            let run = runs.get(&slug).cloned().flatten();
            (slug, run)
        }));
        // A tenant a later CLI run leaves behind is parked too.
        self.pools.watch_maintenance();
        Ok(())
    }

    /// The registry, then every tenant. A registry switched to engine v2
    /// is ahead of this binary: boot warns and serves without migrating.
    async fn migrate_registry_then_tenants(
        &self,
        dir: &std::path::Path,
    ) -> Result<(), crate::tenancy::TenancyError> {
        match crate::tenancy::migrate_registry(self.pools.as_ref(), dir).await {
            Err(crate::tenancy::TenancyError::Migrate(e))
                if crate::migrate::boot_skips_switched_db(&e) =>
            {
                return Ok(());
            }
            registry => drop(registry?),
        }
        crate::tenancy::migrate_tenants_dyn(self.pools.as_ref(), dir, &self.registry_url)
            .await
            .map(drop)
    }

    /// Bind + serve. Owns the host dispatcher, operator console,
    /// tenant admin, and the API router fallback.
    ///
    /// # Errors
    /// `bind` failure, or the underlying `axum::serve` call
    /// returning an error.
    /// Assemble the whole application — operator console, tenant
    /// admin, the user's API, host dispatch — and hand back the
    /// router, without binding a socket.
    ///
    /// Split out of [`Self::serve`] so the assembly is *testable*.
    /// It was not, and that cost: `with_tenant_provisioning` was
    /// added, the console constructor existed, and nothing connected
    /// them — invisible to every test, because the only way to
    /// exercise this code was to start a real server. A builder whose
    /// output can only be observed by binding a port is a builder
    /// nobody checks.
    ///
    /// # Errors
    /// Pre-warm and bootstrap failures surfaced during assembly.
    pub async fn into_router(mut self) -> Result<Router, Box<dyn std::error::Error>> {
        self.routes = self.routes.with_env_overrides()?;
        // Before `resolver()`, whose push would panic instead.
        if let Some(h) = &self.header_resolver {
            crate::tenancy::OrgResolver::check_boot(h, &crate::env::tier_from_env())?;
        }
        // A sealed field's first write would panic instead.
        #[cfg(feature = "casts")]
        if let Some(problem) = crate::orm::casts::sealed_key_problem() {
            return Err(problem.into());
        }
        crate::tenancy::boot_checks(self.pools.as_ref()).await?;
        crate::tenancy::upgrade::refuse_old_registry(&self.pools.registry_pool()).await?;
        // Checked before the dispatcher routes anything to it.
        #[cfg(feature = "sso")]
        let central_host = {
            crate::tenancy::sso_central::check_boot(&self.apex)?;
            crate::tenancy::sso_central::check_unclaimed(&DB::into_pool(self.registry.clone()))
                .await?;
            crate::tenancy::sso_central::sso_central_host()?
        };
        crate::sql::schema_alias::check_table_schemas()?;
        if self.atomic_requests.is_some() {
            check_atomic_requests(self.pools.pool_config(), schema_tenants::<DB>())?;
        }
        let resolver_for_admin = self.resolver();
        // Picks the prefixed admin routes for a path under its tenant's prefix.
        let dispatch_resolver = Arc::new(self.resolver());

        // Pre-warm tenant pools on boot when the
        // app's `TenantPoolsConfig.prewarm_active_tenants` flag
        // is on. Default is false so existing apps don't take
        // a longer boot time on upgrade. Failures are logged per
        // tenant but don't abort `serve` — the lazy hot-path
        // build will retry on the first request.
        if self.pools.pool_config().prewarm_active_tenants {
            match self.pools.prewarm_database_tenants().await {
                Ok(report) => {
                    tracing::info!(
                        target: "rustango::server",
                        warmed = report.warmed,
                        failed = report.failed,
                        skipped_cap = report.skipped_cap,
                        "tenant pools pre-warmed at boot",
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        target: "rustango::server",
                        error = %e,
                        "tenant-pool pre-warm failed (non-fatal; lazy build will retry)",
                    );
                }
            }
        }

        // Persist generated secrets to disk so dev
        // `cargo run` cycles don't sign every operator out on
        // restart. Production should still set
        // `RUSTANGO_SESSION_SECRET`. Two distinct paths so a
        // tenant cookie and an operator cookie can't be confused.
        // Audit M2 — prod tier requires a valid RUSTANGO_SESSION_SECRET
        // and fails closed; dev/staging keep the disk-persisted keys.
        let keys = crate::tenancy::session::ServerKeys::load()?;
        let (session_secret_for_tenant, operator_secret) = (keys.tenant, keys.operator);
        let ctx = Arc::new(TenantContext {
            pools: self.pools.clone(),
            resolver: self.resolver(),
            session_secret: session_secret_for_tenant.clone(),
            operator_secret: operator_secret.clone(),
        });
        let link_apex = crate::tenancy::server::LinkApex::new(self.apex.clone());
        #[cfg(feature = "sso")]
        let central_apex = link_apex.clone();
        let mut tenant_admin_builder = TenantAdminBuilder::new(
            self.pools.clone(),
            self.registry_url.clone(),
            resolver_for_admin,
        )
        .routes(self.routes.clone())
        .link_apex(link_apex.clone())
        .console_access(self.admin_console_access);
        let brand_storage = self
            .brand_storage
            .unwrap_or_else(crate::tenancy::branding::default_brand_storage);
        let brand_storage = crate::storage::observed(brand_storage);
        tenant_admin_builder = tenant_admin_builder.brand_storage(brand_storage.clone());
        if !self.show_only.is_empty() {
            tenant_admin_builder = tenant_admin_builder.show_only(self.show_only.clone());
        }
        if !self.read_only.is_empty() {
            tenant_admin_builder = tenant_admin_builder.read_only(self.read_only.clone());
        }
        if let Some(t) = self.admin_title {
            tenant_admin_builder = tenant_admin_builder.title(t);
        }
        if let Some(s) = self.admin_subtitle {
            tenant_admin_builder = tenant_admin_builder.subtitle(s);
        }
        for action in self.admin_actions {
            let handler = action.handler;
            tenant_admin_builder = tenant_admin_builder.register_action(
                action.table,
                action.name,
                action.perm,
                move |ctx| handler(ctx),
            );
        }
        let tenant_admin = tenant_admin_builder
            .with_session(session_secret_for_tenant.clone())
            .build();

        // Optionally merge health endpoints onto the user's API
        // router before we layer the admin fallback. Uses the
        // registry pool for the `/ready` SELECT 1 probe — that's
        // the right scope for tenancy projects (registry health
        // gates traffic to every tenant).
        //
        // Static-dir mounts happen on the same router so they take
        // precedence over the admin fallback for paths under their
        // prefix. If `self.api` is `None` we synthesize an empty
        // router so static / health mounts still work without a
        // user-supplied API.
        let had_api = self.api.is_some();
        // Both Host branches serve it: the apex goes to the console.
        let health = self
            .health_endpoints
            .then(|| crate::http::health::health_router(DB::into_pool(self.registry.clone())));
        let api = if had_api || health.is_some() || !self.static_dirs.is_empty() {
            let mut r = self.api.unwrap_or_default();
            for (prefix, files) in &self.static_dirs {
                r = r.nest(
                    prefix,
                    crate::http::static_files::static_router(files.clone()),
                );
            }
            if let Some(health) = &health {
                r = r.merge(health.clone());
            }
            Some(r)
        } else {
            None
        };

        // Build a Router that claims every path tenant_admin owns —
        // admin proper at `routes.admin_url/*`, plus the auth-,
        // static-, and brand-surface paths that live outside the
        // admin tree. The legacy `/__admin*` paths are also kept
        // for back-compat with apps still on `RouteConfig::legacy()`
        // or hard-coded links.
        //
        // Crucially we do NOT attach `tenant_admin` as a fallback
        // here. "The admin owns every unmatched URL" would clobber any
        // `.fallback()` set inside the user's API router (axum semantics):
        // a CMS tenant's `/` would render the admin index, and `/<slug>` the
        // admin's `/{table}` catch-all. With explicit routes, the user's
        // fallback takes every URL the admin doesn't claim.
        let admin_routes = build_admin_routes(&tenant_admin, &self.routes);
        #[cfg(feature = "_http_layers")]
        let admin_routes = limits(
            admin_routes,
            self.body_limit.clone(),
            self.request_timeout.clone(),
        );
        // Inside the context, so the layer finds the tenant's pool.
        let api = match (api, &self.atomic_requests) {
            (Some(router), Some(requests)) => Some(router.layer(
                crate::middleware::atomic_request::AtomicRequestLayer::tenant().with(requests),
            )),
            (api, _) => api,
        };
        let api = match (api, self.auth_routes) {
            (Some(api), Some(auth)) => Some(api.merge(auth)),
            (api, auth) => api.or(auth),
        };
        let tenant_app = match api {
            Some(router) => router.layer(Extension(ctx.clone())).merge(admin_routes),
            None => admin_routes,
        };
        let tenant_app = BuiltRouter::new(crate::http::error_format::tag_framework_fallbacks(
            seeded(tenant_app),
        ));
        // A path-prefix tenant lives at `<apex>/<prefix>`: its admin paths
        // under the prefix, the rest to the same tenant app.
        let prefixed = crate::http::error_format::tag_framework_fallbacks(build_admin_routes(
            &tenant_admin,
            &self.routes.under_prefix("/{prefix}"),
        ));
        #[cfg(feature = "_http_layers")]
        let prefixed = limits(
            prefixed,
            self.body_limit.clone(),
            self.request_timeout.clone(),
        );
        let prefix_app = BuiltRouter::new(prefix_app(prefixed, &tenant_app));
        let registry_pool = DB::into_pool(self.registry.clone());
        // Health too: a load balancer probes by IP, which resolves no tenant.
        let unresolved = self.unresolved.map(|r| {
            let r = crate::http::error_format::tag_framework_fallbacks(r).layer(Extension(
                crate::tenancy::TenantRegistry::new(registry_pool.clone()),
            ));
            // In front, not merged: a router with its own `/health` panicked at build.
            let r = match &health {
                Some(h) => crate::http::error_format::tag_framework_fallbacks(h.clone())
                    .fallback_service(BuiltRouter::new(r)),
                None => r,
            };
            #[cfg(feature = "_http_layers")]
            let r = limits(r, self.body_limit.clone(), self.request_timeout.clone());
            BuiltRouter::new(r)
        });

        // An editable console, so it exposes /orgs/{slug}/edit. The pool handle is needed
        // because rotating `database_url` must evict the cached
        // `TenantPool` for that org so the next request rebuilds with
        // new credentials — without eviction the operator could
        // change the URL in the DB and the cached pool would happily
        // keep authenticating with stale creds until process restart.
        // The operator console's `/orgs/{slug}/impersonate` flow uses
        // a URL-token handoff, not a cookie domain, so
        // it works on Chromium against the `localhost` PSL TLD
        // (where `Domain=.localhost` cookies are silently
        // rejected on subdomains). The operator console now mints
        // a signed token, redirects to
        // `<sub>.<apex><handoff_url>?token=<...>`, and the tenant
        // admin redeems the token + sets a host-scoped cookie. No
        // cookie is set on the operator-console origin.
        // Only when the deployment asked for it. See
        // `with_tenant_provisioning` for why creating tenants is not
        // on by default.
        // Runs are detached tasks; close the ones a stopped process left `running`.
        if self.provisioning_dir.is_some() {
            let registry = DB::into_pool(self.registry.clone());
            let after = self.stale_run_after;
            match crate::tenancy::provision_store::reap_stale_runs(&registry, after).await {
                Ok(0) => {}
                Ok(n) => tracing::warn!(
                    target: "rustango::tenancy::provision",
                    closed = n,
                    "closed provisioning/migration runs left running by a stopped process",
                ),
                Err(e) => tracing::warn!(
                    target: "rustango::tenancy::provision",
                    error = %e,
                    "could not check for interrupted provisioning runs",
                ),
            }
        }
        #[cfg(all(feature = "sso", feature = "admin"))]
        let central_name = central_host.as_ref().map(|c| c.host().to_owned());
        #[cfg(feature = "sso")]
        let central = central_host.map(|host| {
            let r = crate::http::error_format::tag_framework_fallbacks(
                crate::tenancy::sso_central::router(),
            )
            .layer(Extension(ctx.clone()))
            .layer(Extension(central_apex.clone()));
            #[cfg(feature = "_http_layers")]
            let r = limits(r, self.body_limit.clone(), self.request_timeout.clone());
            (host, BuiltRouter::new(r))
        });
        warn_if_prefix_tenants_share_the_console(&registry_pool).await;
        // Links are signed with the tenant admin's own secret and path.
        let handover = crate::tenancy::FirstAdminHandover::new(&session_secret_for_tenant)
            .set_password_path(self.routes.change_password_url.clone())
            .apex(link_apex.clone());
        #[cfg(feature = "email")]
        let handover = match self.first_admin_mail {
            Some((mailer, from)) => handover.mailer(mailer, from),
            None => handover,
        };
        let provisioner = self.provisioning_dir.map(|dir| {
            crate::tenancy::provision::Provisioner::new(
                self.pools.clone(),
                self.registry_url.clone(),
                dir,
            )
            .with_first_admin_handover(handover)
            .with_default_apex(self.apex_flag.clone())
            .with_brand_storage(brand_storage.clone())
            .erased()
        });
        // The admin's tenant pages go through the same provisioner.
        if let Some(p) = &provisioner {
            crate::tenancy::provision::set_admin_provisioner(p.clone());
        }
        // Handoff URL on the tenant admin where the token gets redeemed;
        // the tenant admin then reads its own `routes.admin_url` to redirect.
        let console = operator_console::OperatorConsole::new(self.pools.clone(), operator_secret)
            .brand_storage(brand_storage)
            .impersonation(
                session_secret_for_tenant.clone(),
                self.routes.impersonation_handoff_url.clone(),
            )
            .routes(&self.routes);
        let console = match provisioner {
            Some(p) => console.provisioner(p),
            None => console,
        };
        let operator_admin = console.router_unlogged();
        let operator_admin = match health {
            Some(health) => operator_admin.merge(health),
            None => operator_admin,
        }
        .layer(Extension(link_apex));
        #[cfg(feature = "_http_layers")]
        let operator_admin = limits(operator_admin, self.body_limit, self.request_timeout);
        // With an outer access log, it logs the console.
        let operator_admin = if self.access_log.is_some() {
            operator_admin
        } else {
            use crate::middleware::access_log::AccessLogRouterExt as _;
            operator_admin.access_log(operator_console::access_log_layer())
        };
        // The console's routes win on the apex: only a path it does not serve
        // reaches a path-prefix tenant, so only such a path is looked up.
        // Added after its layers, so they skip it.
        let operator_admin = crate::http::error_format::tag_framework_fallbacks(operator_admin)
            .fallback_service(tower::service_fn({
                let prefixed = prefix_app.clone();
                let unresolved = unresolved.clone();
                let resolver = dispatch_resolver.clone();
                let registry = registry_pool.clone();
                move |req: axum::http::Request<axum::body::Body>| {
                    let prefixed = prefixed.clone();
                    let unresolved = unresolved.clone();
                    let (resolver, registry) = (resolver.clone(), registry.clone());
                    async move {
                        let (req, resolution) = resolve(req, &resolver, &registry).await;
                        let unresolved = unresolved.filter(|_| resolution == Resolution::None);
                        let mut resp = if resolution == Resolution::PrefixTenant {
                            prefixed.oneshot(req).await?
                        } else if let Some(unresolved) = unresolved {
                            unresolved.oneshot(global(req)).await?
                        } else if resolution == Resolution::Failed {
                            // A path of a tenant, perhaps: an outage is no 404.
                            crate::core::tenant::refusal(req.extensions())
                        } else {
                            crate::http::error_format::not_found_response()
                        };
                        resp.extensions_mut().insert(ConsoleUnmatched);
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                }
            }));
        let shadow_checked: Arc<ShadowChecked> = Arc::default();
        // The central SSO host: its own routes only, never a tenant.

        let operator_admin = BuiltRouter::new(operator_admin);
        let app = Router::new().fallback_service(tower::service_fn({
            let operator = operator_admin.clone();
            let tenants = tenant_app.clone();
            let prefixed = prefix_app.clone();
            let unresolved = unresolved.clone();
            let apex = self.apex.clone();
            #[cfg(feature = "sso")]
            let central = central.clone();
            move |req: axum::http::Request<axum::body::Body>| {
                #[cfg(feature = "sso")]
                let central = central.clone();
                let operator = operator.clone();
                let tenants = tenants.clone();
                let prefixed = prefixed.clone();
                let unresolved = unresolved.clone();
                let apex = apex.clone();
                let registry = registry_pool.clone();
                let resolver = dispatch_resolver.clone();
                let shadow_checked = shadow_checked.clone();
                async move {
                    // Before any resolver: no header or host row reaches a tenant here.
                    #[cfg(feature = "sso")]
                    if let Some((host, router)) = &central {
                        if host.serves(req.headers(), req.uri()) {
                            return router.clone().oneshot(global(req)).await.map_err(
                                |e| -> std::convert::Infallible {
                                    panic!("axum router service is Infallible: {e}")
                                },
                            );
                        }
                    }
                    if crate::tenancy::host_is_apex(req.headers(), req.uri(), &apex) {
                        let path = req.uri().path().to_owned();
                        let resp = operator.oneshot(global(req)).await;
                        if let Ok(r) = &resp {
                            if r.extensions().get::<ConsoleUnmatched>().is_none() {
                                spawn_shadow_check(&shadow_checked, &path, &registry);
                            }
                        }
                        return resp.map_err(|e| -> std::convert::Infallible {
                            panic!("axum router service is Infallible: {e}")
                        });
                    }
                    let (req, resolution) = resolve(req, &resolver, &registry).await;
                    let response = if resolution == Resolution::PrefixTenant {
                        prefixed.oneshot(req).await
                    } else if let (Resolution::None, Some(unresolved)) = (resolution, unresolved) {
                        unresolved.oneshot(global(req)).await
                    } else {
                        tenants.oneshot(req).await
                    };
                    response.map_err(|e| -> std::convert::Infallible {
                        panic!("axum router service is Infallible: {e}")
                    })
                }
            }
        }));

        #[cfg(feature = "template_views")]
        let pages = self.error_pages.map(|mut layer| {
            layer.user_context.insert(ctx.clone());
            crate::http::error_pages::layer::PagesStep::from(layer)
        });
        #[cfg(not(feature = "template_views"))]
        let pages = None::<tower::layer::util::Identity>;
        // The panic guard is inside the security headers, so its 500 carries
        // them. The pages are outside the guard, so that 500 is dressed, and
        // inside the CSP nonce, so the page's inline style carries it.
        let app = app.layer(
            tower::ServiceBuilder::new()
                .option_layer(pages)
                .layer(crate::panic_guard::CatchPanicsLayer),
        );
        #[cfg(feature = "admin")]
        let app = match self.security_headers {
            Some(layer) => {
                use crate::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt as _};
                use crate::middleware::security_headers::SecurityHeadersRouterExt as _;
                // Outside the headers, so it fills their nonce placeholder;
                // the bundled pages nonce their inline tags.
                app.security_headers(layer)
                    .csp_nonce(CspNonceLayer::default())
            }
            None => app,
        };
        // Same order as the single-tenant router: the Host allowlist is
        // outermost, so a bad Host is refused, never redirected to.
        // Probes send the pod IP over plain HTTP, so health skips both.
        #[cfg(feature = "admin")]
        let app = match self.ssl_redirect {
            Some(layer) => {
                use crate::middleware::ssl_redirect::SslRedirectRouterExt as _;
                let layer = if self.health_endpoints {
                    layer.exempt_probes()
                } else {
                    layer
                };
                app.ssl_redirect(layer)
            }
            None => app,
        };
        #[cfg(feature = "admin")]
        let app = match self.allowed_hosts {
            Some(layer) => {
                use crate::middleware::host_validation::AllowedHostsRouterExt as _;
                let layer = if self.health_endpoints {
                    layer.exempt_probes()
                } else {
                    layer
                };
                // The central SSO host is served here, so it is allowed.
                #[cfg(feature = "sso")]
                let layer = match &central_name {
                    Some(host) => layer.with_host(host),
                    None => layer,
                };
                app.allowed_hosts(layer)
            }
            None => app,
        };

        // Outside every layer that answers an error; inside the request id.
        let app = crate::http::error_format::render_errors(app, self.error_format);

        // Observability goes on the OUTERMOST router, after both
        // branches are behind the Host dispatch, so tenant app, tenant
        // admin, operator console and the health endpoints all carry
        // it. Anything layered on the api router before it reached this
        // builder covered only the api router.
        let app = if self.observability {
            // Resolved here rather than at each setter, so the order
            // `observability()` and `span_redact()` are called in
            // cannot change the result and neither can clobber the
            // other.
            // It now logs the console too, whose `?next=` holds the attempted URL.
            let access_log = self.access_log.map(|l| l.redact_additional("next"));
            let mut redact = resolve_span_redact(self.span_redact.clone(), access_log.as_ref());
            // The span covers the console in every case, access log or not.
            if !redact.iter().any(|p| p == "next") {
                redact.push("next".to_owned());
            }
            let paths = self
                .span_redact_paths
                .clone()
                .or_else(|| access_log.as_ref().map(|l| l.redact_paths.clone()))
                .unwrap_or_default();
            let redact = crate::middleware::access_log::SpanRedact {
                query: redact,
                paths,
            };
            // One definition, shared with `Cli::mount_observability` —
            // see `access_log::mount_observability` for the ordering
            // rules and why they live in one place.
            crate::middleware::access_log::mount_observability(
                app,
                access_log,
                redact,
                self.request_id.clone(),
            )
        } else {
            app
        };
        #[cfg(feature = "_http_layers")]
        let app = match self.real_ip {
            Some(layer) => {
                use crate::middleware::real_ip::RealIpRouterExt as _;
                app.real_ip(layer)
            }
            None => app,
        };

        Ok(app)
    }

    /// The standard chain, path-prefix tenants on the apex, plus the
    /// opt-in header fallback.
    pub(crate) fn resolver(&self) -> ChainResolver {
        let chain = apex_resolver(&self.apex);
        match &self.header_resolver {
            Some(h) => chain.push(h.clone()),
            None => chain,
        }
    }

    /// How long [`Self::serve`] lets open connections finish after the
    /// stop signal. Default [`crate::server::shutdown::DEFAULT_DRAIN_TIMEOUT`].
    #[must_use]
    pub fn drain_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// A provisioning/migration run `running` with no event for this long
    /// is closed as failed at boot. Default
    /// [`crate::tenancy::provision_store::STALE_RUN_AFTER`] (1 h); keep it
    /// above your slowest silent step.
    #[must_use]
    pub fn stale_run_after(mut self, after: std::time::Duration) -> Self {
        self.stale_run_after = after;
        self
    }

    /// Run `jobs`' workers for every active tenant once the fleet is
    /// migrated, and stop them after the drain. Handlers reach them as
    /// `Extension<TenantJobs>`.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub fn tenant_jobs(mut self, jobs: crate::jobs::TenantJobs) -> Self {
        self.tenant_jobs = Some(jobs);
        self
    }

    /// [`Cli::tenant_tasks`](crate::manage::Cli::tenant_tasks).
    #[cfg(feature = "manage")]
    #[must_use]
    pub(crate) fn tenant_tasks(mut self, start: TenantTasksFn) -> Self {
        self.tenant_tasks = Some(start);
        self
    }

    /// The tenant job workers to start once the router is built.
    fn pending_jobs(&mut self) -> PendingJobs<DB> {
        PendingJobs {
            #[cfg(feature = "jobs-postgres")]
            jobs: self.tenant_jobs.take(),
            #[cfg(feature = "manage")]
            app: self.app_services.take(),
            #[cfg(feature = "manage")]
            tasks: self.tenant_tasks.take(),
            pools: Arc::clone(&self.pools),
        }
    }

    /// `run-server --apex`, which beats the apex `from_env` read.
    #[cfg(feature = "manage")]
    pub(crate) fn with_apex(mut self, apex: String) -> Self {
        self.apex_flag = Some(apex.clone());
        self.apex = apex;
        self
    }

    /// Bind first, run the boot fleet behind the boot gate (`/health` 200,
    /// `/ready` and every route 503), then `after` (the boot hooks) on the
    /// registry, then serve the app (6.11, 8.3). A shutdown signal stops
    /// the fleet after each tenant's unit in flight.
    ///
    /// # Errors
    /// A bind failure, the boot migrate, or [`Self::into_router`].
    #[cfg(feature = "manage")]
    pub(crate) async fn serve_after_fleet<H, Fut>(
        mut self,
        addr: &str,
        dir: std::path::PathBuf,
        mode: FleetBoot,
        options: crate::server::shutdown::ServeOptions,
        after: H,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        H: FnOnce(crate::sql::DbPool<DB>) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
    {
        self.report_small_pools(options);
        let drain = self.drain_timeout;
        let gate = crate::manage::boot_gate::BootGate::default();
        // Only `run-server` serves after a boot fleet.
        let listener = crate::server::bind_announced(
            addr,
            Some(&self.apex),
            crate::server::shutdown::AddrFrom::RunServer,
        )
        .await?;
        let port = listener.local_addr()?.port();
        let serving = tokio::spawn(crate::server::shutdown::serve_app(
            options,
            listener,
            gate.clone(),
            drain,
        ));
        let on_signal = crate::server::shutdown::StopOnSignal::listen();
        self.fleet.stop = Some(on_signal.flag());
        let booted = async {
            crate::tenancy::boot_checks(self.pools.as_ref()).await?;
            // The caller decided the engine: v2.
            match mode {
                FleetBoot::Migrate => self.migrate_fleet_v2(&dir).await?,
                FleetBoot::Wait => {
                    self.wait_for_fleet(&dir, &on_signal.flag()).await?;
                }
            }
            let mut b = self;
            // The migrator's pool is for boot only.
            if let Some((registry, _)) = b.migrator.take() {
                registry.close().await;
            }
            // Boot hooks see the migrated registry, before `/ready` opens.
            after(b.registry.clone())
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e })?;
            b.warn_email_gaps();
            let jobs = b.pending_jobs();
            let app = b.into_router().await?;
            jobs.start(app).await
        }
        .await;
        drop(on_signal);
        let jobs = match booted {
            Ok((app, jobs)) => {
                gate.open(BuiltRouter::new(app.layer(Extension(ListenerPort(port)))));
                jobs
            }
            Err(e) => {
                serving.abort();
                return Err(e);
            }
        };
        let served = serving.await;
        jobs.shutdown().await;
        served??;
        Ok(())
    }

    /// Hold until the registry and every tenant reach this binary's head,
    /// which another process applies, then park a tenant a later run leaves behind.
    #[cfg(feature = "manage")]
    fn wait_for_fleet<'a>(
        &'a self,
        dir: &'a std::path::Path,
        stop: &'a std::sync::atomic::AtomicBool,
    ) -> BoxFut<'a, Result<(), crate::tenancy::TenancyError>> {
        // Boxed: the boot future sits on a small test-thread stack.
        Box::pin(async move {
            let (pools, url) = self.migrator_pools();
            crate::migrate::v2::run::wait_for_head(
                stop,
                crate::migrate::v2::run::BOOT_WAIT_EVERY,
                || crate::tenancy::migrate_v2::fleet_behind(pools.as_ref(), dir, &url, &self.fleet),
            )
            .await
            .map_err(crate::tenancy::TenancyError::Migrate)?;
            self.pools.watch_maintenance();
            Ok(())
        })
    }

    /// `run-workers`: no listener but the probes, when `probe_addr` is set. Wait for the fleet when `wait` names the
    /// migrations dir, start the tenant workers and the app's queue, hold
    /// until a stop signal, then stop them.
    ///
    /// # Errors
    /// The boot checks, the wait, or a worker that cannot start.
    #[cfg(feature = "manage")]
    pub(crate) fn run_workers(
        self,
        wait: Option<(std::path::PathBuf, crate::tenancy::migrate_v2::FleetOptions)>,
        probe_addr: Option<String>,
    ) -> BoxFut<'static, Result<(), Box<dyn std::error::Error>>> {
        Box::pin(self.run_workers_inner(wait, probe_addr))
    }

    #[cfg(feature = "manage")]
    async fn run_workers_inner(
        mut self,
        wait: Option<(std::path::PathBuf, crate::tenancy::migrate_v2::FleetOptions)>,
        probe_addr: Option<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let on_signal = crate::server::shutdown::StopOnSignal::listen();
        let stop = on_signal.flag();
        let probes = crate::manage::workers::Probes::bind(probe_addr.as_deref()).await?;
        crate::tenancy::boot_checks_read_only(self.pools.as_ref()).await?;
        #[cfg(feature = "cache")]
        {
            let registry = self.pools.registry_pool();
            crate::manage::workers::refuse_registry_cache(crate::cache::shared(), &registry)
                .await?;
        }
        #[cfg(feature = "sse")]
        crate::manage::workers::refuse_registry_events(&self.pools.registry_pool()).await?;
        if let Some((dir, fleet)) = wait {
            self.fleet = fleet;
            self.fleet.stop = Some(stop.clone());
            self.wait_for_fleet(&dir, &stop).await?;
        }
        if let Some((registry, _)) = self.migrator.take() {
            registry.close().await;
        }
        let registry = self.pools.registry_pool();
        crate::tenancy::upgrade::refuse_old_registry(&registry).await?;
        let jobs = self.pending_jobs();
        let served = jobs.start(Router::new()).await?.1;
        let loops = served.pulses();
        crate::manage::workers::run_until_stopped(
            &stop,
            probes,
            registry,
            loops,
            served.shutdown(),
        )
        .await;
        Ok(())
    }

    /// Log the pools `options` cannot split between the cores.
    fn report_small_pools(&self, options: crate::server::shutdown::ServeOptions) {
        crate::server::pool_fit::warn_small_pool(options, &self.pools.registry_pool());
        crate::server::pool_fit::note_small_tenant_pools(options, self.pools.pool_config());
    }

    #[allow(clippy::unused_self)]
    fn warn_email_gaps(&self) {
        #[cfg(feature = "sso")]
        if crate::tenancy::login_field() == crate::auth::login_field::LoginField::Email {
            // Off the boot path: one slow tenant must not delay the bind.
            let pools = self.pools.clone();
            tokio::spawn(async move { crate::tenancy::login::warn_email_gaps(&pools).await });
        }
    }

    /// Assemble everything and bind.
    ///
    /// # Errors
    /// As [`Self::into_router`], plus a bind failure on `addr`.
    pub async fn serve(self, addr: &str) -> Result<(), Box<dyn std::error::Error>> {
        let options = crate::server::shutdown::ServeOptions::from_env()?;
        self.serve_from(addr, crate::server::shutdown::AddrFrom::Code, options)
            .await
    }

    /// [`Self::serve`], a bind failure worded for where `addr` came from.
    pub(crate) async fn serve_from(
        mut self,
        addr: &str,
        from: crate::server::shutdown::AddrFrom,
        options: crate::server::shutdown::ServeOptions,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Before the fleet or the registry is touched: tenant logins count on it.
        crate::auth::account_lockout::require_shared_on(&crate::env::Tier::current())?;
        self.report_small_pools(options);
        let drain = self.drain_timeout;
        let apex = self.apex.clone();
        self.warn_email_gaps();
        let jobs = self.pending_jobs();
        let app = self.into_router().await?;
        let listener = crate::server::bind_announced(addr, Some(&apex), from).await?;
        let app = tag_listener_port(app, &listener)?;
        let (app, jobs) = jobs.start(app).await?;
        let app = BuiltRouter::new(app);
        let served = crate::server::shutdown::serve_app(options, listener, app, drain).await;
        jobs.shutdown().await;
        served?;
        Ok(())
    }
}

/// `Cli::tenant_tasks`'s hook.
#[cfg(feature = "manage")]
pub(crate) type TenantTasksFn = Box<
    dyn FnOnce(
            crate::tenancy::TenantPoolsHandle,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send>,
        > + Send,
>;

/// [`Builder::tenant_jobs`] and the `Cli`'s queue before the server starts them.
struct PendingJobs<DB: TenantDb> {
    #[cfg(feature = "jobs-postgres")]
    jobs: Option<crate::jobs::TenantJobs>,
    #[cfg(feature = "manage")]
    app: Option<crate::manage::app_services::AppServices>,
    #[cfg(feature = "manage")]
    tasks: Option<TenantTasksFn>,
    #[cfg_attr(
        not(any(feature = "jobs-postgres", feature = "manage")),
        allow(dead_code)
    )]
    pools: Arc<TenantPools<DB>>,
}

impl<DB: TenantDb> PendingJobs<DB> {
    /// Start the workers and hand `app`'s handlers their `TenantJobs`, queue and mailer.
    async fn start(self, app: Router) -> Result<(Router, ServedJobs), Box<dyn std::error::Error>> {
        #[allow(unused_mut)]
        let mut app = app;
        #[allow(unused_mut)]
        let mut served = ServedJobs::default();
        #[cfg(feature = "jobs-postgres")]
        if let Some(jobs) = self.jobs {
            served.tenants = Some(jobs.start(Arc::clone(&self.pools)).await?);
            app = app.layer(Extension(jobs));
        }
        #[cfg(feature = "manage")]
        if let Some(services) = self.app {
            let registry = self.pools.registry_pool();
            match services.start(registry).await {
                Ok(mut running) => {
                    app = running.layer(app);
                    served.app = Some(running);
                }
                Err(e) => {
                    served.shutdown().await;
                    let e: Box<dyn std::error::Error> = e;
                    return Err(e);
                }
            }
        }
        // Last: a task may dispatch to the workers at once.
        #[cfg(feature = "manage")]
        if let Some(start) = self.tasks {
            let pools = crate::tenancy::TenantPoolsHandle::new(self.pools);
            if let Err(e) = start(pools).await {
                served.shutdown().await;
                let e: Box<dyn std::error::Error> = e;
                return Err(e);
            }
        }
        crate::observe::announce();
        Ok((app, served))
    }
}

/// A boxed future, so a caller's frame holds a pointer, not the state machine.
#[cfg(feature = "manage")]
type BoxFut<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + 'a>>;

/// Job workers a server runs; stopped after its drain.
#[derive(Default)]
struct ServedJobs {
    #[cfg(feature = "jobs-postgres")]
    tenants: Option<crate::jobs::TenantWorkers>,
    #[cfg(feature = "manage")]
    app: Option<crate::manage::app_services::RunningServices>,
}

impl ServedJobs {
    /// The loops `/health` of `run-workers` follows.
    #[cfg(feature = "manage")]
    fn pulses(&self) -> Vec<crate::server::shutdown::Pulse> {
        #[allow(unused_mut)]
        let mut loops = Vec::new();
        #[cfg(feature = "jobs-postgres")]
        loops.extend(self.tenants.as_ref().map(crate::jobs::TenantWorkers::pulse));
        loops
    }

    async fn shutdown(self) {
        // The scheduler feeds the queues: it stops first, then the app's queue, then the tenants'.
        #[cfg(feature = "manage")]
        if let Some(app) = self.app {
            app.stop().await;
        }
        #[cfg(feature = "jobs-postgres")]
        if let Some(workers) = self.tenants {
            workers.shutdown().await;
        }
    }
}

/// What a v2 tenancy server does with the fleet at boot.
#[cfg(feature = "manage")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FleetBoot {
    /// Migrate the registry and every tenant behind the boot gate.
    Migrate,
    /// Never migrate: hold the gate until the registry and every tenant
    /// reach this binary's head (another process migrates them).
    Wait,
}

/// The standard chain plus path-prefix tenants on the apex; `run-server` uses it too.
/// Whether `DB` can serve schema-mode tenants (Postgres only).
fn schema_tenants<DB: TenantDb>() -> bool {
    #[cfg(feature = "postgres")]
    if std::any::TypeId::of::<DB>() == std::any::TypeId::of::<sqlx::Postgres>() {
        return true;
    }
    false
}

/// Refuse uncached tenant pools under [`Builder::atomic_requests`]; warn on a
/// schema pool too small for one connection per concurrent write request.
fn check_atomic_requests(
    cfg: &crate::tenancy::TenantPoolsConfig,
    schema_tenants: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.max_cached_database_pools == 0 || (schema_tenants && cfg.max_cached_scoped_pools == 0) {
        return Err("atomic_requests needs cached tenant pools: set \
                    max_cached_scoped_pools and max_cached_database_pools above 0"
            .into());
    }
    if schema_tenants && cfg.scoped_pool_max_connections < 8 {
        tracing::warn!(
            target: "rustango::server",
            scoped_pool_max_connections = cfg.scoped_pool_max_connections,
            "atomic_requests holds one schema-tenant connection per write request: \
             raise scoped_pool_max_connections to 8 or more"
        );
    }
    Ok(())
}

pub(crate) fn apex_resolver(apex: &str) -> ChainResolver {
    ChainResolver::standard(apex.to_owned())
        .push(crate::tenancy::ApexPathPrefixResolver::new(apex.to_owned()))
}

/// Where a request's tenant lookup landed; the console's fallback reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Resolution {
    /// Under the path prefix of the tenant it resolves to.
    PrefixTenant,
    /// A tenant, not under its prefix.
    Tenant,
    /// No tenant: the only case the unresolved router may serve.
    None,
    /// The lookup failed; routes as if no fallback were set.
    Failed,
}

/// Marks a response from the console's fallback: no console route matched.
#[derive(Clone, Copy)]
struct ConsoleUnmatched;

/// Segments whose shadow check is answered or under way.
type ShadowChecked = std::sync::Mutex<std::collections::HashSet<String>>;

/// Check `path`'s first segment off the request: a slow registry never holds
/// a console response, `/health` and `/ready` included. One lookup per segment
/// at a time; a failed one frees it for the next request.
fn spawn_shadow_check(
    checked: &Arc<ShadowChecked>,
    path: &str,
    registry: &crate::sql::Pool,
) -> Option<tokio::task::JoinHandle<()>> {
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let prefix = format!("/{first}");
    let lock = |c: &ShadowChecked| {
        c.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(prefix.clone())
    };
    if !lock(checked) {
        return None;
    }
    let (checked, registry) = (checked.clone(), registry.clone());
    Some(tokio::spawn(async move {
        if !warn_if_shadowed(&prefix, &registry).await {
            checked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&prefix);
        }
    }))
}

/// Warn if a tenant's path prefix is the console segment `prefix`. `false`
/// when the lookup failed, so it is tried again.
async fn warn_if_shadowed(prefix: &str, registry: &crate::sql::Pool) -> bool {
    use crate::tenancy::OrgResolver as _;
    let Ok(probe) = axum::http::Request::builder().uri(prefix).body(()) else {
        return true;
    };
    let (parts, ()) = probe.into_parts();
    let Ok(tenant) = crate::tenancy::PathPrefixResolver
        .resolve(&parts, registry)
        .await
    else {
        return false;
    };
    if tenant.is_some() {
        tracing::warn!(
            target: "rustango::server",
            prefix = %prefix,
            "a tenant's path prefix is shadowed by an operator console route on the apex; \
             the console keeps it — give the tenant another prefix"
        );
    }
    true
}

/// Resolve `req`'s tenant, on the apex or on the tenant's host, and
/// whether it is under that tenant's path prefix.
pub(crate) async fn resolve(
    req: axum::http::Request<axum::body::Body>,
    resolver: &ChainResolver,
    registry: &crate::sql::Pool,
) -> (axum::http::Request<axum::body::Body>, Resolution) {
    use crate::tenancy::OrgResolver as _;
    let (mut parts, body) = req.into_parts();
    let registry = crate::tenancy::TenantRegistry::new(registry.clone());
    let found = resolver.resolve_shared_in(&parts, &registry).await;
    let mut prefix = None;
    let resolution = match &found {
        Ok(None) => Resolution::None,
        Ok(Some(org)) => {
            prefix = org
                .path_prefix
                .clone()
                .filter(|p| crate::http::local_path::path_is_under(parts.uri.path(), p));
            if prefix.is_some() {
                Resolution::PrefixTenant
            } else {
                Resolution::Tenant
            }
        }
        Err(e) => {
            tracing::debug!(target: "rustango::server", error = %e, "tenant lookup failed");
            Resolution::Failed
        }
    };
    // Layers further in read this answer instead of resolving again.
    let found = found.map_err(crate::tenancy::extractors::TenantRejection::from);
    crate::core::tenant::store_dispatched(&mut parts.extensions, found, prefix.as_deref());
    (axum::http::Request::from_parts(parts, body), resolution)
}

/// The request's schema-alias seed: the dispatched tenant. A schema-mode
/// tenant is named by its schema; a database-mode one by the pool its
/// extractors look up, so a handler that takes none is refused.
fn schema_seed(ext: &axum::http::Extensions) -> crate::sql::schema_alias::Seed {
    use crate::core::tenant::{DispatchedOrg, RequestPool};
    if !crate::sql::schema_alias::schema_aliases_configured() {
        return crate::sql::schema_alias::Seed::NoTenant;
    }
    match ext.get::<DispatchedOrg>().and_then(|d| d.0.own_schema()) {
        Some(schema) => crate::sql::schema_alias::Seed::Schema(schema.to_owned()),
        None => RequestPool::schema_seed(ext),
    }
}

/// A path-prefix tenant's app: its admin under the prefix, scoped like the
/// tenant app, else the tenant app. The app's own routes see the
/// tenant-relative path (`/about`, not `/acme/about`); `OriginalUri` and
/// `TenantPathPrefix` keep the prefix.
fn prefix_app(prefixed: Router, tenant_app: &BuiltRouter) -> Router {
    seeded(prefixed).fallback_service(tower::service_fn({
        let tenant_app = tenant_app.clone();
        move |req: axum::http::Request<axum::body::Body>| {
            let app = tenant_app.clone();
            async move { app.oneshot(strip_tenant_prefix(req)).await }
        }
    }))
}

/// `router` with each request scoped to its dispatched tenant, so bare
/// connections in it name that tenant's schemas.
fn seeded(router: Router) -> Router {
    router.layer(axum::middleware::from_fn(
        |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
            let seed = schema_seed(req.extensions());
            crate::sql::schema_alias::request_scope(seed, next.run(req))
        },
    ))
}

/// `req` with its [`crate::core::tenant::TenantPathPrefix`] cut from the path:
/// `/acme/about?x` → `/about?x`, `/acme` → `/`.
fn strip_tenant_prefix(
    mut req: axum::http::Request<axum::body::Body>,
) -> axum::http::Request<axum::body::Body> {
    let Some(prefix) = crate::core::tenant::TenantPathPrefix::get(req.extensions()) else {
        return req;
    };
    let uri = req.uri();
    let Some(rest) = uri.path().strip_prefix(prefix.as_str()) else {
        return req;
    };
    let path = if rest.is_empty() { "/" } else { rest };
    let pq = match uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_owned(),
    };
    if let Ok(stripped) = pq.parse::<axum::http::Uri>() {
        *req.uri_mut() = stripped;
    }
    req
}

/// Path-prefix tenants live on the apex, the console's origin: a script on a
/// tenant page can call the console with an operator's cookies. Warn once at boot.
async fn warn_if_prefix_tenants_share_the_console(registry: &crate::sql::Pool) {
    use crate::core::Column as _;
    use crate::sql::ExistsPool as _;
    let prefixed = crate::core::tenant::Org::objects()
        .where_(crate::core::tenant::Org::path_prefix.is_not_null())
        .exists(registry)
        .await;
    if prefixed.unwrap_or(false) {
        tracing::warn!(
            target: "rustango::server",
            "path-prefix tenants share the apex origin with the operator console, so a \
             script on a tenant page can act in the console as a signed-in operator; serve \
             tenants on their own hosts in production (docs/operator-console.md)"
        );
    }
}

/// Mark a request the console or the unresolved router serves: no tenant.
fn global(mut req: axum::http::Request<axum::body::Body>) -> axum::http::Request<axum::body::Body> {
    req.extensions_mut()
        .insert(crate::core::tenant::RequestTenant::Global);
    req
}

/// `r` with the handler timeout inside the body cap, as the api router has them.
#[cfg(feature = "_http_layers")]
fn limits(
    r: Router,
    body: Option<crate::middleware::body_limit::BodyLimitLayer>,
    timeout: Option<crate::middleware::request_timeout::RequestTimeoutLayer>,
) -> Router {
    use crate::middleware::body_limit::BodyLimitRouterExt as _;
    use crate::middleware::request_timeout::RequestTimeoutRouterExt as _;
    let r = match timeout {
        Some(t) => r.request_timeout(t),
        None => r,
    };
    match body {
        Some(l) => r.body_limit(l),
        None => r,
    }
}

/// `PortResolver` reads this, never the client-sent URI port.
fn tag_listener_port(app: Router, listener: &tokio::net::TcpListener) -> std::io::Result<Router> {
    Ok(app.layer(Extension(ListenerPort(listener.local_addr()?.port()))))
}

/// Build the axum router that claims every URL the tenant admin
/// is responsible for — admin proper under `routes.admin_url`, plus
/// the auth/static/brand surface that has to live at the top level.
///
/// All routes forward to a wrapper around the same `tenant_admin`
/// service. The service's `handle_request` does its own path-based
/// dispatch over the same `TenantPage` list, so a page it answers is
/// always claimed here. Everything else falls through to the user's
/// API router.
fn build_admin_routes(tenant_admin: &Router, routes: &crate::tenancy::RouteConfig) -> Router {
    use axum::routing::any;

    // Each `.route` call consumes its handler — `make` returns a
    // fresh closure-handler each time. The inner service is cheap
    // to clone (just an Arc-of-router under the hood).
    let tenant_admin = BuiltRouter::new(tenant_admin.clone());
    let make = || {
        let svc = tenant_admin.clone();
        move |req: axum::http::Request<axum::body::Body>| {
            let svc = svc.clone();
            async move {
                // A fresh request drops the outer router's path params,
                // which the inner `Path` extractors would otherwise see.
                let (parts, body) = req.into_parts();
                let mut builder = axum::http::Request::builder()
                    .method(&parts.method)
                    .uri(&parts.uri);
                for (k, v) in &parts.headers {
                    builder = builder.header(k, v);
                }
                let mut fresh = builder.body(body).expect("valid request");
                // Keep the client IP the login limits key on.
                let ext = fresh.extensions_mut();
                if let Some(ci) = parts
                    .extensions
                    .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                {
                    ext.insert(*ci);
                }
                #[cfg(feature = "_http_layers")]
                if let Some(ip) = parts
                    .extensions
                    .get::<crate::middleware::real_ip::TrustedRealIp>()
                {
                    ext.insert(*ip);
                }
                // For the custom admin views, as any other handler gets it.
                #[cfg(feature = "jobs-postgres")]
                if let Some(jobs) = parts.extensions.get::<crate::jobs::TenantJobs>() {
                    ext.insert(jobs.clone());
                }
                svc.oneshot(fresh)
                    .await
                    .unwrap_or_else(|_| unreachable!("Router is Infallible"))
            }
        }
    };

    // A set: two settings may name one address, and axum panics on a repeat.
    let mut mounts = std::collections::BTreeSet::new();
    let mut admin_at = |url: &str| {
        mounts.extend([
            url.to_owned(),
            format!("{url}/"),
            format!("{url}/{{*rest}}"),
        ]);
    };
    admin_at(&routes.admin_url);
    // Kept for apps with hard-coded links from before the friendly URLs.
    admin_at("/__admin");
    // Login, two-factor, SSO, assets: what `tenant_admin` answers elsewhere.
    mounts.extend(
        crate::tenancy::routes::TenantPage::ALL
            .iter()
            .map(|page| page.mount(routes).pattern()),
    );
    mounts
        .iter()
        .fold(Router::new(), |r, path| r.route(path, any(make())))
}

/// Whether `root` contains any `*.json` files at the top level. Used
/// to detect the single-dir shape of `Builder::migrate(dir)`
/// for back-compat — if a user passed the migrations dir itself,
/// rather than the project root, `discover_migration_dirs` finds
/// nothing but the dir clearly has migration files.
fn root_has_json_files(root: &std::path::Path) -> bool {
    let Ok(read) = std::fs::read_dir(root) else {
        return false;
    };
    read.filter_map(Result::ok)
        .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
}

/// The query params the request span redacts.
///
/// `explicit` is [`Builder::span_redact`]; `None` derives the list
/// from the access-log layer, and falls back to the defaults when
/// there is no layer.
///
/// A free function so the rule can be tested without a registry pool,
/// and so the precedence lives in one place rather than in whichever
/// setter ran last.
fn resolve_span_redact(
    explicit: Option<Vec<String>>,
    access_log: Option<&crate::middleware::access_log::AccessLogLayer>,
) -> Vec<String> {
    explicit
        .or_else(|| access_log.map(|l| l.redact_query_params.clone()))
        .unwrap_or_else(crate::middleware::access_log::default_redact_params)
}

#[cfg(all(test, feature = "sqlite"))]
pub(crate) mod resolver_tests {
    use super::*;
    use crate::core::tenant::Org;
    use crate::tenancy::OrgResolver as _;

    /// A SQLite registry holding org `acme`, and its URL.
    pub(crate) async fn registry() -> (tempfile::TempDir, crate::sql::SqlitePool, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let sq = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let pool = crate::sql::Pool::Sqlite(sq.clone());
        crate::testkit::create_tables_for::<Org>(&pool)
            .await
            .expect("orgs");
        let mut org = crate::testkit::org_with(|o| {
            o.slug = "acme".into();
            o.display_name = "acme".into();
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
        });
        org.insert(&pool).await.expect("insert org");
        (tmp, sq, url)
    }

    /// A tenant task gets the pools the server serves with, also when they
    /// were configured after it was registered; its error stops the start.
    #[cfg(feature = "manage")]
    #[tokio::test]
    async fn a_tenant_task_gets_the_servers_own_pools() {
        let (_tmp, sq, url) = registry().await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut b = Builder::<sqlx::Sqlite>::from_pool(sq.clone(), url.clone(), "localhost")
            .tenant_tasks(Box::new(move |pools| {
                Box::pin(async move {
                    tx.send(pools).expect("the test waits");
                    Ok(())
                })
            }))
            .tenant_pools(crate::tenancy::TenantPoolsConfig::default());
        let own = Arc::clone(b.pools());
        let _router = b.pending_jobs().start(Router::new()).await.expect("start");
        let pools = rx.await.expect("the task ran");
        let typed = pools.typed::<sqlx::Sqlite>().expect("SQLite tenants");
        assert!(Arc::ptr_eq(&own, &typed));
        let slugs = pools.active_tenants().await.expect("tenants");
        assert_eq!(slugs[0].slug, "acme");

        let mut b = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .tenant_tasks(Box::new(|_| Box::pin(async { Err("no broker".into()) })));
        let e = b.pending_jobs().start(Router::new()).await.err();
        assert_eq!(e.expect("refused").to_string(), "no broker");
    }

    /// Setters that rebuild the pools keep the migrated hooks, and the boot
    /// fleet on a migrator's own registry pool has them too.
    #[cfg(feature = "manage")]
    #[tokio::test]
    async fn the_migrated_hook_survives_later_setters() {
        let (_tmp, sq, url) = registry().await;
        let b = Builder::<sqlx::Sqlite>::from_pool(sq.clone(), url.clone(), "localhost")
            .on_tenant_migrated(|_| async { Ok(()) })
            .secrets(crate::tenancy::ChainSecretsResolver::standard())
            .tenant_pools(crate::tenancy::TenantPoolsConfig::default())
            .require_sealed_secrets()
            .migrate_through(sq, url);
        assert!(!b.pools().migrated_hooks().is_empty());
        assert!(!b.migrator_pools().0.migrated_hooks().is_empty());
    }

    /// The slug the builder's chain picks for `X-Org: acme` on an unknown host.
    pub(crate) async fn x_org_pick(
        b: &Builder<sqlx::Sqlite>,
        sq: &crate::sql::SqlitePool,
    ) -> Option<String> {
        let (parts, ()) = axum::http::Request::builder()
            .uri("/")
            .header("host", "shared.localhost")
            .header("x-org", "acme")
            .body(())
            .unwrap()
            .into_parts();
        let pool = crate::sql::Pool::Sqlite(sq.clone());
        b.resolver()
            .resolve(&parts, &pool)
            .await
            .expect("resolve")
            .map(|o| o.slug)
    }

    /// A registry whose org `acme` lives at `acme.localhost`, or no org.
    pub(crate) async fn hosted_registry(
        with_org: bool,
    ) -> (tempfile::TempDir, crate::sql::SqlitePool, String) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let sq = crate::sql::Pool::connect_sqlite(&url)
            .await
            .expect("connect");
        let pool = crate::sql::Pool::Sqlite(sq.clone());
        crate::testkit::create_tables_for::<Org>(&pool)
            .await
            .expect("orgs");
        if with_org {
            let mut org = crate::testkit::org_with(|o| {
                o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
                o.host_pattern = Some("acme.localhost".into());
            });
            org.insert(&pool).await.expect("insert org");
        }
        (tmp, sq, url)
    }

    pub(crate) async fn get(app: &Router, host: &str, path: &str) -> (u16, String) {
        let req = axum::http::Request::get(path)
            .header("host", host)
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// Names what served the request and whether the registry has tenants.
    pub(crate) fn setup_router() -> Router {
        Router::new().fallback(
            |Extension(reg): Extension<crate::tenancy::TenantRegistry>| async move {
                format!("unresolved:{}", reg.has_tenants().await.unwrap())
            },
        )
    }

    async fn app_with(sq: crate::sql::SqlitePool, url: String, fallback: bool) -> Router {
        let api = Router::new().route("/page", axum::routing::get(|| async { "tenant" }));
        let b = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(api)
            .with_health();
        let b = if fallback {
            b.unresolved_tenant(setup_router())
        } else {
            b
        };
        b.into_router().await.unwrap()
    }

    /// Unknown hosts and unserved apex paths reach the fallback; a
    /// tenant's host and the console's own routes never do.
    #[tokio::test]
    async fn unresolved_tenant_serves_only_unresolved_requests() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let app = app_with(sq, url, true).await;

        assert_eq!(
            get(&app, "acme.localhost", "/page").await,
            (200, "tenant".into())
        );
        assert_eq!(get(&app, "acme.localhost", "/nowhere").await.0, 404);
        let unresolved = (200, "unresolved:true".to_owned());
        assert_eq!(get(&app, "ghost.localhost", "/page").await, unresolved);
        assert_eq!(get(&app, "10.0.0.5:8080", "/").await, unresolved);
        assert_eq!(get(&app, "localhost", "/setup").await, unresolved);
        // The console keeps its login on the apex.
        let (status, body) = get(&app, "localhost", "/login").await;
        assert_eq!(status, 200);
        assert_ne!(body, unresolved.1);
        // A load balancer probing by IP still gets the health endpoint.
        let (status, body) = get(&app, "10.0.0.5:8080", "/health").await;
        assert_eq!(status, 200);
        assert_ne!(body, unresolved.1);
    }

    /// Framework errors on every branch use the format; the app's own
    /// 404 passes through.
    #[tokio::test]
    async fn every_branch_renders_framework_errors_in_the_format() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let api = Router::new()
            .route("/page", axum::routing::get(|| async { "tenant" }))
            .route(
                "/own",
                axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
            )
            .route(
                "/boom",
                axum::routing::get(|| async {
                    panic!("secret cause");
                    #[allow(unreachable_code)]
                    "never"
                }),
            );
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(api)
            .error_format(crate::http::error_format::ErrorFormat::ProblemDetails)
            .into_router()
            .await
            .unwrap();
        let problem = |host: &'static str, path: &'static str, status: u16| {
            let app = app.clone();
            async move {
                let (got, body) = get(&app, host, path).await;
                assert_eq!(got, status, "{host}{path}: {body}");
                let v: serde_json::Value = serde_json::from_str(&body).expect(&body);
                assert_eq!(v["type"], "about:blank", "{host}{path}");
                assert_eq!(v["status"], status, "{host}{path}");
                assert!(!body.contains("secret"), "{body}");
            }
        };
        // Tenant app, apex console fallback, panic guard.
        problem("acme.localhost", "/nowhere?secret=1", 404).await;
        problem("localhost", "/nowhere", 404).await;
        problem("acme.localhost", "/boom", 500).await;
        let req = axum::http::Request::post("/page")
            .header("host", "acme.localhost")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), 405);
        assert_eq!(res.headers()["allow"], "GET,HEAD");
        assert_eq!(res.headers()["content-type"], "application/problem+json");
        assert_eq!(
            get(&app, "acme.localhost", "/own").await,
            (404, String::new())
        );
    }

    /// An unresolved router with its own `/health` builds; health stays in front.
    #[tokio::test]
    async fn an_unresolved_router_with_its_own_health_builds() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let mine = Router::new()
            .route("/health", axum::routing::get(|| async { "mine" }))
            .route("/setup", axum::routing::get(|| async { "setup" }));
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .with_health()
            .unresolved_tenant(mine)
            .into_router()
            .await
            .unwrap();
        let (status, body) = get(&app, "10.0.0.5:8080", "/health").await;
        assert_eq!(status, 200);
        assert_ne!(body, "mine");
        assert_eq!(get(&app, "10.0.0.5:8080", "/ready").await.0, 200);
        assert_eq!(
            get(&app, "10.0.0.5:8080", "/setup").await,
            (200, "setup".into())
        );
    }

    /// Every host branch builds the app's route layers once, so a layer's
    /// state (a concurrency limit, say) is shared by every request.
    #[tokio::test]
    async fn every_branch_builds_its_layers_once() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let built = crate::server::shutdown::CountBuilds::default();
        let api = Router::new()
            .route("/page", axum::routing::get(|| async { "tenant" }))
            .layer(built.clone());
        let setup = setup_router().layer(built.clone());
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(api)
            .with_health()
            .unresolved_tenant(setup)
            .into_router()
            .await
            .unwrap();
        let hits = [
            ("acme.localhost", "/page"),
            ("ghost.localhost", "/page"),
            ("10.0.0.5:8080", "/health"),
        ];
        for (host, path) in hits {
            assert_eq!(get(&app, host, path).await.0, 200, "{host}{path}");
        }
        let once = built.count();
        for _ in 0..3 {
            for (host, path) in hits {
                assert_eq!(get(&app, host, path).await.0, 200, "{host}{path}");
            }
        }
        assert_eq!(built.count(), once, "layers rebuilt per request");
    }

    /// An extra-host row equal to the apex does not make the apex a tenant.
    #[tokio::test]
    async fn an_apex_host_row_does_not_resolve_the_apex() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let pool = crate::sql::Pool::Sqlite(sq.clone());
        crate::testkit::create_tables_for::<crate::tenancy::OrgHost>(&pool)
            .await
            .expect("org hosts");
        let mut row = crate::tenancy::OrgHost {
            id: crate::sql::Auto::Unset,
            org_id: 1,
            hostname: "localhost".into(),
            enabled: true,
            created_at: crate::sql::Auto::Unset,
        };
        row.insert(&pool).await.expect("apex row");
        let app = app_with(sq, url, true).await;
        assert_eq!(
            get(&app, "localhost", "/setup").await,
            (200, "unresolved:true".to_owned())
        );
    }

    /// Unset, routing is as before: an unknown host reaches the app's
    /// routes (where `Tenant` answers 404), an unserved apex path is a 404.
    #[tokio::test]
    async fn without_unresolved_tenant_routing_is_unchanged() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let app = app_with(sq, url, false).await;
        assert_eq!(
            get(&app, "ghost.localhost", "/page").await,
            (200, "tenant".into())
        );
        assert_eq!(get(&app, "ghost.localhost", "/nowhere").await.0, 404);
        assert_eq!(get(&app, "localhost", "/setup").await.0, 404);
    }

    /// A fresh install: the fallback sees an empty registry.
    #[tokio::test]
    async fn unresolved_tenant_sees_a_fresh_registry() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(false).await;
        let app = app_with(sq, url, true).await;
        assert_eq!(
            get(&app, "ghost.localhost", "/").await,
            (200, "unresolved:false".into())
        );
    }

    /// A probe by pod IP over plain HTTP reaches `/health` and `/ready`
    /// through the Host allowlist and the HTTPS redirect; nothing else does.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn health_probes_skip_the_host_check_and_https_redirect() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let api = Router::new().route("/page", axum::routing::get(|| async { "tenant" }));
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(api)
            .with_health()
            .allowed_hosts(crate::middleware::host_validation::AllowedHostsLayer::new(
                [".localhost"],
            ))
            .ssl_redirect(crate::middleware::ssl_redirect::SslRedirectLayer::new())
            .into_router()
            .await
            .unwrap();
        for path in ["/health", "/ready"] {
            assert_eq!(get(&app, "10.0.0.5:8080", path).await.0, 200, "{path}");
        }
        assert_eq!(get(&app, "10.0.0.5:8080", "/page").await.0, 400);
        assert_eq!(get(&app, "10.0.0.5:8080", "/health/x").await.0, 400);
        assert_eq!(get(&app, "acme.localhost", "/page").await.0, 301);
    }

    /// The apex serves a console route without a tenant lookup per request;
    /// a path the console does not serve is still looked up.
    #[tokio::test]
    async fn console_paths_skip_the_tenant_lookup() {
        use crate::tenancy::prefix_looked_up;
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(true).await;
        let registry = crate::sql::Pool::Sqlite(sq.clone());
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .into_router()
            .await
            .unwrap();
        let _ = get(&app, "localhost", "/login").await;
        // The once-per-segment shadow check may have looked it up; drop that.
        crate::tenancy::invalidate_org_cache();
        let _ = get(&app, "localhost", "/login").await;
        assert!(
            !prefix_looked_up(&registry, "/login"),
            "a console path was resolved"
        );
        let _ = get(&app, "localhost", "/no-such-tenant").await;
        assert!(prefix_looked_up(&registry, "/no-such-tenant"));
    }

    /// With the registry down, a path no console route serves is a 503: it may
    /// be a tenant's. A 404 would say it is not there.
    #[tokio::test]
    async fn an_unread_registry_is_a_503_not_a_404() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let tmp = tempfile::tempdir().unwrap();
        // No `rustango_orgs` table: every lookup fails.
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("e.db").display());
        let sq = crate::sql::SqlitePool::connect(&url).await.unwrap();
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .into_router()
            .await
            .unwrap();
        let (status, body) = get(&app, "localhost", "/acme/posts").await;
        assert_eq!(status, 503, "{body}");
    }

    /// A tenant row that cannot be read is a 500, and a resolver's "no such
    /// tenant" a 404: trying again helps neither.
    #[tokio::test]
    async fn a_failed_lookup_that_stays_is_not_a_503() {
        use crate::tenancy::{ChainResolver, OrgResolver, TenancyError};
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = hosted_registry(false).await;
        let pool = crate::sql::Pool::Sqlite(sq.clone());
        let mut org = crate::testkit::org_with(|o| {
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.path_prefix = Some("/acme".into());
        });
        org.insert(&pool).await.unwrap();
        let bad = "UPDATE rustango_orgs SET storage_mode = 'nope'";
        crate::sql::raw_execute_pool(bad, vec![], &pool)
            .await
            .unwrap();
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .into_router()
            .await
            .unwrap();
        let (status, body) = get(&app, "localhost", "/acme/posts").await;
        assert_eq!(status, 500, "{body}");

        struct Refuses;
        #[async_trait::async_trait]
        impl OrgResolver for Refuses {
            async fn resolve(
                &self,
                _: &axum::http::request::Parts,
                _: &crate::sql::Pool,
            ) -> Result<Option<Org>, TenancyError> {
                Err(TenancyError::Resolution("no such customer".into()))
            }
        }
        let chain = ChainResolver::new().push(Refuses);
        let req = axum::http::Request::new(axum::body::Body::empty());
        let (req, found) = super::resolve(req, &chain, &pool).await;
        assert_eq!(found, super::Resolution::Failed);
        let sent = crate::core::tenant::refusal(req.extensions());
        assert_eq!(sent.status(), 404);
    }

    /// A failed lookup leaves the segment unchecked, so a later request retries.
    #[tokio::test]
    async fn a_failed_shadow_lookup_is_retried() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let tmp = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            tmp.path().join("empty.db").display()
        );
        // No `rustango_orgs` table: every lookup fails.
        let registry = crate::sql::Pool::connect(&url).await.unwrap();
        let checked: Arc<ShadowChecked> = Arc::default();
        let task = spawn_shadow_check(&checked, "/login/x", &registry).expect("a lookup");
        task.await.unwrap();
        assert!(checked.lock().unwrap().is_empty());
        let (_tmp, sq, _) = hosted_registry(false).await;
        let answered = crate::sql::Pool::Sqlite(sq);
        let task = spawn_shadow_check(&checked, "/login", &answered).expect("a retry");
        task.await.unwrap();
        assert!(checked.lock().unwrap().contains("/login"));
        // Answered once: never looked up again.
        assert!(spawn_shadow_check(&checked, "/login", &answered).is_none());
    }

    /// A hung shadow lookup never holds a console response, `/health` included.
    #[tokio::test]
    async fn a_hung_shadow_lookup_does_not_delay_the_console() {
        use std::time::Duration;
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, _, url) = hosted_registry(true).await;
        let sq = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(60))
            .connect(&url)
            .await
            .unwrap();
        let app = Builder::<sqlx::Sqlite>::from_pool(sq.clone(), url, "localhost")
            .with_health()
            .into_router()
            .await
            .unwrap();
        // The registry's one connection is taken, so every lookup waits.
        let held = sq.acquire().await.unwrap();
        let res = tokio::time::timeout(Duration::from_secs(5), get(&app, "localhost", "/health"));
        let res = res.await;
        drop(held);
        assert_eq!(res.expect("the response waited on the lookup").0, 200);
    }

    /// Without `.header_resolver()` a client `X-Org` picks no tenant.
    #[tokio::test]
    async fn x_org_is_ignored_unless_opted_in() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = registry().await;
        let plain = Builder::<sqlx::Sqlite>::from_pool(sq.clone(), url.clone(), "localhost");
        assert_eq!(x_org_pick(&plain, &sq).await, None);
        let opted = Builder::<sqlx::Sqlite>::from_pool(sq.clone(), url, "localhost")
            .header_resolver(HeaderResolver::default());
        assert_eq!(x_org_pick(&opted, &sq).await.as_deref(), Some("acme"));
    }

    /// On the prod tier a header resolver with no allow list does not boot.
    #[tokio::test]
    async fn an_open_header_resolver_does_not_boot_on_prod() {
        let mut env = crate::error::test_env::lock();
        env.set("RUSTANGO_ENV", "prod");
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = registry().await;
        let err = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .header_resolver(HeaderResolver::default())
            .into_router()
            .await
            .err()
            .expect("an open header resolver must not boot on prod");
        assert!(
            matches!(
                err.downcast_ref::<crate::tenancy::TenancyError>(),
                Some(crate::tenancy::TenancyError::OpenHeaderResolver { .. })
            ),
            "{err}"
        );
    }

    /// On the prod tier a per-process lockout serves no tenant logins.
    #[tokio::test]
    async fn a_per_process_lockout_does_not_serve_on_prod() {
        let mut env = crate::error::test_env::lock();
        env.set("RUSTANGO_ENV", "prod");
        let (_tmp, sq, url) = registry().await;
        let b = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost");
        let err = b
            .serve("127.0.0.1:0")
            .await
            .expect_err("a per-process lockout must not serve on prod");
        assert!(err.to_string().contains("account lockout"), "{err}");
    }

    /// One request through a Builder router; status and body.
    #[cfg(feature = "template_views")]
    async fn send(app: &Router, req: axum::http::Request<axum::body::Body>) -> (u16, String) {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[cfg(feature = "template_views")]
    fn html(method: &str, host: &str, path: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", host)
            .header("accept", "text/html")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("username=a&password=b"))
            .unwrap()
    }

    /// Mounted outermost, the error pages dress what the framework makes:
    /// unknown paths and hosts, the login's CSRF 403 and a panic.
    #[cfg(feature = "template_views")]
    #[tokio::test]
    async fn builder_error_pages_dress_framework_errors() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = registry().await;
        let api = Router::new().route(
            "/boom",
            axum::routing::get(|| async {
                if std::hint::black_box(true) {
                    panic!("boom password=hunter2");
                }
                "unreachable"
            }),
        );
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(api)
            .error_pages(crate::http::error_pages::ErrorPagesLayer::new())
            .into_router()
            .await
            .unwrap();
        let page = |body: &str| body.contains("<!doctype html>");

        let (status, body) = send(&app, html("GET", "localhost", "/nowhere")).await;
        assert_eq!(status, 404);
        assert!(page(&body) && body.contains("/nowhere"), "apex: {body}");

        let (status, body) = send(&app, html("GET", "ghost.localhost", "/nowhere")).await;
        assert_eq!(status, 404);
        assert!(page(&body), "unknown host: {body}");

        let (status, body) = send(&app, html("POST", "acme.localhost", "/login")).await;
        assert_eq!(status, 403);
        assert!(
            page(&body) && body.contains("CSRF token missing or mismatched"),
            "csrf: {body}"
        );

        let (status, body) = send(&app, html("GET", "acme.localhost", "/boom")).await;
        assert_eq!(status, 500);
        assert!(page(&body) && !body.contains("hunter2"), "panic: {body}");
    }

    /// With nothing set, a page load gets the page on every branch; the same
    /// request from a script keeps the error format.
    #[cfg(feature = "template_views")]
    #[tokio::test]
    async fn page_loads_get_error_pages_by_default() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = registry().await;
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(Router::new())
            .into_router()
            .await
            .unwrap();
        for (method, host, path) in [
            ("GET", "localhost", "/nowhere"),
            ("GET", "acme.localhost", "/nowhere"),
            ("POST", "acme.localhost", "/login"),
        ] {
            let (_, page) = send(&app, html(method, host, path)).await;
            assert!(page.contains("<!doctype html>"), "{host}{path}: {page}");
            let mut script = html(method, host, path);
            script
                .headers_mut()
                .insert("sec-fetch-mode", "cors".parse().unwrap());
            let (_, body) = send(&app, script).await;
            assert!(!body.contains("<!doctype html>"), "{host}{path}: {body}");
        }
    }

    /// Turned off: no page; the 404 and 403 are in the error format.
    #[cfg(feature = "template_views")]
    #[tokio::test]
    async fn without_error_pages_errors_use_the_error_format() {
        let _iso = crate::tenancy::isolated_resolver().await;
        let (_tmp, sq, url) = registry().await;
        let app = Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
            .api(Router::new())
            .error_pages(None)
            .into_router()
            .await
            .unwrap();
        let code = |body: &str| {
            let v: serde_json::Value = serde_json::from_str(body).expect(body);
            v["error"].as_str().unwrap_or_default().to_owned()
        };
        let (status, body) = send(&app, html("GET", "acme.localhost", "/nowhere")).await;
        assert_eq!((status, code(&body).as_str()), (404, "not_found"));
        let (status, body) = send(&app, html("POST", "acme.localhost", "/login")).await;
        assert_eq!((status, code(&body).as_str()), (403, "csrf_failed"));
        assert!(body.contains("CSRF token missing or mismatched"), "{body}");
    }

    /// Handlers see the port the listener accepted on.
    #[tokio::test]
    async fn served_router_carries_the_listener_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = Router::new().route(
            "/",
            axum::routing::get(|p: Option<Extension<ListenerPort>>| async move {
                p.map_or(String::new(), |Extension(ListenerPort(n))| n.to_string())
            }),
        );
        let app = tag_listener_port(app, &listener).unwrap();
        let resp = app
            .oneshot(axum::http::Request::new(axum::body::Body::empty()))
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
        let want = listener.local_addr().unwrap().port().to_string();
        assert_eq!(&body[..], want.as_bytes());
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod secrets_tests {
    use super::Builder;

    struct Fixed;

    #[async_trait::async_trait]
    impl crate::tenancy::SecretsResolver for Fixed {
        async fn resolve(&self, _: &str) -> Result<String, crate::tenancy::SecretsError> {
            Ok("fixed".into())
        }
    }

    fn builder() -> Builder<sqlx::Sqlite> {
        let pool = crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy");
        Builder::from_pool(pool, "sqlite::memory:", "localhost")
    }

    /// A built server opens `env://` references, before and after
    /// `tenant_pools` rebuilds the pool set.
    #[tokio::test]
    async fn the_default_resolver_reads_env_references() {
        let path = std::env::var("PATH").expect("PATH");
        let b = builder();
        assert_eq!(b.pools().resolve_secret("env://PATH").await.unwrap(), path);
        let b = b.tenant_pools(crate::tenancy::TenantPoolsConfig::default());
        assert_eq!(b.pools().resolve_secret("env://PATH").await.unwrap(), path);
    }

    #[tokio::test]
    async fn a_custom_resolver_survives_tenant_pools() {
        let b = builder()
            .secrets(Fixed)
            .tenant_pools(crate::tenancy::TenantPoolsConfig::default());
        assert_eq!(b.pools().resolve_secret("x").await.unwrap(), "fixed");
    }

    /// Every page `tenant_admin` answers wins over the app's own router, at
    /// default, legacy, custom and path-prefix addresses.
    #[tokio::test]
    async fn every_tenant_page_is_mounted_in_front_of_the_app() {
        use crate::tenancy::{routes::TenantPage, RouteConfig};
        use tower::ServiceExt as _;
        let custom = RouteConfig::default()
            .with_login_url("/sign-in".into())
            .with_account_totp_url("/me/two-factor".into())
            // On the admin's own assets: a repeat is mounted once.
            .with_static_url("/admin".into());
        for (mounts, routes) in [
            (RouteConfig::default(), RouteConfig::default()),
            (RouteConfig::legacy(), RouteConfig::legacy()),
            (custom.clone(), custom),
            (
                RouteConfig::default().under_prefix("/{prefix}"),
                RouteConfig::default().under_prefix("/acme"),
            ),
        ] {
            let admin = axum::Router::new().fallback(|| async { "admin" });
            let app = axum::Router::new()
                .fallback(|| async { "app" })
                .merge(super::build_admin_routes(&admin, &mounts));
            let body = |path: String| {
                let app = app.clone();
                async move {
                    let req = axum::http::Request::get(&path)
                        .body(axum::body::Body::empty())
                        .unwrap();
                    let resp = app.oneshot(req).await.unwrap();
                    let bytes = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
                    String::from_utf8(bytes.to_vec()).unwrap()
                }
            };
            for page in TenantPage::ALL {
                let path = page.mount(&routes).pattern().replace("{*rest}", "x/y");
                assert_eq!(body(path.clone()).await, "admin", "{page:?} at {path}");
            }
            assert_eq!(body(format!("{}/posts", routes.admin_url)).await, "admin");
            assert_eq!(body("/about".into()).await, "app");
        }
    }

    /// The impersonation TTL env var reaches the routes the server builds
    /// with, and a bad value stops it instead of running on the default.
    #[tokio::test]
    async fn impersonation_ttl_env_is_read_and_checked() {
        const VAR: &str = crate::tenancy::routes::IMPERSONATION_TTL_ENV;
        let mut g = crate::error::test_env::lock();
        for bad in ["abc", "0", "-5"] {
            g.set(VAR, bad);
            let err = builder().into_router().await.err().map(|e| e.to_string());
            assert!(
                err.as_deref().is_some_and(|e| e.contains(VAR)),
                "{bad}: {err:?}"
            );
        }
        g.set(VAR, "900");
        let routes = crate::tenancy::RouteConfig::default().with_env_overrides();
        g.remove(VAR);
        assert_eq!(routes.unwrap().impersonation_ttl.as_secs(), 900);
        let routes = crate::tenancy::RouteConfig::default().with_env_overrides();
        assert_eq!(routes.unwrap().impersonation_ttl.as_secs(), 60 * 60);
    }

    #[tokio::test]
    async fn require_sealed_survives_rebuilds() {
        let b = builder()
            .require_sealed_secrets()
            .secrets(Fixed)
            .tenant_pools(crate::tenancy::TenantPoolsConfig::default());
        assert!(b.pools().secrets().requires_sealed());
    }
}

#[cfg(test)]
mod strip_prefix_tests {
    use axum::body::Body;
    use axum::http::Request;

    fn stripped(uri: &str, prefix: Option<&str>) -> String {
        let mut req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let org = crate::testkit::org_with(|o| o.slug = "acme".into());
        crate::core::tenant::store_dispatched(
            req.extensions_mut(),
            Ok(Some(std::sync::Arc::new(org))),
            prefix,
        );
        super::strip_tenant_prefix(req).uri().to_string()
    }

    #[test]
    fn the_prefix_comes_off_and_the_query_stays() {
        assert_eq!(stripped("/acme/about?x=1", Some("/acme")), "/about?x=1");
        assert_eq!(stripped("/acme", Some("/acme/")), "/");
        assert_eq!(stripped("/acme/", Some("/acme")), "/");
        assert_eq!(stripped("/acme/about", None), "/acme/about");
    }
}

/// A path-prefix tenant's admin and app both run in its request scope; a
/// schema tenant is named by its schema, with no pool looked up.
#[cfg(test)]
mod seed_tests {
    use super::{prefix_app, seeded};
    use crate::sql::schema_alias::{test_rule::warehouse, NoTenant};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn a_prefix_tenants_admin_names_its_schema() {
        let _r = warehouse(NoTenant::Error).await;
        let names = || async {
            crate::sql::tenant_schema("warehouse", &crate::sql::CurrentTask)
                .unwrap_or_else(|e| e.to_string())
        };
        let admin = axum::Router::new().route("/{prefix}/admin", axum::routing::get(names));
        let app = seeded(axum::Router::new().route("/about", axum::routing::get(names)));
        let routed = prefix_app(admin, &crate::server::shutdown::BuiltRouter::new(app));
        for path in ["/acme/admin", "/acme/about"] {
            let mut req = Request::builder().uri(path).body(Body::empty()).unwrap();
            let org = crate::testkit::org_with(|o| {
                o.slug = "acme".into();
                o.storage_mode = crate::core::tenant::StorageMode::Schema;
                o.schema_name = Some("app_aaaaaaaaaaaa_web".into());
            });
            crate::core::tenant::store_dispatched(
                req.extensions_mut(),
                Ok(Some(std::sync::Arc::new(org))),
                Some("/acme"),
            );
            let res = routed.clone().oneshot(req).await.unwrap();
            let body = axum::body::to_bytes(res.into_body(), 1 << 16)
                .await
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&body),
                "app_aaaaaaaaaaaa_dw",
                "{path} did not name the dispatched schema tenant"
            );
        }
    }
}

#[cfg(test)]
mod span_redact_tests {
    use super::resolve_span_redact;
    use crate::middleware::access_log::{default_redact_params, AccessLogLayer};

    fn layer_with(name: &str) -> AccessLogLayer {
        let mut l = AccessLogLayer::default();
        l.redact_query_params.push(name.to_owned());
        l
    }

    /// With no explicit list, the span takes the access log's — which
    /// is what the span did before `span_redact` existed.
    ///
    /// Defaulting the field to `default_redact_params()` instead made
    /// a hand-built `Builder` drop a configured name unless the caller
    /// also remembered the setter: redacted in the access-log event
    /// and in clear text on the span, same request.
    #[test]
    fn without_an_explicit_list_the_span_follows_the_access_log() {
        let got = resolve_span_redact(None, Some(&layer_with("invite_token")));
        assert!(
            got.iter().any(|p| p == "invite_token"),
            "the configured name must reach the span: {got:?}"
        );
        assert!(
            got.iter().any(|p| p == "password"),
            "and the defaults it extends must survive: {got:?}"
        );
    }

    /// No layer at all — `[logging] access_log = false` — still gets
    /// the defaults rather than an empty list.
    #[test]
    fn with_no_access_log_the_span_gets_the_defaults() {
        assert_eq!(resolve_span_redact(None, None), default_redact_params());
    }

    /// An explicit list wins over the layer, so the span can redact
    /// something the access log does not.
    #[test]
    fn an_explicit_list_overrides_the_access_log() {
        let got = resolve_span_redact(
            Some(vec!["only_this".to_owned()]),
            Some(&layer_with("invite_token")),
        );
        assert_eq!(got, vec!["only_this".to_owned()]);
    }
}

#[cfg(all(test, feature = "postgres"))]
mod from_env_tests {
    use super::Builder;

    /// A bad database env is the error, not a connect to a built-in URL.
    #[tokio::test]
    async fn a_bad_database_env_is_the_error() {
        let mut g = crate::error::test_env::lock();
        g.remove("DATABASE_URL");
        g.set("DB_DRIVER", "oracle");
        let got = Builder::<sqlx::Postgres>::from_env().await;
        drop(g);
        let Err(e) = got else {
            panic!("connected despite DB_DRIVER=oracle");
        };
        assert!(e.to_string().contains("oracle"), "{e}");
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod prefix_tests {
    use super::*;
    use crate::tenancy::branding;
    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode};

    /// The builder's router on `apex.test` with one tenant at `/acme`.
    async fn prefix_app(
        logo_path: Option<String>,
    ) -> (axum::Router, crate::sql::Pool, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let registry = crate::sql::SqlitePool::connect(&url).await.unwrap();
        let builder = Builder::<sqlx::Sqlite>::from_pool(registry, url.clone(), "apex.test");
        let pools = builder.pools().clone();
        let migrations = tmp.path().join("migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        let mut buf: Vec<u8> = Vec::new();
        crate::tenancy::manage::run_with_writer(
            pools.as_ref(),
            &url,
            &migrations,
            vec!["migrate-registry".to_owned()],
            &mut buf,
        )
        .await
        .expect("migrate-registry");
        // Provisioned: a tenant pool never creates its file.
        std::fs::File::create(tmp.path().join("t.db")).unwrap();
        let tenant_url = format!("sqlite://{}?mode=rwc", tmp.path().join("t.db").display());
        let mut org = crate::core::tenant::Org::new("pfx-acme");
        org.display_name = "Acme".into();
        org.backend_kind = crate::core::tenant::BackendKind::Sqlite;
        org.database_url = Some(tenant_url);
        org.path_prefix = Some("/acme".into());
        org.logo_path = logo_path;
        org.insert(&pools.registry_pool()).await.unwrap();
        let registry = pools.registry_pool();
        (builder.into_router().await.unwrap(), registry, tmp)
    }

    async fn get(app: &axum::Router, path: &str) -> Response<Body> {
        let req = Request::builder()
            .uri(path)
            .header("host", "apex.test")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    /// A path-prefix tenant is reached at `<apex>/<prefix>`, not the console.
    #[tokio::test]
    async fn a_path_prefix_tenant_is_served_on_the_apex() {
        let (app, registry, _tmp) = prefix_app(None).await;
        let req = Request::builder()
            .uri("/acme/admin")
            .header("host", "apex.test")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            resp.status().is_redirection() && location.starts_with("/acme/"),
            "{} -> {location:?}",
            resp.status()
        );

        // The console keeps its own route; an unknown segment is looked up
        // once and cached as a miss. A console segment is looked up too, off
        // the request, by the shadow check.
        let login = get(&app, "/login").await;
        assert_eq!(login.status(), StatusCode::OK, "the console's sign-in page");
        let _ = get(&app, "/no-such-tenant").await;
        assert!(crate::tenancy::prefix_looked_up(
            &registry,
            "/no-such-tenant"
        ));
    }

    /// A prefix tenant's links back to the apex use the server's apex.
    #[tokio::test]
    async fn a_path_prefix_tenant_links_to_the_server_apex() {
        let (app, _registry, _tmp) = prefix_app(None).await;
        let req = Request::builder()
            .method("POST")
            .uri("/acme/admin/__end-impersonation")
            .header("host", "apex.test")
            .header("cookie", "rustango_csrf=t0k3n")
            .header("x-csrf-token", "t0k3n")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            location.ends_with("://apex.test/orgs"),
            "{} -> {location:?}",
            resp.status()
        );
    }

    /// The logo the prefix tenant's sign-in page links loads on the apex.
    #[tokio::test]
    async fn a_path_prefix_tenants_logo_loads_on_the_apex() {
        let mut env = crate::error::test_env::lock();
        let brand = tempfile::tempdir().unwrap();
        env.set(branding::BRAND_STORAGE_ROOT_ENV, brand.path());
        let logo = branding::save_brand_asset(
            "pfx-acme",
            branding::BrandAssetKind::Logo,
            b"\x89PNG\r\n\x1a\n",
            Some("image/png"),
            &branding::default_brand_storage(),
        )
        .await
        .expect("save logo");
        let (app, _registry, _tmp) = prefix_app(Some(logo)).await;
        drop(env);

        let resp = get(&app, "/acme/login").await;
        let html = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let html = String::from_utf8_lossy(&html);
        let src = html
            .split('"')
            .find(|s| s.contains("/_brand/"))
            .expect("logo linked");
        assert!(src.starts_with("/acme/_brand/pfx-acme/"), "{src}");
        assert_eq!(get(&app, src).await.status(), StatusCode::OK, "GET {src}");
    }
}
