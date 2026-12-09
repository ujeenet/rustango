//! The `DatabaseTenant<DB>` extractor, for tenants whose data lives
//! in SQLite or MySQL. Database mode only. Postgres tenants use
//! [`super::Tenant`] instead.
//!
//! The app installs one [`DatabaseTenantContext<DB>`] at boot, so the
//! whole process uses a single backend type for tenant data.
//!
//! ```ignore
//! use rustango::tenancy::extractors::DatabaseTenant;
//! use rustango::sql::sqlx;
//!
//! async fn list_posts(mut t: DatabaseTenant<sqlx::Sqlite>) -> impl IntoResponse {
//!     let rows = sqlx::query!("SELECT id, title FROM post")
//!         .fetch_all(t.conn()).await?;
//!     Json(rows)
//! }
//! ```
//!
//! For the ORM, take [`super::TenantScope`] (or [`super::Tenant<DB>`]
//! on SQLite and MySQL) instead: it reads the same context and hands out the tenant's
//! [`crate::sql::Pool`], so `insert_pool`, `save` and `fetch` work, and
//! it holds no connection until a query runs.
//!
//! ```ignore
//! async fn add_post(t: TenantScope) -> Result<String, (StatusCode, String)> {
//!     let mut post = Post { id: Auto::default(), title: "hello".into() };
//!     post.insert(t.pool()).await.map_err(rustango::server_error)?;
//!     let n = Post::objects().count(t.pool()).await.map_err(rustango::server_error)?;
//!     Ok(format!("{}: {n} post(s)", t.org.slug))
//! }
//! ```

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::core::tenant::Org;
use crate::tenancy::TenantDb;
use crate::tenancy::{session::SessionSecret, ChainResolver, DatabaseConn, DatabasePools};

/// What the [`DatabaseTenant`] extractor reads from request
/// extensions. `DB` is the tenant-data backend, `sqlx::Sqlite` or
/// `sqlx::MySql`. The registry pool is the backend-erasing
/// [`crate::sql::Pool`], so an app can be all SQLite, or mix a
/// Postgres registry with SQLite tenants.
///
/// Built once at boot and cloned into every request.
#[non_exhaustive]
pub struct DatabaseTenantContext<DB: TenantDb> {
    /// Tenant-data pools for this backend.
    pub pools: Arc<DatabasePools<DB>>,
    /// Resolver chain. It works on any backend.
    pub resolver: ChainResolver,
    /// Key that signs tenant session cookies.
    pub session_secret: SessionSecret,
    /// Key that signs operator session cookies.
    pub operator_secret: SessionSecret,
    /// The registry pool, on any backend, so an all-SQLite stack
    /// needs no Postgres at all.
    pub registry: crate::sql::Pool,
}

impl<DB: TenantDb> DatabaseTenantContext<DB> {
    /// The context a database-mode stack reads; built once at boot.
    #[must_use]
    pub fn new(
        pools: Arc<DatabasePools<DB>>,
        resolver: ChainResolver,
        session_secret: SessionSecret,
        operator_secret: SessionSecret,
        registry: crate::sql::Pool,
    ) -> Self {
        Self {
            pools,
            resolver,
            session_secret,
            operator_secret,
            registry,
        }
    }
}

/// Resolves the request's tenant from the registry, then hands the
/// handler a connection on the configured backend. The extractor owns
/// that connection and returns it to the pool when the handler ends.
///
/// This is the non-Postgres twin of [`super::Tenant`]. Pick the one
/// that matches your backend. Its connection takes the `_on` reads
/// (`fetch_on`, `count_on`); for ORM writes use [`super::TenantScope`],
/// whose pool is the same tenant's.
pub struct DatabaseTenant<DB: TenantDb> {
    pub org: Org,
    conn: DatabaseConn<DB>,
}

impl<DB: TenantDb> DatabaseTenant<DB> {
    /// Borrow the tenant's connection. The ORM's `_on` queries take it
    /// as is (`Post::objects().fetch_on(t.conn())`); inside is a
    /// `sqlx::pool::PoolConnection<DB>`, an sqlx executor through
    /// `&mut **t.conn()`.
    pub fn conn(&mut self) -> &mut DatabaseConn<DB> {
        &mut self.conn
    }

    /// Take the connection out. Use it in a handler that is done with
    /// the database but still has slow work to do.
    #[must_use]
    pub fn into_conn(self) -> DatabaseConn<DB> {
        self.conn
    }

    /// **For tests only.** Build one from an `Org` and a connection,
    /// skipping the resolver chain. Mirrors `Tenant::for_test`.
    #[cfg(any(test, feature = "test_utils"))]
    #[must_use]
    pub fn for_test(org: Org, conn: DatabaseConn<DB>) -> Self {
        Self { org, conn }
    }
}

/// Why the [`DatabaseTenant`] extractor failed. It has the same
/// shape as [`super::TenantRejection`], but is a separate type so
/// the compiler catches a mix-up.
#[derive(Debug)]
#[non_exhaustive]
pub enum DatabaseTenantRejection {
    /// No `DatabaseTenantContext` extension, so the server was not
    /// built for this backend.
    MissingContext,
    /// No `Org` matches the request.
    NotFound,
    /// The resolver or the pool acquire failed in the driver.
    Internal(String),
    /// Too many tenant pools are being built: a 503 with `Retry-After`.
    Busy,
}

impl From<crate::tenancy::TenancyError> for DatabaseTenantRejection {
    fn from(e: crate::tenancy::TenancyError) -> Self {
        match e {
            crate::tenancy::TenancyError::PoolBusy
            | crate::tenancy::TenancyError::TenantConnBusy { .. } => Self::Busy,
            e => Self::Internal(e.to_string()),
        }
    }
}

impl IntoResponse for DatabaseTenantRejection {
    fn into_response(self) -> Response {
        use crate::http::api_errors::ApiError;
        match self {
            Self::MissingContext => ApiError::logged(
                StatusCode::INTERNAL_SERVER_ERROR,
                "extractors::database_tenant",
                "DatabaseTenantContext not installed — the server wasn't built \
                 with `Cli::tenants::<DB>()` for the matching backend.",
            ),
            Self::NotFound => ApiError::not_found("tenant not found"),
            Self::Internal(msg) => ApiError::logged(
                StatusCode::INTERNAL_SERVER_ERROR,
                "extractors::database_tenant",
                msg,
            ),
            Self::Busy => return crate::tenancy::TenancyError::pool_busy_response(),
        }
        .into_response()
    }
}

impl<S, DB> FromRequestParts<S> for DatabaseTenant<DB>
where
    S: Send + Sync,
    DB: TenantDb + 'static,
{
    type Rejection = DatabaseTenantRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let mounted = super::MountedTenantContext::of(&parts.extensions)
            .ok_or(DatabaseTenantRejection::MissingContext)?;
        let ctx = mounted
            .database::<DB>()
            .ok_or(DatabaseTenantRejection::MissingContext)?
            .clone();
        let org = mounted
            .resolve(parts)
            .await
            .map_err(DatabaseTenantRejection::from)?
            .map(std::sync::Arc::unwrap_or_clone)
            .ok_or(DatabaseTenantRejection::NotFound)?;
        let conn = ctx
            .pools
            .acquire(&org)
            .await
            .map_err(DatabaseTenantRejection::from)?;
        Ok(DatabaseTenant { org, conn })
    }
}
