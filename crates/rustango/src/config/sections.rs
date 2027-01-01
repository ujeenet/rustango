//! Typed section structs that the loader fills in.
//!
//! Every section is `#[serde(default)]` so missing TOML keys fall back
//! to their `Default::default()`. New fields can be added without
//! breaking older config files.

use super::NoTenant;
use crate::auth::login_field::LoginField;
use crate::server::docs_link::DocsLink;
#[cfg(all(feature = "manage", feature = "tenancy"))]
use crate::sql::schema_alias::SchemaAliasRule;
use crate::sql::PoolTuning;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::PathBuf;
use std::time::Duration;

/// The whole config. Every section is optional and falls back to its
/// `Default`. The loader fills it from `config/default.toml`, then
/// `config/{env}_settings.toml`, then `RUSTANGO__*` env vars.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct Settings {
    /// `[database]`: connection URL, pool sizing, TLS.
    pub database: DatabaseSettings,

    /// `[admin]`: which tables the admin shows, and branding.
    pub admin: AdminSettings,

    /// `[tenancy]`: apex domain and secrets resolver style.
    pub tenancy: TenancySettings,

    /// `[cache]`: which cache backend to use.
    pub cache: CacheSettings,

    /// `[jobs]`: background job runner.
    pub jobs: JobsSettings,

    /// `[workers]`: the `run-workers` process.
    pub workers: WorkersSettings,

    /// `[mail]`: mailer.
    pub mail: MailSettings,

    /// `[server]`: HTTP bind address and request timeout.
    pub server: ServerSettings,

    /// `[auth]`: JWT lifetimes, password hashing cost, lockout.
    pub auth: AuthSettings,

    /// `[brand]`: display strings for the admin and operator console.
    pub brand: BrandSettings,

    /// `[theme]`: the project's stylesheet loaded after the built-in theme.
    pub theme: ThemeSettings,

    /// `[security]`: headers preset, CSP, allowed CORS origins.
    pub security: SecuritySettings,

    /// `[routes]`: URL prefixes for login, admin, audit, static files
    /// and the rest, so a project need not set them up in code.
    pub routes: RoutesSettings,

    /// `[audit]`: retention and redaction policy.
    pub audit: AuditSettings,

    /// `[logging]`: level filter, pretty or JSON output, optional
    /// rolling file. Unset fields keep the `logging::Setup` defaults.
    pub logging: LoggingSettings,

    /// `[i18n]`: default language, supported languages and locale
    /// paths. User-wired: only [`crate::i18n::Translator::from_settings`]
    /// reads it, and the framework never calls that.
    pub i18n: I18nSettings,

    /// `[mcp]`: Model Context Protocol server. Does nothing unless
    /// the `mcp` feature is compiled in.
    pub mcp: McpSettings,

    /// `[storage]`: named file storage disks. User-wired: only
    /// `storage::StorageRegistry::from_settings` reads it.
    pub storage: StorageSettings,

    /// `[errors]`: HTML error pages. Off unless `enabled = true`.
    pub errors: ErrorsSettings,

    /// `[migrate]`: engine v2 migrate behaviour.
    pub migrate: MigrateSettings,
}

with_setters!(Settings {
    with_database => database: DatabaseSettings,
    with_admin => admin: AdminSettings,
    with_tenancy => tenancy: TenancySettings,
    with_cache => cache: CacheSettings,
    with_jobs => jobs: JobsSettings,
    with_workers => workers: WorkersSettings,
    with_mail => mail: MailSettings,
    with_server => server: ServerSettings,
    with_auth => auth: AuthSettings,
    with_brand => brand: BrandSettings,
    with_theme => theme: ThemeSettings,
    with_security => security: SecuritySettings,
    with_routes => routes: RoutesSettings,
    with_audit => audit: AuditSettings,
    with_logging => logging: LoggingSettings,
    with_i18n => i18n: I18nSettings,
    with_mcp => mcp: McpSettings,
    with_storage => storage: StorageSettings,
    with_errors => errors: ErrorsSettings,
    with_migrate => migrate: MigrateSettings,
});

/// The first of the two that holds text: a blank value counts as unset.
#[cfg(feature = "admin")]
fn first_set<'s>(own: &'s Option<String>, fallback: &'s Option<String>) -> Option<&'s str> {
    [own, fallback]
        .into_iter()
        .filter_map(Option::as_deref)
        .find(|t| !t.trim().is_empty())
}

impl Settings {
    /// `admin.url_prefix`, else `routes.admin_url`, without a trailing slash.
    #[cfg(any(feature = "admin", feature = "manage"))]
    pub(crate) fn admin_prefix(&self) -> Option<&str> {
        self.admin
            .url_prefix
            .as_deref()
            .or(self.routes.admin_url.as_deref())
            .map(|p| p.trim_end_matches('/'))
    }

    /// `[admin] title`, else `[brand] name`.
    #[cfg(feature = "admin")]
    pub(crate) fn admin_title(&self) -> Option<&str> {
        first_set(&self.admin.title, &self.brand.name)
    }

    /// `[admin] subtitle`, else `[brand] tagline`.
    #[cfg(feature = "admin")]
    pub(crate) fn admin_subtitle(&self) -> Option<&str> {
        first_set(&self.admin.subtitle, &self.brand.tagline)
    }

    /// `[admin] logo_url`, else `[brand] logo_url`.
    #[cfg(feature = "admin")]
    pub(crate) fn admin_logo_url(&self) -> Option<&str> {
        first_set(&self.admin.logo_url, &self.brand.logo_url)
    }

    /// `[admin] theme_mode`, else `[brand] theme_mode`.
    #[cfg(feature = "admin")]
    pub(crate) fn admin_theme_mode(&self) -> Option<&str> {
        first_set(&self.admin.theme_mode, &self.brand.theme_mode)
    }

    /// The cargo features compiled into this build. Handy on version
    /// pages and in deploy audits, for example to spot that a prod
    /// binary lacks `oauth2` before the login button 500s. The list
    /// comes from `#[cfg(feature = …)]`, so it shows what is really
    /// linked, not what a `Cargo.toml` asks for.
    #[must_use]
    pub fn detected_features() -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        macro_rules! feat {
            ($name:literal) => {
                #[cfg(feature = $name)]
                out.push($name);
            };
        }
        feat!("postgres");
        feat!("mysql");
        feat!("sqlite");
        feat!("tenancy");
        feat!("admin");
        feat!("manage");
        feat!("config");
        feat!("forms");
        feat!("serializer");
        feat!("cache");
        feat!("signals");
        feat!("email");
        feat!("storage");
        feat!("storage-s3");
        feat!("storage-azure");
        feat!("azure-identity");
        feat!("scheduler");
        feat!("secrets");
        feat!("totp");
        feat!("webhook");
        feat!("webhook-delivery");
        feat!("api_keys");
        feat!("passwords");
        feat!("signed_url");
        feat!("notifications");
        feat!("jobs");
        feat!("jobs-postgres");
        feat!("auth_flows");
        feat!("sse");
        feat!("websocket");
        feat!("oauth2");
        feat!("http-client");
        feat!("compression");
        feat!("openapi");
        feat!("csp-nonce");
        feat!("sessions");
        feat!("hmac-auth");
        feat!("jwt");
        feat!("uploads");
        feat!("media");
        feat!("runserver");
        feat!("mcp");
        out
    }
}

/// `[mcp]`: Model Context Protocol server. Every field is optional;
/// the accessors below supply the defaults. User-wired: read by
/// `mcp::secure_tenant_router_from_settings`, which you call.
///
/// Example `config/default.toml`, showing each key at its default:
///
/// ```toml
/// [mcp]
/// # prefix = "/mcp"                 # where you nest the router; CSRF exempts its endpoints
/// # token_ttl_secs = 900            # agent access-token lifetime (15 min)
/// # enable_sse = true               # serve the GET {prefix} SSE stream
/// # allowed_origins = []            # CORS allow-list (empty = same-origin only)
/// # rate_limit_per_minute = 0       # per-IP cap (0/unset = unlimited)
/// # max_tools_listed = 0            # tools/list page size (0/unset = unlimited)
/// ```
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct McpSettings {
    /// Where you nest the MCP router. Default `/mcp`. `Cli` exempts the MCP
    /// endpoints under it from CSRF; the router itself does not read it.
    pub prefix: Option<String>,
    /// Agent access-token lifetime in seconds. Default 900 (15 min).
    pub token_ttl_secs: Option<i64>,
    /// Serve the `GET {prefix}` SSE notification stream. Default `true`.
    pub enable_sse: Option<bool>,
    /// CORS allow-list of origins for the MCP endpoint (empty = none).
    pub allowed_origins: Vec<String>,
    /// Per-IP request cap per minute (`None` or `0` = unlimited; see [`Self::rate_limit`]).
    pub rate_limit_per_minute: Option<u32>,
    /// Max tools returned by `tools/list` (`None` = unlimited).
    pub max_tools_listed: Option<usize>,
    /// Largest JSON-RPC request body, in bytes. Default 1 MiB. Raise
    /// it when a tool takes inline data, such as base64 uploads.
    pub max_body_bytes: Option<usize>,
}

with_setters!(McpSettings {
    with_prefix => prefix: Option<String>,
    with_token_ttl_secs => token_ttl_secs: Option<i64>,
    with_enable_sse => enable_sse: Option<bool>,
    with_allowed_origins => allowed_origins: Vec<String>,
    with_rate_limit_per_minute => rate_limit_per_minute: Option<u32>,
    with_max_tools_listed => max_tools_listed: Option<usize>,
    with_max_body_bytes => max_body_bytes: Option<usize>,
});

impl McpSettings {
    /// Mount prefix, defaulting to `/mcp`.
    #[must_use]
    pub fn prefix(&self) -> &str {
        self.prefix.as_deref().unwrap_or("/mcp")
    }
    /// Token TTL in seconds, defaulting to 900 (15 minutes).
    #[must_use]
    pub fn token_ttl_secs(&self) -> i64 {
        self.token_ttl_secs.unwrap_or(900)
    }
    /// Whether the SSE notification stream is served (default `true`).
    #[must_use]
    pub fn sse_enabled(&self) -> bool {
        self.enable_sse.unwrap_or(true)
    }
    /// Request-body cap in bytes, defaulting to 1 MiB.
    #[must_use]
    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes.unwrap_or(1024 * 1024)
    }
    /// Per-IP cap per minute; `None` when unset or `0`, both unlimited.
    #[must_use]
    pub fn rate_limit(&self) -> Option<NonZeroU32> {
        self.rate_limit_per_minute.and_then(NonZeroU32::new)
    }
}

/// Connection URL + pool sizing for the primary database.
///
/// Build one from the default and assign, as for [`LoggingSettings`];
/// a struct literal does not compile outside rustango:
///
/// ```
/// let mut db = rustango::config::DatabaseSettings::default();
/// db.pool_max_size = Some(20);
/// assert_eq!(db.pool_tuning().max_connections, Some(20));
/// ```
///
/// ```compile_fail
/// let _ = rustango::config::DatabaseSettings {
///     url: None,
///     backend: None,
///     pool_max_size: Some(20),
///     pool_min_size: None,
///     pool_acquire_timeout_secs: None,
///     pool_idle_timeout_secs: None,
///     pool_max_lifetime_secs: None,
/// };
/// ```
#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct DatabaseSettings {
    /// Connection URL, used when no env var names a database. Order: the
    /// `DB_*` vars or `DATABASE_URL`, `RUSTANGO__DATABASE__*`, then this
    /// section once `Cli::with_settings` has loaded it. The prod tier
    /// refuses an address from a file. See [`crate::env::database_url_from_env`].
    pub url: Option<String>,
    /// The database program: `"postgres"`, `"mysql"`, `"mariadb"` or
    /// `"sqlite"`. This and the next seven keys name the database piece by
    /// piece; with `host`, `user` and `name` set they win over `url`.
    /// `None` takes `backend`, else PostgreSQL.
    pub driver: Option<String>,
    /// Server name, IP address, or a path starting with `/` for a Unix
    /// socket. `None` means `localhost`.
    pub host: Option<String>,
    /// Server port. `None` means the driver's own.
    pub port: Option<u16>,
    /// The login. Required, except for SQLite.
    pub user: Option<String>,
    /// The login's password, as it is: no percent-encoding. Keep it out of
    /// a committed file: use `password_file` or `RUSTANGO__DATABASE__PASSWORD`.
    pub password: Option<String>,
    /// A file that holds the password, instead of `password`.
    pub password_file: Option<String>,
    /// The database name; the file path for SQLite.
    pub name: Option<String>,
    /// Connection options, e.g. `"sslmode=require"`.
    pub params: Option<String>,
    /// Which backend this deploy expects: `"postgres"`, `"mysql"` or
    /// `"sqlite"`. Optional. When unset,
    /// [`DatabaseSettings::resolved_backend`] reads it from the URL
    /// scheme, so admin and template code can branch on dialect
    /// without holding a [`crate::sql::Pool`].
    ///
    /// This is an assertion, not an override: sqlx still uses the
    /// backend the URL names. `manage check --deploy` reports a value
    /// that disagrees with the URL.
    pub backend: Option<String>,
    /// Largest number of pooled connections. `None` uses sqlx's
    /// default of 10, which is usually too small for a web server and
    /// far more than a SQLite file needs.
    pub pool_max_size: Option<u32>,
    /// How many connections stay open when idle. `None` means 0, so
    /// the first request after a quiet spell pays to connect.
    pub pool_min_size: Option<u32>,
    /// Seconds to wait for a connection before erroring, covering
    /// both dialling a new one and queueing for a free one. `None`
    /// uses rustango's 5s, tighter than sqlx's 30s on purpose: on a
    /// request path, 30s lets one unreachable database tie up a
    /// worker for half a minute per request.
    pub pool_acquire_timeout_secs: Option<u64>,
    /// Seconds a connection may sit idle before it is closed. Guards
    /// against a load balancer or server timeout cutting it from the
    /// other end. `None` keeps sqlx's default.
    pub pool_idle_timeout_secs: Option<u64>,
    /// Seconds a connection may live, used or not. This matters after
    /// a failover or a credential rotation: without it a pool can
    /// hold connections to the old server, or with revoked
    /// credentials. `None` keeps sqlx's default.
    pub pool_max_lifetime_secs: Option<u64>,
    /// Ping each connection before a checkout. `None` means off:
    /// a connection dropped while idle then fails one query and is discarded.
    pub pool_test_before_acquire: Option<bool>,
    /// With the ping off, ping a connection idle at least this many
    /// seconds before handing it out. `None` means 30.
    pub pool_idle_ping_secs: Option<u64>,
    /// SQLite `synchronous`: `"off"`, `"normal"`, `"full"` or `"extra"`.
    /// `None` means `"normal"` under WAL; see [`crate::sql::PoolTuning::sqlite_synchronous`].
    pub sqlite_synchronous: Option<crate::sql::SqliteSynchronous>,
    /// Keep SQLite's memory statistics on. `None` means off: each allocation
    /// then skips a process-wide lock.
    pub sqlite_memory_stats: Option<bool>,
    /// Milliseconds between WAL checkpoints of a file-backed SQLite pool;
    /// `0` turns them off. `None` means 1000.
    pub sqlite_checkpoint_ms: Option<u64>,
}

impl DatabaseSettings {
    /// This section as pool tuning, for [`crate::sql::configure_pools`].
    ///
    /// Kept next to the fields it reads. Adding a knob above and
    /// forgetting to forward it here is how a setting ends up parsed,
    /// tested, and applied to nothing.
    #[must_use]
    pub fn pool_tuning(&self) -> PoolTuning {
        PoolTuning {
            max_connections: self.pool_max_size,
            min_connections: self.pool_min_size,
            acquire_timeout: self.pool_acquire_timeout_secs.map(Duration::from_secs),
            idle_timeout: self.pool_idle_timeout_secs.map(Duration::from_secs),
            max_lifetime: self.pool_max_lifetime_secs.map(Duration::from_secs),
            test_before_acquire: self.pool_test_before_acquire.unwrap_or(false),
            idle_ping_after: self.pool_idle_ping_secs.map(Duration::from_secs),
            sqlite_synchronous: self.sqlite_synchronous,
            sqlite_memory_stats: self.sqlite_memory_stats.unwrap_or(false),
            sqlite_checkpoint: self
                .sqlite_checkpoint_ms
                .map(crate::sql::SqliteCheckpoint::from_millis),
        }
    }
}

impl DatabaseSettings {
    /// Work out the backend: `self.backend` if set, else `self.driver`,
    /// else the scheme of `self.url`. `None` when none is given, or for a name
    /// no driver has (connecting refuses it). The result is
    /// always `"postgres"`, `"mysql"` or `"sqlite"`; aliases such as
    /// `"postgresql"` and `"mariadb"` collapse into those.
    ///
    /// Use it in admin or template code that must branch on dialect.
    /// The pool is not always reachable from a render, but the
    /// settings are.
    #[must_use]
    pub fn resolved_backend(&self) -> Option<&'static str> {
        use crate::env::DbDriver;
        let named = self.backend.as_deref().or(self.driver.as_deref());
        let name = named.or_else(|| self.url.as_deref()?.split(':').next())?;
        DbDriver::parse(name).ok().map(DbDriver::scheme)
    }
}

/// Admin settings read at boot. They mirror the `admin::Builder`
/// methods, so a config-driven project need not call them by hand.
/// `admin::Builder::from_settings(pool, &Settings)` applies every
/// field that is not `None`. Builder calls made after that still win.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct AdminSettings {
    /// Tables the admin shows. Empty means every registered model.
    pub allowed_tables: Vec<String>,
    /// Tables whose write routes are blocked. Empty means all tables
    /// are read-write.
    pub read_only_tables: Vec<String>,

    // ---- branding and chrome ---------------------------------
    /// Title in the sidebar and the `<title>` tag. Falls back to
    /// `Settings.brand.name`, then `"Rustango Admin"`.
    pub title: Option<String>,
    /// Tagline under the brand name. Falls back to
    /// `Settings.brand.tagline`.
    pub subtitle: Option<String>,
    /// Logo URL next to the title. Falls back to
    /// `Settings.brand.logo_url`; with neither, no logo is shown.
    pub logo_url: Option<String>,
    /// `"auto"` (default), `"light"` or `"dark"`. Falls back to
    /// `Settings.brand.theme_mode`.
    pub theme_mode: Option<String>,
    /// Admin URL prefix. Overrides `Settings.routes.admin_url` and
    /// the default, so you can move the admin without changing the
    /// whole route preset.
    pub url_prefix: Option<String>,
    /// Whether a non-superuser needs `auth.access_admin` to enter the
    /// tenant admin. `None` means yes; set `false` to let every active
    /// user in, limited to their table permissions.
    pub require_access_admin: Option<bool>,
    /// Minutes without a request after which a signed-in user is signed
    /// out of the admin or the tenant admin. `None` and `0` are no limit.
    pub session_timeout_minutes: Option<u32>,
    /// The "Docs" link signed-in users see: `false` hides it, a URL
    /// replaces it. `None` is the docs of this rustango version.
    pub docs_link: Option<DocsLink>,
}

with_setters!(AdminSettings {
    with_allowed_tables => allowed_tables: Vec<String>,
    with_read_only_tables => read_only_tables: Vec<String>,
    with_title => title: Option<String>,
    with_subtitle => subtitle: Option<String>,
    with_logo_url => logo_url: Option<String>,
    with_theme_mode => theme_mode: Option<String>,
    with_url_prefix => url_prefix: Option<String>,
    with_require_access_admin => require_access_admin: Option<bool>,
    with_session_timeout_minutes => session_timeout_minutes: Option<u32>,
    with_docs_link => docs_link: Option<DocsLink>,
});

impl AdminSettings {
    /// `session_timeout_minutes` as a duration; zero is no limit.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn session_timeout(&self) -> Option<Duration> {
        let minutes = self.session_timeout_minutes?;
        Some(Duration::from_secs(u64::from(minutes) * 60))
    }
}

/// Host-wide tenancy settings. Per-tenant resolver config lives on
/// the `Org` row in the registry.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct TenancySettings {
    /// Apex domain for subdomain-based tenant resolution. Applied by
    /// `Cli::with_settings`; the `RUSTANGO_APEX_DOMAIN` env var wins
    /// over it, as `RUSTANGO_BIND` does over `[server] bind`.
    pub apex_domain: Option<String>,
    /// Per-tenant names for `#[rustango(schema = "…")]`. Applied by
    /// `Cli::with_settings`; see [`SchemaAliasSettings`].
    pub schema_aliases: Option<SchemaAliasSettings>,
    /// The one host every central-callback shared SSO provider returns to,
    /// `host[:port]`; never the apex or a tenant's host. Applied by
    /// `Cli::with_settings`; `RUSTANGO_SSO_CENTRAL_HOST` wins over it.
    pub sso_central_host: Option<String>,
    /// Most tenants with their own database whose pools stay open at once.
    /// Past it the most idle tenant's pool is closed, and opened again on
    /// its next request. `None` means 64.
    ///
    /// This and the three caps below fill in
    /// [`TenantPoolsConfig`](crate::tenancy::TenantPoolsConfig): a cap the
    /// app changed in code wins over the setting. `0` fails to load.
    pub max_cached_database_pools: Option<NonZeroUsize>,
    /// Most connections of one such pool. On Postgres a tenant has two
    /// pools, so budget twice this. `None` means 16.
    pub database_pool_max_connections: Option<NonZeroU32>,
    /// Most schema-mode tenants whose pools stay open at once. `None` means 16.
    pub max_cached_scoped_pools: Option<NonZeroUsize>,
    /// Most connections of one schema-mode tenant's queries pool. `None` means 3.
    pub scoped_pool_max_connections: Option<NonZeroU32>,
    /// How new tenants are named and placed. Applied by `Cli::with_settings`;
    /// see [`ProvisionSettings`].
    pub provision: Option<ProvisionSettings>,
}

/// `[tenancy.provision]`: defaults for a new tenant, so an operator types
/// only its name.
///
/// ```toml
/// [tenancy.provision]
/// # The database a saved server creates; `{random:N}` is N lowercase hex.
/// database_name = "app_{random:12}_web"
/// # The saved server a name-only tenant goes to when several are saved.
/// default_server = "main"
/// ```
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ProvisionSettings {
    /// The name of a database made on a saved server. Placeholders:
    /// `{slug}`, `{slug_underscored}` and `{random:N}` (N lowercase hex
    /// digits, 1 to 32). Unset: the slug.
    pub database_name: Option<String>,
    /// The saved server a tenant created by name only goes to. Unset: the
    /// only active one, when exactly one is saved.
    pub default_server: Option<String>,
}

with_setters!(ProvisionSettings {
    with_database_name => database_name: Option<String>,
    with_default_server => default_server: Option<String>,
});

/// `[tenancy.schema_aliases]`: each tenant's database (Postgres schema
/// mode: schema) name is matched against `pattern`, and every logical
/// `schema = "…"` name is rendered from `map` with its named captures.
/// Installed once per process; do not change it after tenants exist.
///
/// ```toml
/// [tenancy.schema_aliases]
/// pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
/// no_tenant = "error"
/// [tenancy.schema_aliases.map]
/// data_warehouse = "{prefix}_dw"
/// ```
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SchemaAliasSettings {
    /// A regex with named captures, matched against the whole name.
    pub pattern: String,
    /// What aliased queries get with no tenant: `"error"` (the default;
    /// they fail) or `"logical"` (the logical names).
    pub no_tenant: NoTenant,
    /// Logical name to template; `{capture}` is replaced. A template with
    /// captures uses every one; one with none is a name all tenants share.
    pub map: BTreeMap<String, String>,
}

impl SchemaAliasSettings {
    /// Settings for `pattern`, with `no_tenant = "error"` and an empty map.
    #[must_use]
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            ..Self::default()
        }
    }

    /// The checked rule.
    #[cfg(all(feature = "tenancy", feature = "manage"))]
    pub(crate) fn rule(&self) -> Result<SchemaAliasRule, crate::sql::SchemaAliasError> {
        SchemaAliasRule::new(&self.pattern, self.no_tenant, self.map.clone())
    }
}

with_setters!(SchemaAliasSettings {
    with_pattern => pattern: String,
    with_no_tenant => no_tenant: NoTenant,
    with_map => map: BTreeMap<String, String>,
});

with_setters!(TenancySettings {
    with_apex_domain => apex_domain: Option<String>,
    with_schema_aliases => schema_aliases: Option<SchemaAliasSettings>,
    with_sso_central_host => sso_central_host: Option<String>,
    with_max_cached_database_pools => max_cached_database_pools: Option<NonZeroUsize>,
    with_database_pool_max_connections => database_pool_max_connections: Option<NonZeroU32>,
    with_max_cached_scoped_pools => max_cached_scoped_pools: Option<NonZeroUsize>,
    with_scoped_pool_max_connections => scoped_pool_max_connections: Option<NonZeroU32>,
    with_provision => provision: Option<ProvisionSettings>,
});

/// Which cache backend to build. User-wired: the framework builds no
/// cache from it; pass it to [`crate::cache::from_settings_async`].
#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct CacheSettings {
    /// One of `"memory"` (the default), `"null"` / `"none"`,
    /// `"file"`, `"redis"`, or `"db"` / `"database"`. Note that the
    /// database backend is `"db"`, not `"postgres"`.
    ///
    /// [`cache::from_settings`](crate::cache::from_settings) is sync
    /// and cannot build `"redis"` or `"db"`; it panics rather than
    /// swap in another backend. Use `cache::from_settings_async` for
    /// redis, and build the DB backend where the `Pool` is. Any other
    /// value, including a mis-cased one, is refused.
    pub backend: Option<String>,
    /// Redis connection URL when `backend = "redis"`.
    pub redis_url: Option<String>,
    /// Directory the `"file"` backend stores entries in, one file per
    /// key. Required when `backend = "file"`; without it the resolvers
    /// treat the backend as unknown.
    pub file_cache_dir: Option<PathBuf>,
    /// Most entries the `"file"` backend keeps; the oldest go first.
    /// `None` means 100 000, `0` no cap.
    pub file_cache_max_entries: Option<usize>,
    /// Most bytes the `"file"` backend keeps; the oldest go first.
    /// `None` means 1 GiB, `0` no cap.
    pub file_cache_max_bytes: Option<u64>,
    /// One Redis connect attempt, in milliseconds. `None` means 5000.
    pub redis_connect_timeout_ms: Option<u64>,
    /// One Redis command, send to reply, in milliseconds. `None` means 2000.
    pub redis_command_timeout_ms: Option<u64>,
}

/// Background job runner. User-wired: the framework never reads it;
/// pass it to `jobs::inmemory_from_settings` yourself.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct JobsSettings {
    /// Which queue to use. Only `jobs::inmemory_from_settings` reads
    /// this, and it builds an in-memory queue whatever the value, so
    /// anything but `"memory"` only earns a warning. Wire another
    /// backend yourself; see [`crate::jobs`].
    pub backend: Option<String>,
    /// How many jobs run at once. `None` means 4.
    pub concurrency: Option<u32>,
}

with_setters!(JobsSettings {
    with_backend => backend: Option<String>,
    with_concurrency => concurrency: Option<u32>,
});

/// The `run-workers` process. `Cli` reads it; `runserver` does not.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct WorkersSettings {
    /// Where `run-workers` answers `/health` and `/ready`, e.g.
    /// `"0.0.0.0:8081"`. `None` opens no port. `--probe-addr` and
    /// `RUSTANGO_PROBE_ADDR` win over it.
    pub probe_addr: Option<String>,
}

with_setters!(WorkersSettings {
    with_probe_addr => probe_addr: Option<String>,
});

/// Mailer. User-wired: read by `email::from_settings`, which you call,
/// and by the `sendtestemail` verb. No framework mail path builds one.
/// A filled section stops a build without the `email` feature.
#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct MailSettings {
    /// `"smtp"`, `"console"` (the dev default) or `"memory"` (tests).
    pub backend: Option<String>,
    /// SMTP host. Required when `backend = "smtp"`.
    pub smtp_host: Option<String>,
    /// SMTP port. The default follows the TLS mode: 25 for `none`,
    /// 587 for `starttls`, 465 for `implicit`.
    pub smtp_port: Option<u16>,
    /// SMTP username. Set it with `smtp_password` to use PLAIN or
    /// LOGIN auth. Without both, the transport connects anonymously.
    pub smtp_username: Option<String>,
    /// SMTP password. Set it through an env var such as
    /// `RUSTANGO__MAIL__SMTP_PASSWORD` rather than committing it.
    pub smtp_password: Option<String>,
    /// TLS mode: `"none"`, `"starttls"` (the default, an upgrade on
    /// port 587) or `"implicit"` (TLS from the first byte, port 465).
    /// `"tls"` or an unknown value makes `email::from_settings` fail.
    pub smtp_tls: Option<String>,
    /// SMTP connection timeout in seconds.
    /// `None` leaves lettre with no timeout. Set it in production: a
    /// stuck relay otherwise holds request workers for minutes.
    #[serde(default)]
    pub smtp_timeout_secs: Option<u64>,
    /// The `From:` address on normal outgoing mail.
    pub from_address: Option<String>,
    /// The `From:` address on mail the server generates, such as
    /// `mail_admins`. Falls back to
    /// `from_address`. Set it to send ops mail from its own address.
    #[serde(default)]
    pub server_email: Option<String>,
    /// Text put in front of subjects sent by `mail_admins` and
    /// `mail_managers`. Empty by
    /// default. Use something like `"[Acme] "`, with the space.
    #[serde(default)]
    pub email_subject_prefix: Option<String>,
    /// Addresses `email::mail_admins` writes to — usually the people
    /// paged for a 5xx.
    #[serde(default)]
    pub admins: Vec<String>,
    /// Addresses `email::mail_managers` writes to — a wider, less
    /// urgent list than `admins`.
    #[serde(default)]
    pub managers: Vec<String>,
    /// The only recipients mail may go to: `"ada@example.com"` or a whole
    /// domain, `"*@example.com"`. Anyone else in To, Cc or Bcc refuses the
    /// message. Unset means no limit; `[]` refuses all mail.
    pub allow_recipients: Option<Vec<String>>,
    /// Directory the `"file"` mail backend writes `.eml` files to
    /// instead of sending. Required with `backend = "file"`: unset, the
    /// resolver returns an error.
    pub file_email_dir: Option<PathBuf>,
}

with_setters!(MailSettings {
    with_backend => backend: Option<String>,
    with_smtp_host => smtp_host: Option<String>,
    with_smtp_port => smtp_port: Option<u16>,
    with_smtp_username => smtp_username: Option<String>,
    with_smtp_password => smtp_password: Option<String>,
    with_smtp_tls => smtp_tls: Option<String>,
    with_smtp_timeout_secs => smtp_timeout_secs: Option<u64>,
    with_from_address => from_address: Option<String>,
    with_server_email => server_email: Option<String>,
    with_email_subject_prefix => email_subject_prefix: Option<String>,
    with_admins => admins: Vec<String>,
    with_managers => managers: Vec<String>,
    with_allow_recipients => allow_recipients: Option<Vec<String>>,
    with_file_email_dir => file_email_dir: Option<PathBuf>,
});

/// Named storage disks, built into a registry by
/// `storage::StorageRegistry::from_settings`.
///
/// ```toml
/// [storage]
/// default = "uploads"
///
/// [storage.disks.uploads]
/// driver    = "azure"             # needs the `storage-azure` feature
/// account   = "myaccount"
/// container = "uploads"
///
/// [storage.disks.archive]
/// driver = "s3"                   # needs the `storage-s3` feature
/// bucket = "archive"
/// region = "us-east-1"
///
/// [storage.disks.cache]
/// driver = "local"
/// root   = "./var/cache"
/// ```
///
/// Keep keys out of the file: `RUSTANGO__STORAGE__DISKS__UPLOADS__ACCOUNT_KEY`.
/// On Azure, `identity = "workload"` or `"managed"` needs no key at all.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct StorageSettings {
    /// The disk `StorageRegistry::default_disk` returns.
    pub default: Option<String>,
    /// Disks by name.
    pub disks: BTreeMap<String, DiskSettings>,
}

/// One storage disk. `driver` picks which of the other keys apply.
#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct DiskSettings {
    /// `"local"`, `"s3"` or `"azure"`.
    pub driver: String,
    /// CDN base URL for `StorageRegistry::cdn_url`.
    pub cdn: Option<String>,
    /// local: directory files live under.
    pub root: Option<String>,
    /// local: public URL prefix.
    pub base_url: Option<String>,
    /// s3, azure: a non-default endpoint (`MinIO`, R2, Azurite, a sovereign cloud).
    pub endpoint: Option<String>,
    /// s3, azure: the endpoint browsers reach, when it is not `endpoint`.
    /// Presigned URLs are built for it.
    pub public_endpoint: Option<String>,
    /// s3: bucket.
    pub bucket: Option<String>,
    /// s3: region. Default `us-east-1`.
    pub region: Option<String>,
    /// s3: access key id.
    pub access_key_id: Option<String>,
    /// s3: secret access key. Set it through an env var.
    pub secret_access_key: Option<String>,
    /// s3: bucket in the path instead of the host (`MinIO`, R2).
    pub path_style: Option<bool>,
    /// azure: storage account name.
    pub account: Option<String>,
    /// azure: base64 account key. Set it through an env var.
    pub account_key: Option<String>,
    /// azure: sign in without a key: `"workload"` (AKS, from its `AZURE_*`
    /// variables) or `"managed"`. Not together with `account_key`.
    pub identity: Option<String>,
    /// azure: which identity. `managed`: a user-assigned one, else the
    /// system's. `workload`: in place of `AZURE_CLIENT_ID`.
    pub client_id: Option<String>,
    /// azure: blob container.
    pub container: Option<String>,
}

/// HTTP bind address and request timeout.
///
/// `RUSTANGO_BIND` is still read when `bind` is unset. Set both while
/// migrating to check the new path picks the same value.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct ServerSettings {
    /// Listener address. `"127.0.0.1:8080"` in dev and
    /// `"0.0.0.0:8080"` in prod. The prod value is reachable from
    /// outside, so put a reverse proxy in front of it.
    pub bind: Option<String>,
    /// Handler timeout in seconds. `None` means no timeout. Set it
    /// to about 30 in production so one stuck handler cannot hold a
    /// worker.
    pub request_timeout_secs: Option<u64>,
    /// Largest body accepted on POST, PUT and PATCH. `None` installs no
    /// body-limit layer: axum's 2 MiB default still caps typed extractors,
    /// but a handler streaming the raw `Body` reads it uncapped.
    pub max_body_bytes: Option<u64>,
    /// Compress the answers of the app's own routes, from 1 (fastest) to 9
    /// (smallest). `None` compresses nothing. Needs the `compression` feature.
    /// The size of a page with both a secret and a visitor's text can leak
    /// the secret: send `Cache-Control: no-transform` on it.
    #[serde(deserialize_with = "compression_level")]
    pub compression_level: Option<u32>,
    /// Seconds open connections get to finish after SIGTERM before they
    /// are closed. `None` means 20. Keep it under the orchestrator's
    /// grace period (30 s on Kubernetes).
    pub shutdown_timeout_secs: Option<u64>,
    /// `runserver` applies migrations at boot. `None` means on. Set
    /// `false` when a deploy step runs them; `[migrate] boot` also has `"wait"`.
    pub migrate_on_boot: Option<bool>,
    /// Seconds a booting server waits for another run's migrate lock
    /// before it exits. `None` means 300.
    pub migrate_lock_timeout_secs: Option<u64>,
    /// Reverse proxies (IPs or CIDRs) whose `X-Forwarded-For` is
    /// believed, so logs and per-IP limits see the real client. Empty
    /// trusts none. `Cli::with_trusted_proxies` in code wins.
    pub trusted_proxies: Vec<String>,
    /// Which threads run the handlers: `"shared"` (default) or `"per-core"`,
    /// one runtime per CPU core, which needs handlers that never block and a
    /// `[database] pool_max_size` of at least 2 × (cores + 1). Not on
    /// Windows. The `RUSTANGO_SERVE_RUNTIME` env var wins over it.
    pub runtime: Option<super::ServeRuntime>,
    /// Connections open at once, WebSockets included; the next client waits.
    /// `None` means 10 000. `RUSTANGO_MAX_CONNECTIONS` wins over it.
    pub max_connections: Option<NonZeroUsize>,
    /// Seconds a new connection gets to send its first request head. `None`
    /// means 30. `RUSTANGO_HEADER_READ_TIMEOUT_SECS` wins over it.
    pub header_read_timeout_secs: Option<NonZeroU64>,
    /// Seconds an idle connection stays open for its next request. `None`
    /// means 75. Keep it above the proxy's idle timeout, or it answers 502.
    /// `RUSTANGO_KEEP_ALIVE_TIMEOUT_SECS` wins over it.
    pub keep_alive_timeout_secs: Option<NonZeroU64>,
    /// Per-route body caps and timeouts, keyed by the route pattern as
    /// registered, e.g. `[server.routes."/api/uploads"]`.
    pub routes: BTreeMap<String, RouteLimits>,
}

fn compression_level<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    match Option::deserialize(d)? {
        Some(n) if !(1..=9).contains(&n) => Err(serde::de::Error::custom(
            "must be 1 to 9; leave it out for no compression",
        )),
        level => Ok(level),
    }
}

/// One `[server.routes."<pattern>"]` entry. Each value replaces the
/// server-wide one for that route.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RouteLimits {
    /// Body cap for this route, above or below `max_body_bytes`.
    pub max_body_bytes: Option<u64>,
    /// Timeout for this route; `0` means none.
    pub request_timeout_secs: Option<u64>,
}

impl ServerSettings {
    /// The drain deadline `runserver` uses.
    #[must_use]
    pub fn drain_timeout(&self) -> Duration {
        self.shutdown_timeout_secs.map_or(
            crate::server::shutdown::DEFAULT_DRAIN_TIMEOUT,
            Duration::from_secs,
        )
    }
}

/// Authentication: JWT lifetimes, password hashing cost and account
/// lockout. Every default matches what the framework already did, so
/// an upgrade changes nothing on its own.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct AuthSettings {
    /// JWT lifetimes. User-wired: only
    /// `auth_routes::Config::with_jwt_settings` reads it, which you call.
    pub jwt: JwtSettings,
    /// Argon2id memory cost in KiB. Default `19456`, about 19 MiB,
    /// which is the OWASP floor. Less memory means faster logins and
    /// weaker resistance to brute force. Stay at or above 15 MiB.
    pub argon2_memory_kib: Option<u32>,
    /// Argon2id iteration count. Default `2`, which OWASP pairs with
    /// 19456 KiB of memory.
    pub argon2_iterations: Option<u32>,
    /// Argon2id lanes. Default `1`. On a busy server one lane is
    /// fastest overall, since extra lanes only move work between
    /// cores.
    pub argon2_parallelism: Option<u32>,
    /// Failed logins for one username, known or not, before it locks.
    /// Default `5`.
    pub lockout_threshold: Option<u32>,
    /// Lockout duration in seconds. Default `900` (15 min).
    pub lockout_duration_secs: Option<u64>,
    /// Failed logins one client IP (IPv6: one /64) may make per window.
    /// Default `20`.
    pub login_ip_limit: Option<u32>,
    /// Per-IP window in seconds. Default `60`.
    pub login_ip_window_secs: Option<u64>,
    /// Failed logins all clients together may make per window, for each
    /// login (admin, operator console, each tenant). Default `600`.
    pub login_global_limit: Option<u32>,
    /// Global window in seconds. Default `60`.
    pub login_global_window_secs: Option<u64>,
    /// How long a login waits for a password-hashing slot before it
    /// answers 503, in milliseconds. Default `5000`.
    pub hash_wait_ms: Option<u64>,
    /// What tenant users sign in with: `"username"` (default) or
    /// `"email"` (needs the `sso` feature). Emails must be unique per tenant.
    pub login_field: Option<LoginField>,
}

with_setters!(AuthSettings {
    with_jwt => jwt: JwtSettings,
    with_argon2_memory_kib => argon2_memory_kib: Option<u32>,
    with_argon2_iterations => argon2_iterations: Option<u32>,
    with_argon2_parallelism => argon2_parallelism: Option<u32>,
    with_lockout_threshold => lockout_threshold: Option<u32>,
    with_lockout_duration_secs => lockout_duration_secs: Option<u64>,
    with_login_ip_limit => login_ip_limit: Option<u32>,
    with_login_ip_window_secs => login_ip_window_secs: Option<u64>,
    with_login_global_limit => login_global_limit: Option<u32>,
    with_login_global_window_secs => login_global_window_secs: Option<u64>,
    with_hash_wait_ms => hash_wait_ms: Option<u64>,
    with_login_field => login_field: Option<LoginField>,
});

/// JWT lifetimes. The defaults match
/// `rustango::tenancy::auth_routes::Config::default()`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct JwtSettings {
    /// Access-token TTL in seconds. Default `900` (15 min).
    pub access_ttl_secs: Option<u64>,
    /// Refresh-token TTL in seconds. Default `604800` (7 days).
    pub refresh_ttl_secs: Option<u64>,
    /// `iss` written into every token and required on verify. Unset: none.
    pub issuer: Option<String>,
    /// `aud` written into every token and required on verify. Unset: none.
    pub audience: Option<String>,
}

with_setters!(JwtSettings {
    with_access_ttl_secs => access_ttl_secs: Option<u64>,
    with_refresh_ttl_secs => refresh_ttl_secs: Option<u64>,
    with_issuer => issuer: Option<String>,
    with_audience => audience: Option<String>,
});

/// Display strings for the operator console, and the plain admin's
/// fallback. These also come from `RUSTANGO_OPERATOR_*` env vars;
/// putting them in TOML makes per-tier branding easier, such as a
/// different logo in staging. Per-tenant branding stays on the `Org` row.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct BrandSettings {
    /// Name shown in the operator console and admin, such as
    /// `"Acme Operator"`. Default `"Rustango"`.
    pub name: Option<String>,
    /// Tagline under the brand name.
    pub tagline: Option<String>,
    /// Logo URL for the operator console. Defaults to the built-in
    /// asset. Beats `logo_path` from the same source.
    pub logo_url: Option<String>,
    /// Local logo file for the operator console, relative to the
    /// working directory. Read once at boot with the tenant upload
    /// checks (PNG, JPEG, WebP or ICO; size cap) and served by the console.
    pub logo_path: Option<PathBuf>,
    /// Accent color in hex, such as `"#2c6fb0"`. Tints primary buttons,
    /// links and the active nav item in the admin, the operator console
    /// and the built-in error pages; the tenant admin uses `Org.primary_color`.
    pub primary_color: Option<String>,
    /// Starting theme: `"auto"` (default), `"light"` or `"dark"`. The
    /// operator console and the plain admin read it; the tenant admin
    /// uses `Org.theme_mode` instead.
    pub theme_mode: Option<String>,
}

/// `[theme]`: one stylesheet that restyles every built-in page (admin,
/// tenant sign-in, operator console, error pages). It loads after the
/// theme, so it can override any `--rg-*` token or rule.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct ThemeSettings {
    /// CSS file, relative to the working directory, such as
    /// `"static/theme.css"`. Read once at boot.
    pub css: Option<PathBuf>,
}

with_setters!(ThemeSettings {
    with_css => css: Option<PathBuf>,
});

with_setters!(BrandSettings {
    with_name => name: Option<String>,
    with_tagline => tagline: Option<String>,
    with_logo_url => logo_url: Option<String>,
    with_logo_path => logo_path: Option<PathBuf>,
    with_primary_color => primary_color: Option<String>,
    with_theme_mode => theme_mode: Option<String>,
});

/// `[errors]`: HTML pages for 4xx/5xx responses, and the body format of
/// framework errors. Read by `Cli` and
/// `rustango::http::error_pages::ErrorPagesLayer::from_settings`.
///
/// ```toml
/// [errors]
/// enabled = true             # unset: pages only for page loads in a browser
/// templates = "templates"    # template root holding errors/404.html etc.
/// htmx_target = "#flash"     # HX-Retarget for htmx errors; "" sends none
/// format = "problem"         # "rustango" (default) or "problem"
/// ```
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct ErrorsSettings {
    /// Unset: a page load in a browser gets an error page, every other
    /// response stays as it is. `true`: htmx errors become fragments and an
    /// unmarked HTML error body is replaced too. `false`: no pages.
    pub enabled: Option<bool>,
    /// Template root searched for `errors/*.html`. Default `"templates"`.
    pub templates: Option<String>,
    /// CSS selector htmx errors are swapped into. Default `"#flash"`.
    pub htmx_target: Option<String>,
    /// Body format of framework errors: `"rustango"` (default) or
    /// `"problem"` (RFC 7807). Another value refuses boot.
    pub format: Option<String>,
}

with_setters!(ErrorsSettings {
    with_enabled => enabled: Option<bool>,
    with_templates => templates: Option<String>,
    with_htmx_target => htmx_target: Option<String>,
    with_format => format: Option<String>,
});

/// Security headers, CSP and CORS. The defaults match
/// `SecurityHeadersLayer::strict()`. Override single fields in dev or
/// staging, for example to allow inline scripts locally.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct SecuritySettings {
    /// `"strict"` (default), `"relaxed"`, `"dev"`, `"none"`. Picks
    /// the [`SecurityHeadersLayer`](crate::middleware::security_headers::SecurityHeadersLayer)
    /// preset.
    pub headers_preset: Option<String>,
    /// Content-Security-Policy header. `None` sends no CSP. You can
    /// mount a stricter one on the admin router alone.
    pub csp: Option<String>,
    /// HSTS `max-age` in seconds. Default `31536000`, one year. `0`
    /// turns HSTS off, which helps in dev when switching between
    /// http and https. Setting it also adds `includeSubDomains` and
    /// `preload`, whatever the preset (with a warning on `relaxed`).
    pub hsts_max_age_secs: Option<u64>,
    /// Origins allowed by CORS. Empty means no CORS layer. `["*"]`
    /// allows everything, though browsers reject it with
    /// credentials.
    pub cors_allowed_origins: Vec<String>,
    /// Request headers CORS allows on top of the framework's list.
    pub cors_allowed_headers: Vec<String>,
    /// Response headers CORS exposes to scripts on top of the framework's list.
    pub cors_expose_headers: Vec<String>,
    /// `true` sends `Access-Control-Allow-Credentials`. Default `false`;
    /// refused, with a logged error, next to `"*"` origins.
    pub cors_allow_credentials: Option<bool>,
    /// Allowed Host headers, enforced by
    /// [`crate::middleware::host_validation::AllowedHostsLayer`]. An entry is a
    /// hostname, a `.example.com` wildcard, or `*`. Empty turns the
    /// layer off, which `manage check --deploy` warns about in prod.
    pub allowed_hosts: Vec<String>,
    /// Extra origins that pass the CSRF Origin check, on top of
    /// same-host requests. Each
    /// entry is scheme plus host, such as `"https://app.example.com"`
    /// or `"https://*.example.com"`. Empty still checks Origin, against
    /// the request's own Host only. Applied by `Cli::with_csrf` and
    /// `Cli::with_csrf_config` (added to the config's own list).
    pub csrf_trusted_origins: Vec<String>,
    /// `true` mounts [`crate::middleware::ssl_redirect::SslRedirectLayer`], which
    /// redirects plain HTTP to HTTPS. Default `false`.
    pub secure_ssl_redirect: Option<bool>,
    /// Path prefixes that skip the SSL redirect even when
    /// [`Self::secure_ssl_redirect`] is on. Useful for health checks
    /// that arrive over plain HTTP.
    pub secure_redirect_exempt: Vec<String>,
    /// The header name and value a reverse proxy sets to say the
    /// original request was HTTPS. It feeds
    /// [`crate::middleware::ssl_redirect::SslRedirectLayer::proxy_ssl_header`],
    /// so there is no redirect loop behind a TLS-terminating load
    /// balancer, and the real-IP and Host checks. Must hold exactly
    /// two entries; otherwise it is ignored.
    pub secure_proxy_ssl_header: Vec<String>,
    /// `true` marks the framework's auth cookies `Secure`, so
    /// browsers send them over HTTPS only. `None`
    /// counts as `true`. Set `false` in `dev_settings.toml` for local
    /// HTTP; `manage check --deploy` reports `false` in prod.
    pub secure_cookies: Option<bool>,
}

with_setters!(SecuritySettings {
    with_headers_preset => headers_preset: Option<String>,
    with_csp => csp: Option<String>,
    with_hsts_max_age_secs => hsts_max_age_secs: Option<u64>,
    with_cors_allowed_origins => cors_allowed_origins: Vec<String>,
    with_cors_allowed_headers => cors_allowed_headers: Vec<String>,
    with_cors_expose_headers => cors_expose_headers: Vec<String>,
    with_cors_allow_credentials => cors_allow_credentials: Option<bool>,
    with_allowed_hosts => allowed_hosts: Vec<String>,
    with_csrf_trusted_origins => csrf_trusted_origins: Vec<String>,
    with_secure_ssl_redirect => secure_ssl_redirect: Option<bool>,
    with_secure_redirect_exempt => secure_redirect_exempt: Vec<String>,
    with_secure_proxy_ssl_header => secure_proxy_ssl_header: Vec<String>,
    with_secure_cookies => secure_cookies: Option<bool>,
});

/// URL prefixes for the framework's built-in routes, so the admin
/// path can move without a code change.
///
/// The defaults are `/login`, `/admin`, `/audit`, `/_static`,
/// `/_brand` and `/_impersonation_handoff`. Set
/// `legacy_preset = true` to switch to the `__`-prefixed names
/// without listing each field.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct RoutesSettings {
    /// `true` applies `RouteConfig::legacy()`, the `__`-prefixed
    /// names, before the per-field overrides below. Default `false`.
    pub legacy_preset: Option<bool>,
    /// `/login` (default) or `/__login` (legacy).
    pub login_url: Option<String>,
    /// `/logout` / `/__logout`.
    pub logout_url: Option<String>,
    /// `/admin` / `/__admin`.
    pub admin_url: Option<String>,
    /// `/audit` / `/__audit`.
    pub audit_url: Option<String>,
    /// `/_static` / `/__static__`.
    pub static_url: Option<String>,
    /// `/_brand` / `/__brand__`.
    pub brand_url: Option<String>,
    /// `/change-password` / `/__change-password`.
    pub change_password_url: Option<String>,
    /// `/account/totp` / `/__account/totp`: a tenant user's two-factor page.
    pub account_totp_url: Option<String>,
    /// `/_impersonation_handoff` or `/__impersonation_handoff`.
    pub impersonation_handoff_url: Option<String>,
}

with_setters!(RoutesSettings {
    with_legacy_preset => legacy_preset: Option<bool>,
    with_login_url => login_url: Option<String>,
    with_logout_url => logout_url: Option<String>,
    with_admin_url => admin_url: Option<String>,
    with_audit_url => audit_url: Option<String>,
    with_static_url => static_url: Option<String>,
    with_brand_url => brand_url: Option<String>,
    with_change_password_url => change_password_url: Option<String>,
    with_account_totp_url => account_totp_url: Option<String>,
    with_impersonation_handoff_url => impersonation_handoff_url: Option<String>,
});

/// How long audit rows are kept, and what is redacted.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct AuditSettings {
    /// Retention in days: what `manage audit-cleanup` prunes to when given
    /// neither `--days` nor `--keep-last`. Schedule that verb; nothing
    /// prunes on its own.
    pub retention_days: Option<u32>,
    /// More query-parameter names to redact in access logs. The
    /// built-in list already covers `password`, `token`, `secret`,
    /// `api_key`, `access_token`, `refresh_token` and `signature`.
    pub redact_query_params: Vec<String>,
    /// Path templates whose `{…}` segments are logged as `[redacted]`,
    /// e.g. `/t/{token}`. Used by the access log and the request span.
    pub redact_paths: Vec<String>,
}

with_setters!(AuditSettings {
    with_retention_days => retention_days: Option<u32>,
    with_redact_query_params => redact_query_params: Vec<String>,
    with_redact_paths => redact_paths: Vec<String>,
});

/// Logging: level, format and an optional rolling file. Feeds
/// [`crate::logging::Setup::from_settings`], the same builder you
/// would otherwise write by hand.
///
/// # Building one in code
///
/// Start from the default and assign; the fields are `pub`:
///
/// ```ignore
/// let mut logging = rustango::config::LoggingSettings::default();
/// logging.level = Some("debug".into());
/// ```
///
/// Do **not** write `LoggingSettings { level, ..Default::default() }`.
/// The struct is `#[non_exhaustive]`, which forbids every struct
/// expression outside this crate, including that one. It is marked
/// that way so a new field can never break your code.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct LoggingSettings {
    /// A `RUST_LOG`-style filter, used when the `RUST_LOG` env var
    /// itself is unset. For example `"info"`, `"info,sqlx=warn"` or
    /// `"debug,hyper=warn,h2=warn"`. `None` gives `"info,sqlx=warn"`.
    pub level: Option<String>,
    /// Output format: `"full"` (default, one line), `"pretty"`
    /// (several lines, one field each), `"compact"` (a shorter
    /// single line) or `"json"` for log aggregators. An unknown
    /// value warns and uses `full`.
    pub format: Option<String>,
    /// Terminal colour: `"auto"` (default), `"always"` or `"never"`.
    ///
    /// `auto` colours only when stdout is a terminal, so piping to a
    /// file or running in CI stays plain with no extra config. The
    /// file sink and JSON output are never coloured.
    pub color: Option<String>,
    /// Include thread IDs in events. Default off.
    pub with_thread_ids: Option<bool>,
    /// Include source line numbers. Default off: handy in dev, noisy
    /// in prod.
    pub with_line_numbers: Option<bool>,
    /// Hide the module path on each event in pretty output. Default
    /// `false`, so paths are shown.
    pub without_targets: Option<bool>,
    /// Also write logs to a rolling file in this directory. The
    /// directory is created on first write. Leave it `None` to log
    /// to stdout only.
    pub file_dir: Option<String>,
    /// Filename prefix for the rolling file. Default `"app"`, giving
    /// `{file_dir}/{file_prefix}.YYYY-MM-DD` or the equivalent for
    /// the chosen rotation.
    pub file_prefix: Option<String>,
    /// How often to rotate: `"daily"` (default), `"hourly"`,
    /// `"minutely"` or `"never"`. An unknown value warns and uses
    /// `daily`.
    pub file_rotation: Option<String>,
    /// With `file_dir` set, `true` drops the stdout layer so logs go
    /// only to the file. Good for headless workers. Does nothing
    /// when `file_dir` is unset.
    pub file_only: Option<bool>,
    /// One INFO line per request, plus a span that carries `tenant`
    /// into every event a handler emits. Default `true`.
    ///
    /// Set `false` when something at the edge already logs requests,
    /// or when the traffic makes per-request lines too costly.
    pub access_log: Option<bool>,
}

/// `[i18n]`: the default language, the supported languages and the
/// locale paths. User-wired: the framework never reads this section;
/// call [`crate::i18n::Translator::from_settings`] yourself.
///
/// Example `config/default.toml`:
///
/// ```toml
/// [i18n]
/// default_locale = "en"
/// languages = ["en", "fr", "es"]
/// locale_paths = ["locales", "vendor/locales"]
/// fallback_chain = ["en"]
/// ```
///
/// An absent `[i18n]` section means no i18n is configured;
/// `Translator::new(Locale::new("en"))` still works at runtime.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct I18nSettings {
    /// The locale used when nothing else picks one: no URL prefix,
    /// cookie or Accept-Language match. `None` means `"en"`.
    pub default_locale: Option<String>,

    /// The locales the project supports.
    /// `LocaleMiddleware` treats this as the allowlist when reading
    /// Accept-Language. An empty list activates every catalog found
    /// under `locale_paths`. Entries match file stems as locales, so
    /// `pt-BR` loads `pt_BR.json`.
    pub languages: Vec<String>,

    /// Directories holding catalog files at `<dir>/<lang>.json`.
    /// They are searched in order, so a
    /// later path can shadow an earlier one for the same key. An
    /// empty list skips the loader, which suits apps that call
    /// `add_locale` themselves.
    pub locale_paths: Vec<String>,

    /// Locales to try, in order, when a key is in neither the
    /// requested locale's catalog nor its base language. Use it when
    /// `default_locale` alone is too blunt, such as
    /// "fr-CA, then fr, then pt, then en".
    pub fallback_chain: Vec<String>,
}

with_setters!(I18nSettings {
    with_default_locale => default_locale: Option<String>,
    with_languages => languages: Vec<String>,
    with_locale_paths => locale_paths: Vec<String>,
    with_fallback_chain => fallback_chain: Vec<String>,
});

/// `Some("<redacted>")` for a set secret: `{:?}` of the settings must not print it.
fn redacted(v: &Option<String>) -> Option<&'static str> {
    v.as_ref().map(|_| "<redacted>")
}

/// A URL with its password masked.
fn redacted_url(v: &Option<String>) -> Option<String> {
    v.as_deref().map(crate::sql::connect_diagnosis::redact)
}

impl fmt::Debug for DatabaseSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseSettings")
            .field("url", &redacted_url(&self.url))
            .field("driver", &self.driver)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &redacted(&self.password))
            .field("password_file", &redacted(&self.password_file))
            .field("name", &self.name)
            .field("params", &redacted(&self.params))
            .field("backend", &self.backend)
            .field("pool_max_size", &self.pool_max_size)
            .field("pool_min_size", &self.pool_min_size)
            .field("pool_acquire_timeout_secs", &self.pool_acquire_timeout_secs)
            .field("pool_idle_timeout_secs", &self.pool_idle_timeout_secs)
            .field("pool_max_lifetime_secs", &self.pool_max_lifetime_secs)
            .field("pool_test_before_acquire", &self.pool_test_before_acquire)
            .field("pool_idle_ping_secs", &self.pool_idle_ping_secs)
            .field("sqlite_synchronous", &self.sqlite_synchronous)
            .field("sqlite_memory_stats", &self.sqlite_memory_stats)
            .field("sqlite_checkpoint_ms", &self.sqlite_checkpoint_ms)
            .finish()
    }
}

impl fmt::Debug for CacheSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheSettings")
            .field("backend", &self.backend)
            .field("redis_url", &redacted_url(&self.redis_url))
            .field("file_cache_dir", &self.file_cache_dir)
            .field("file_cache_max_entries", &self.file_cache_max_entries)
            .field("file_cache_max_bytes", &self.file_cache_max_bytes)
            .field("redis_connect_timeout_ms", &self.redis_connect_timeout_ms)
            .field("redis_command_timeout_ms", &self.redis_command_timeout_ms)
            .finish()
    }
}

impl fmt::Debug for MailSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailSettings")
            .field("backend", &self.backend)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_username", &self.smtp_username)
            .field("smtp_password", &redacted(&self.smtp_password))
            .field("smtp_tls", &self.smtp_tls)
            .field("smtp_timeout_secs", &self.smtp_timeout_secs)
            .field("from_address", &self.from_address)
            .field("server_email", &self.server_email)
            .field("email_subject_prefix", &self.email_subject_prefix)
            .field("admins", &self.admins)
            .field("managers", &self.managers)
            .field("allow_recipients", &self.allow_recipients)
            .field("file_email_dir", &self.file_email_dir)
            .finish()
    }
}

impl fmt::Debug for DiskSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskSettings")
            .field("driver", &self.driver)
            .field("cdn", &self.cdn)
            .field("root", &self.root)
            .field("base_url", &self.base_url)
            .field("endpoint", &self.endpoint)
            .field("public_endpoint", &self.public_endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &redacted(&self.secret_access_key))
            .field("path_style", &self.path_style)
            .field("account", &self.account)
            .field("account_key", &redacted(&self.account_key))
            .field("identity", &self.identity)
            .field("client_id", &self.client_id)
            .field("container", &self.container)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[database].pool_test_before_acquire` reaches the pool tuning, off when unset.
    #[test]
    fn pool_test_before_acquire_parses_into_the_tuning() {
        let unset: DatabaseSettings = toml::from_str("").expect("valid TOML");
        assert!(!unset.pool_tuning().test_before_acquire);
        let on: DatabaseSettings =
            toml::from_str("pool_test_before_acquire = true").expect("valid TOML");
        assert!(on.pool_tuning().test_before_acquire);
    }

    /// The idle ping threshold has a `[database]` key too.
    #[test]
    fn pool_idle_ping_secs_parses_into_the_tuning() {
        let unset: DatabaseSettings = toml::from_str("").expect("valid TOML");
        assert_eq!(unset.pool_tuning().idle_ping_after, None);
        let set: DatabaseSettings = toml::from_str("pool_idle_ping_secs = 90").expect("valid TOML");
        assert_eq!(
            set.pool_tuning().idle_ping_after,
            Some(Duration::from_secs(90))
        );
    }

    /// `[database].sqlite_synchronous` reaches the tuning; junk fails the parse.
    #[test]
    fn sqlite_synchronous_parses_into_the_tuning() {
        use crate::sql::SqliteSynchronous;
        let unset: DatabaseSettings = toml::from_str("").expect("valid TOML");
        assert_eq!(unset.pool_tuning().sqlite_synchronous, None);
        let set: DatabaseSettings =
            toml::from_str("sqlite_synchronous = \"full\"").expect("valid TOML");
        assert_eq!(
            set.pool_tuning().sqlite_synchronous,
            Some(SqliteSynchronous::Full)
        );
        // As the environment variable: any letter case.
        let upper: DatabaseSettings =
            toml::from_str("sqlite_synchronous = \"FULL\"").expect("valid TOML");
        assert_eq!(
            upper.pool_tuning().sqlite_synchronous,
            Some(SqliteSynchronous::Full)
        );
        assert!(toml::from_str::<DatabaseSettings>("sqlite_synchronous = \"fast\"").is_err());
    }

    /// The SQLite memory-statistics and checkpoint keys reach the tuning.
    #[test]
    fn sqlite_memory_stats_and_checkpoint_parse_into_the_tuning() {
        use crate::sql::SqliteCheckpoint;
        let unset: DatabaseSettings = toml::from_str("").expect("valid TOML");
        assert!(!unset.pool_tuning().sqlite_memory_stats);
        assert_eq!(unset.pool_tuning().sqlite_checkpoint, None);
        let set: DatabaseSettings =
            toml::from_str("sqlite_memory_stats = true\nsqlite_checkpoint_ms = 250")
                .expect("valid TOML");
        assert!(set.pool_tuning().sqlite_memory_stats);
        assert_eq!(
            set.pool_tuning().sqlite_checkpoint,
            Some(SqliteCheckpoint::Every(Duration::from_millis(250)))
        );
        let off: DatabaseSettings = toml::from_str("sqlite_checkpoint_ms = 0").expect("valid TOML");
        assert_eq!(
            off.pool_tuning().sqlite_checkpoint,
            Some(SqliteCheckpoint::Off)
        );
    }

    /// `{:?}` of the whole settings prints no secret.
    #[test]
    fn settings_debug_redacts_every_secret() {
        let mut s = Settings::default();
        s.database.url = Some("postgres://app:DBSECRET@db/app?password=QSECRET".into());
        s.database.password = Some("PARTSECRET".into());
        s.database.password_file = Some("FILESECRET".into());
        s.database.params = Some("password=PARAMSECRET".into());
        s.cache.redis_url = Some("redis://:REDISSECRET@cache:6379/0".into());
        s.mail.smtp_password = Some("SMTPSECRET".into());
        s.migrate.database_url = Some("postgres://migrator:MIGSECRET@db/app".into());
        let dbg = format!("{s:?} {s:#?}");
        for secret in [
            "DBSECRET",
            "QSECRET",
            "PARTSECRET",
            "FILESECRET",
            "PARAMSECRET",
            "REDISSECRET",
            "SMTPSECRET",
            "MIGSECRET",
        ] {
            assert!(!dbg.contains(secret), "{secret} in {dbg}");
        }
        assert!(
            dbg.contains("db/app") && dbg.contains("cache:6379"),
            "{dbg}"
        );
    }

    #[test]
    fn resolved_backend_uses_explicit_value() {
        let mut s = DatabaseSettings::default();
        s.backend = Some("mysql".into());
        s.url = Some("postgres://x".into()); // mismatched, explicit wins
        assert_eq!(s.resolved_backend(), Some("mysql"));
    }

    #[test]
    fn resolved_backend_canonicalizes_aliases() {
        let s = DatabaseSettings {
            backend: Some("postgresql".into()),
            ..Default::default()
        };
        assert_eq!(s.resolved_backend(), Some("postgres"));
        let s = DatabaseSettings {
            backend: Some("mariadb".into()),
            ..Default::default()
        };
        assert_eq!(s.resolved_backend(), Some("mysql"));
    }

    /// A typo is not Postgres: the connection refuses the same name.
    #[test]
    fn resolved_backend_of_an_unknown_name_is_none() {
        let s = DatabaseSettings {
            backend: Some("sqllite".into()),
            ..Default::default()
        };
        assert_eq!(s.resolved_backend(), None);
    }

    #[test]
    fn resolved_backend_sniffs_from_url_scheme() {
        let s = DatabaseSettings {
            url: Some("sqlite::memory:".into()),
            ..Default::default()
        };
        assert_eq!(s.resolved_backend(), Some("sqlite"));
        let s = DatabaseSettings {
            url: Some("mysql://root@localhost/x".into()),
            ..Default::default()
        };
        assert_eq!(s.resolved_backend(), Some("mysql"));
        let s = DatabaseSettings {
            url: Some("postgresql://x".into()),
            ..Default::default()
        };
        assert_eq!(s.resolved_backend(), Some("postgres"));
    }

    #[test]
    fn resolved_backend_none_when_neither_set() {
        let s = DatabaseSettings::default();
        assert_eq!(s.resolved_backend(), None);
    }

    // The optional AdminSettings fields default to None, so an
    // existing TOML file keeps working after an upgrade.
    #[test]
    fn admin_settings_extended_fields_default_to_none() {
        let s = AdminSettings::default();
        assert!(s.title.is_none());
        assert!(s.subtitle.is_none());
        assert!(s.logo_url.is_none());
        assert!(s.theme_mode.is_none());
        assert!(s.url_prefix.is_none());
        assert!(s.allowed_tables.is_empty());
        assert!(s.read_only_tables.is_empty());
        assert!(s.docs_link.is_none());
        assert!(s.session_timeout_minutes.is_none());
    }

    #[test]
    fn admin_session_timeout_takes_whole_minutes() {
        let read = |v: &str| {
            toml::from_str::<AdminSettings>(&format!("session_timeout_minutes = {v}"))
                .map(|s| s.session_timeout_minutes)
        };
        assert_eq!(read("15").unwrap(), Some(15));
        assert_eq!(read("0").unwrap(), Some(0));
        for bad in ["-1", "1.5", "\"soon\"", "true", "4294967296"] {
            assert!(read(bad).is_err(), "{bad}");
        }
        #[cfg(any(feature = "admin", feature = "tenancy"))]
        {
            let longest = AdminSettings::default().with_session_timeout_minutes(Some(u32::MAX));
            let secs = u64::from(u32::MAX) * 60;
            assert_eq!(longest.session_timeout().unwrap().as_secs(), secs);
        }
    }

    #[test]
    fn admin_docs_link_is_a_switch_or_a_checked_url() {
        let read = |line: &str| toml::from_str::<AdminSettings>(line);
        assert_eq!(
            read("docs_link = false").unwrap().docs_link,
            Some(DocsLink::hidden())
        );
        assert_eq!(
            read(r#"docs_link = "/help""#).unwrap().docs_link,
            Some(DocsLink::to("/help").unwrap())
        );
        for bad in ["\"javascript:alert(1)\"", "\"//evil.example\"", "7", "[]"] {
            assert!(read(&format!("docs_link = {bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn admin_settings_parses_full_section() {
        let toml = r##"
title = "Acme Admin"
subtitle = "Tenant management"
logo_url = "/assets/acme.png"
theme_mode = "dark"
url_prefix = "/admin"
allowed_tables = ["post", "author"]
read_only_tables = ["audit_log"]
"##;
        let parsed: AdminSettings = toml::from_str(toml).expect("valid TOML");
        assert_eq!(parsed.title.as_deref(), Some("Acme Admin"));
        assert_eq!(parsed.subtitle.as_deref(), Some("Tenant management"));
        assert_eq!(parsed.logo_url.as_deref(), Some("/assets/acme.png"));
        assert_eq!(parsed.theme_mode.as_deref(), Some("dark"));
        assert_eq!(parsed.url_prefix.as_deref(), Some("/admin"));
        assert_eq!(parsed.allowed_tables, vec!["post", "author"]);
        assert_eq!(parsed.read_only_tables, vec!["audit_log"]);
    }
}

/// `[migrate]`: engine v2 migrate behaviour.
///
/// ```toml
/// [migrate]
/// engine = "v2"                 # boot refuses files or a missing dir that say otherwise
/// boot = "migrate"              # "wait": a Job migrates, pods wait at /ready 503; "off"
/// boot_stale_after_secs = 120   # a booting waiter gives up on a hung lock holder
/// fleet_parallel = 4            # tenants migrated at once at boot
/// fleet_canaries = ["acme"]     # migrated first; a failure stops the fleet
/// fleet_max_failures = 10       # stop after more tenants failed
/// fleet_active_only = false     # inactive tenants are migrated too by default
/// table_lock_timeout_secs = 5   # a migration statement waits this long for a lock
/// database_url = "postgres://migrator@db:5432/app"  # direct, past a transaction pooler
/// ```
#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
#[non_exhaustive]
pub struct MigrateSettings {
    /// `"v1"` or `"v2"`: the engine boot runs, whatever the files say. A
    /// missing migrations dir or files of the other engine refuse boot.
    /// `None` reads the engine from the files and the database.
    pub engine: Option<String>,
    /// What `runserver` does at boot: `"migrate"` (the default), `"wait"`
    /// (serve `/ready` 503 until the database, and under tenancy every
    /// tenant, reaches this binary's head; another process migrates) or
    /// `"off"`. Set it or `[server] migrate_on_boot`, not both.
    pub boot: Option<String>,
    /// A booting replica waiting for the migrate lock exits when the
    /// holder's heartbeat is older than this. `None` means 120.
    pub boot_stale_after_secs: Option<u64>,
    /// Tenants the boot fleet migrates at once; `None` means one by one.
    pub fleet_parallel: Option<usize>,
    /// Tenants the boot fleet migrates first; a failure stops the fleet.
    /// A slug no tenant has is warned about and skipped.
    pub fleet_canaries: Vec<String>,
    /// The boot fleet stops after more tenants than this failed.
    pub fleet_max_failures: Option<usize>,
    /// The boot fleet leaves inactive tenants out.
    pub fleet_active_only: bool,
    /// How long a migration statement waits for a table or row lock, both
    /// engines; `--table-lock-timeout` beats it. `None` means 5.
    pub table_lock_timeout_secs: Option<u64>,
    /// The database migrations connect to, when the app's URL goes through
    /// a transaction-mode pooler: boot migrate, wait mode, the migrate verbs
    /// and, under tenancy, the registry and schema-mode tenants. `None`
    /// uses the app's URL. Also `RUSTANGO__MIGRATE__DATABASE_URL`.
    pub database_url: Option<String>,
}

impl fmt::Debug for MigrateSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MigrateSettings")
            .field("engine", &self.engine)
            .field("boot", &self.boot)
            .field("boot_stale_after_secs", &self.boot_stale_after_secs)
            .field("fleet_parallel", &self.fleet_parallel)
            .field("fleet_canaries", &self.fleet_canaries)
            .field("fleet_max_failures", &self.fleet_max_failures)
            .field("fleet_active_only", &self.fleet_active_only)
            .field("table_lock_timeout_secs", &self.table_lock_timeout_secs)
            .field("database_url", &redacted_url(&self.database_url))
            .finish()
    }
}
