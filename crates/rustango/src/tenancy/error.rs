//! Tenancy errors.

use crate::sql::sqlx;

use super::secrets::SecretsError;

/// Errors raised while resolving, provisioning, or operating on
/// tenants.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TenancyError {
    /// Per-request tenant resolution failed — no `Org` matched the
    /// request's host / path / header / port. The handler should
    /// usually surface this as 404.
    #[error("tenant resolution failed: {0}")]
    Resolution(String),

    /// User-supplied data (slug, host_pattern, database_url shape)
    /// is internally inconsistent or violates a uniqueness invariant.
    #[error("tenancy validation: {0}")]
    Validation(String),

    /// A `manage` verb got wrong arguments, or `--help`.
    #[error(transparent)]
    Usage(crate::cli_args::ArgError),

    /// `Org.database_url` resolution via [`super::SecretsResolver`]
    /// failed (vault outage, missing env var, malformed reference).
    /// `migrate_tenants` skips the affected tenant and logs; the
    /// resolver layer surfaces it as a hard error.
    #[error(transparent)]
    Secrets(#[from] SecretsError),

    /// Migration runner errors (file I/O, JSON, validation, SQL)
    /// surfaced from `crate::migrate::MigrateError` while running
    /// per-tenant migrations.
    #[error(transparent)]
    Migrate(#[from] rustango::migrate::MigrateError),

    /// Per-tenant query orchestration errors (compile/validation/SQL)
    /// surfaced from `crate::sql::ExecError`.
    #[error(transparent)]
    Exec(#[from] rustango::sql::ExecError),

    /// A `schema = "…"` name that cannot be given, or a sibling database
    /// (Postgres: schema) another owner has (`[tenancy.schema_aliases]`).
    #[error(transparent)]
    SchemaAlias(#[from] rustango::sql::SchemaAliasError),

    /// A login lacks rights on the sibling databases (Postgres: schemas)
    /// of `[tenancy.schema_aliases]`; the report names them and the grants.
    #[error("tenancy validation: {}", .report.refusal(.subject))]
    #[non_exhaustive]
    SiblingRights {
        subject: &'static str,
        report: Box<super::rights::RightsReport>,
    },

    /// SQL or pool-management failure (raw sqlx error).
    #[error("{}", crate::sql::driver_message(.0))]
    Driver(sqlx::Error),

    /// An [`on_tenant_migrated`](super::TenantPools::on_tenant_migrated)
    /// hook failed or panicked after the tenant's migrations went in.
    #[error("tenant `{slug}`: {applied} migration(s) were applied, but the on_tenant_migrated hook failed: {reason}")]
    #[non_exhaustive]
    MigratedHook {
        slug: String,
        applied: usize,
        reason: String,
    },

    /// An app's provisioning hook failed or panicked:
    /// [`on_tenant_provisioned`](super::TenantPools::on_tenant_provisioned),
    /// [`on_first_admin`](super::TenantPools::on_first_admin) or
    /// [`on_tenant_purged`](super::TenantPools::on_tenant_purged). The run
    /// shows a reference; `reason` is in the server log.
    #[error("tenant `{slug}`: the app's {hook} hook failed: {reason}")]
    #[non_exhaustive]
    ProvisionHook {
        slug: String,
        hook: &'static str,
        reason: String,
    },

    /// A name-only tenant could not be given a slug, a database name or a
    /// server.
    #[error("tenancy validation: {0}")]
    Naming(#[from] NamingError),

    /// A new tenant's name is another's: a tenant, a run or something on the
    /// server has it.
    #[error("tenancy validation: {0}")]
    Taken(#[from] TakenName),

    /// I/O failure when writing user-facing output through the
    /// `manage` runner's writer (broken pipe etc.).
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// No password-hashing slot freed up in time. Answer 503.
    #[error("password hashing is busy")]
    Busy,

    /// Too many tenant pools are being built; see
    /// [`super::TenantPoolsConfig::max_pool_builds_per_minute`]. Answer 503.
    #[error("tenant pool builds are busy")]
    PoolBusy,

    /// Every held connection of a schema-mode tenant stayed taken past the
    /// acquire timeout; see
    /// [`super::TenantPoolsConfig::scoped_held_pool_max_connections`].
    #[error(
        "tenant `{slug}`: all {max} held connection(s) busy past the acquire timeout; \
         another request holds Tenant::conn, or one request asked for two"
    )]
    TenantConnBusy { slug: String, max: u32 },

    /// The tenant's migrations failed: it serves maintenance until a run
    /// applies them (8.3). Answer 503.
    #[error("tenant `{slug}` is in maintenance: its migrations must be run")]
    Maintenance { slug: String },

    /// A schema tenant's login role is missing or lacks its rights, and
    /// this path (a job worker, a sweep) never sets it up: that writes to
    /// the registry.
    #[error(
        "tenant role `{role}` of `{slug}` may not use its schema yet; background work \
         never sets it up: run `ensure-tenant-roles --tenant {slug}`"
    )]
    #[non_exhaustive]
    RoleNotReady { slug: String, role: String },

    /// Storage a purge could not drop in time: another session holds a lock
    /// on it. Nothing of it was dropped; run the purge again.
    #[error(
        "{what} is in use: another session holds it open or locked (a transaction, a backup \
         or a migration), so it was not dropped; end that session and purge again"
    )]
    #[non_exhaustive]
    InUse { what: String },

    /// A purge that stopped after something was gone; the report has what
    /// and how much. The tenant is off: purge it again to finish.
    #[error("{}", stopped(.source, .report))]
    #[non_exhaustive]
    PurgeStopped {
        report: Box<super::decommission::Report>,
        source: Box<TenancyError>,
    },

    /// A schema-mode tenant where only database mode works: a non-Postgres
    /// backend, or a database-mode-only path.
    #[error(
        "tenancy validation: org `{slug}` is schema-mode, which this path does not serve \
         (schema mode needs Postgres and the scoped pool); use `storage_mode = 'database'` \
         with its own `database_url`"
    )]
    #[non_exhaustive]
    SchemaModeUnsupported { slug: String },

    /// A tenant whose pool needs a `database_url` and has none.
    #[error(
        "tenancy validation: org `{slug}` has no `database_url`; a database-mode tenant needs \
         one (or `TenantPools::url_template`)"
    )]
    #[non_exhaustive]
    MissingDatabaseUrl { slug: String },

    /// A database-mode SQLite tenant whose file is not there (purged, or
    /// never provisioned). A tenant pool never creates one.
    #[error(
        "tenancy validation: the database file of tenant `{slug}` does not exist; \
         only provisioning creates it"
    )]
    #[non_exhaustive]
    DatabaseMissing { slug: String },

    /// The tenant's `backend_kind` is not the backend this process serves.
    #[error(
        "tenancy validation: org `{slug}` is configured for backend `{org}` but this process \
         serves `{serving}`; fix it with `repair-tenant` or route it to the matching server"
    )]
    #[non_exhaustive]
    BackendMismatch {
        slug: String,
        org: crate::core::tenant::BackendKind,
        serving: crate::core::tenant::BackendKind,
    },

    /// The registry was made by an older rustango and is not migrated.
    #[error(
        "the registry database is older than this app: run `migrate` (engine v2: \
         `dbmigrate apply`), then start again ({detail})"
    )]
    #[non_exhaustive]
    RegistryBehind { detail: String },

    /// A registry row whose stored storage mode or backend no variant reads.
    #[error("tenancy validation: {0}")]
    BadOrgRow(crate::core::tenant::BadOrgRow),

    /// A [`super::HeaderResolver`] with no allow list on the prod tier: any
    /// client could pick any tenant.
    #[error(
        "tenancy validation: the `{header}` header resolver lets any client pick any tenant; \
         set `HeaderResolver::allow_only([..])`, or `allow_any_tenant(\"reason\")` when every \
         credential is tenant-scoped"
    )]
    #[non_exhaustive]
    OpenHeaderResolver { header: String },

    /// A tenant login could not be derived, parsed or managed.
    #[error(transparent)]
    Login(#[from] super::logins::LoginError),

    /// A role or grant change the anti-escalation rule refused.
    #[error(transparent)]
    GrantRefused(#[from] crate::auth::permissions::GrantRefusal),

    /// An app [`PermissionSource`](crate::auth::permissions::PermissionSource)
    /// failed; the check fails closed.
    #[error(transparent)]
    PermissionSource(#[from] crate::auth::permissions::PermissionSourceError),
}

fn stopped(why: &dyn std::fmt::Display, report: &super::decommission::Report) -> String {
    let gone = report.already_gone().unwrap_or_default();
    format!("{why}. Already gone: {gone}. The tenant is switched off; purge it again to finish")
}

crate::sql::from_driver!(TenancyError, Driver);
crate::sql::retry_error!(TenancyError, [Exec, Migrate], driver Driver);

/// A storage mode or backend name that names no variant.
impl From<crate::core::UnknownVariant> for TenancyError {
    fn from(e: crate::core::UnknownVariant) -> Self {
        Self::Validation(e.to_string())
    }
}

impl From<rustango::sql::UnsavedRow> for TenancyError {
    fn from(e: rustango::sql::UnsavedRow) -> Self {
        Self::Exec(e.into())
    }
}

impl TenancyError {
    /// A failed drop of `what`: [`Self::InUse`] when a lock wait ran out.
    pub(crate) fn of_drop(e: crate::sql::ExecError, what: impl FnOnce() -> String) -> Self {
        if e.is_lock_wait() {
            return Self::InUse { what: what() };
        }
        e.into()
    }

    /// The 503 for [`Self::PoolBusy`], with `Retry-After`.
    pub(crate) fn pool_busy_response() -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let err =
            crate::http::api_errors::ApiError::unavailable("tenant is starting up, try again", 1);
        crate::http::error_pages::with_page_words(err.into_response())
    }

    /// The 503 a tenant in maintenance answers, with `Retry-After`.
    pub(crate) fn maintenance_response() -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let err = crate::http::api_errors::ApiError::unavailable(
            "this tenant is in maintenance: migrations must be run",
            60,
        );
        crate::http::error_pages::with_page_words(err.into_response())
    }

    /// What a purge that stopped had already removed.
    pub(crate) fn already_gone(&self) -> Option<String> {
        match self {
            Self::PurgeStopped { report, .. } => report.already_gone(),
            _ => None,
        }
    }

    /// The text of an error the operator can act on; `None` for a cause to withhold (#2171).
    pub(crate) fn user_facing(&self) -> Option<String> {
        match self {
            Self::Busy | Self::PoolBusy => Some(self.to_string()),
            _ => self.refusal(),
        }
    }

    /// A refused request's text without the variant's log prefix: `Validation`
    /// and the typed conditions, which name no secret.
    pub(crate) fn refusal(&self) -> Option<String> {
        match self {
            Self::Validation(m) => Some(m.clone()),
            Self::Usage(e) => Some(e.to_string()),
            Self::SchemaModeUnsupported { .. }
            | Self::MissingDatabaseUrl { .. }
            | Self::DatabaseMissing { .. }
            | Self::BackendMismatch { .. }
            | Self::BadOrgRow(_)
            | Self::OpenHeaderResolver { .. }
            | Self::InUse { .. }
            | Self::SchemaAlias(_)
            | Self::Naming(_)
            | Self::Taken(_)
            | Self::SiblingRights { .. } => {
                let text = self.to_string();
                Some(
                    text.strip_prefix("tenancy validation: ")
                        .unwrap_or(&text)
                        .to_owned(),
                )
            }
            Self::PurgeStopped { report, source } => {
                source.refusal().map(|why| stopped(&why, report))
            }
            // Login errors carry no driver text: a failed step keeps its code only.
            Self::Login(_) => Some(self.to_string()),
            _ => None,
        }
    }
}

/// Why a tenant made from a name alone could not be filled in.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NamingError {
    /// Neither a slug nor a display name.
    #[error("a new tenant needs a name or a slug")]
    NoName,
    /// `base`, `base-2` … `base-99` and five random suffixes are all taken.
    #[error("every slug made from `{base}` is taken; give the tenant a slug")]
    SlugsTaken { base: String },
    /// The app's rule gave only taken database names.
    #[error(
        "no free database name after {tries} tries on server `{server}`; check \
         [tenancy.provision] database_name"
    )]
    DatabaseNamesTaken { server: String, tries: usize },
    /// Several saved servers fit and none is the default.
    #[error(
        "{saved} database servers are saved and none is the default: set [tenancy.provision] \
         default_server, keep exactly one active, or name a server"
    )]
    NoDefaultServer { saved: usize },
    /// No saved server, on a registry without schemas.
    #[error(
        "no saved database server for the tenant's database: save one, or name a database URL"
    )]
    NoServer,
}

/// The name a new tenant could not have. What has it may belong to a create
/// that still runs, so no text says to drop it. A login is the exception: a
/// create makes the database first, so a login without one belongs to no run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TakenName {
    /// Another tenant has the slug.
    #[error("tenant slug `{0}` already exists")]
    Slug(String),
    /// Another run is creating the slug's tenant.
    #[error("{why}")]
    #[non_exhaustive]
    SlugInProgress { slug: String, why: String },
    /// The schema is there.
    #[error(
        "schema `{0}` already exists — choose another schema name; it may belong to another \
         tenant or to a create that is still running"
    )]
    Schema(String),
    /// The database is on the server.
    #[error("database `{0}` already exists — choose another slug or database name")]
    Database(String),
    /// A tenant has the database.
    #[error(
        "database `{name}` on server `{server}` belongs to tenant `{tenant}` — choose another \
         slug or database name"
    )]
    #[non_exhaustive]
    DatabaseOf {
        name: String,
        server: String,
        tenant: String,
    },
    /// Another run is creating the database.
    #[error(
        "another run is creating database `{name}` on server `{server}`; try again in a few minutes"
    )]
    #[non_exhaustive]
    DatabaseInProgress { name: String, server: String },
    /// The login is on the server.
    #[error(
        "login `{0}` already exists — choose another slug or database name. A tenant database \
         dropped by hand leaves its login behind; when nothing uses the login, drop it to have \
         the name again"
    )]
    Login(String),
}

impl From<crate::core::tenant::BadOrgRow> for TenancyError {
    fn from(row: crate::core::tenant::BadOrgRow) -> Self {
        Self::BadOrgRow(row)
    }
}

impl From<crate::cli_args::ArgError> for TenancyError {
    fn from(e: crate::cli_args::ArgError) -> Self {
        Self::Usage(e)
    }
}
