//! Tenancy errors.
//!
//! Slice 1 ships a small surface — `Resolution`, `Validation`,
//! `Driver`. Later slices will grow the variants (e.g. `SecretsResolve`,
//! `PoolExhausted`, `MissingApex`).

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

    /// SQL or pool-management failure (raw sqlx error).
    #[error("{}", crate::sql::driver_message(.0))]
    Driver(sqlx::Error),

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
}
crate::sql::from_driver!(TenancyError, Driver);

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
    /// The 503 for [`Self::PoolBusy`], with `Retry-After`.
    pub(crate) fn pool_busy_response() -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let mut resp = crate::http::api_errors::ApiError::service_unavailable(
            "tenant is starting up, try again",
        )
        .into_response();
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, 1u64.into());
        resp
    }

    /// The 503 a tenant in maintenance answers, with `Retry-After`.
    pub(crate) fn maintenance_response() -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let mut resp = crate::http::api_errors::ApiError::service_unavailable(
            "this tenant is in maintenance: migrations must be run",
        )
        .into_response();
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, 60u64.into());
        resp
    }

    /// The text of an error the operator can act on; `None` for a cause to withhold (#2171).
    pub(crate) fn user_facing(&self) -> Option<String> {
        match self {
            // The variant's prefix is for logs, not for the operator.
            Self::Validation(m) => Some(m.clone()),
            Self::Busy | Self::PoolBusy => Some(self.to_string()),
            _ => None,
        }
    }
}

impl From<crate::core::tenant::BadOrgRow> for TenancyError {
    fn from(row: crate::core::tenant::BadOrgRow) -> Self {
        Self::Validation(row.to_string())
    }
}

impl From<crate::cli_args::ArgError> for TenancyError {
    fn from(e: crate::cli_args::ArgError) -> Self {
        Self::Validation(e.0)
    }
}
