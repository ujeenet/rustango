//! Axum authentication middlewares and extractors.
//!
//! # Usage
//!
//! ```ignore
//! use rustango::tenancy::auth_backends::{ModelBackend, ApiKeyBackend, AuthBackend};
//! use rustango::tenancy::middleware::{RouterAuthExt, CurrentUser};
//! use std::sync::Arc;
//!
//! let backends: Vec<Arc<dyn AuthBackend>> = vec![
//!     Arc::new(ModelBackend),
//!     Arc::new(ApiKeyBackend),
//! ];
//!
//! let app = Router::new()
//!     .route("/profile", get(profile))
//!     .route("/posts/new", post(create_post))
//!         .require_perm("post.add")   // inner — checked after auth
//!     .require_auth(backends);        // outer — checked first
//!
//! async fn profile(CurrentUser(user): CurrentUser) -> impl IntoResponse {
//!     match user {
//!         Some(u) => format!("hello {}", u.username).into_response(),
//!         None    => StatusCode::UNAUTHORIZED.into_response(),
//!     }
//! }
//! ```

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;

use crate::http::api_errors::ApiError;
use crate::sql::Pool;
use crate::tenancy::extractors::MountedTenantContext;

use super::auth_backends::{AuthError, AuthUser, BoxedBackend};
use super::permissions;
use super::{Org, TenancyError};

// ------------------------------------------------------------------ AuthenticatedUser

/// The resolved identity injected into request extensions by
/// [`RouterAuthExt::require_auth`]. Consume via the [`CurrentUser`]
/// extractor.
#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub id: i64,
    pub username: String,
    pub is_superuser: bool,
}

impl From<AuthUser> for AuthenticatedUser {
    fn from(u: AuthUser) -> Self {
        Self {
            id: u.id,
            username: u.username,
            is_superuser: u.is_superuser,
        }
    }
}

// ------------------------------------------------------------------ CurrentUser extractor

/// Axum extractor that reads the [`AuthenticatedUser`] injected by
/// [`RouterAuthExt::require_auth`]. Returns `None` for anonymous requests
/// (when the middleware is not in the stack).
///
/// ```ignore
/// async fn handler(CurrentUser(user): CurrentUser) -> impl IntoResponse {
///     match user {
///         Some(u) => format!("hello {}", u.username).into_response(),
///         None    => StatusCode::UNAUTHORIZED.into_response(),
///     }
/// }
/// ```
pub struct CurrentUser(pub Option<AuthenticatedUser>);

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(CurrentUser(
            parts.extensions.get::<AuthenticatedUser>().cloned(),
        ))
    }
}

// ------------------------------------------------------------------ Tenant pool resolution

/// This request's Org, from the context [`MountedTenantContext`] picks.
/// `None` when no context is mounted; `Some(Ok(None))` for an unknown tenant.
pub(crate) async fn request_org(
    parts: &Parts,
    ext: &axum::http::Extensions,
) -> Option<Result<Option<Arc<Org>>, TenancyError>> {
    Some(MountedTenantContext::of(ext)?.resolve(parts).await)
}

/// Signing keys and registry pool of the mounted tenant context.
pub(crate) struct SessionKeys<'a> {
    pub session: &'a crate::tenancy::session::SessionSecret,
    pub operator: &'a crate::tenancy::session::SessionSecret,
    pub registry: Pool,
}

/// The mounted context's [`SessionKeys`]. `None` when no context is mounted.
pub(crate) fn session_keys(ext: &axum::http::Extensions) -> Option<SessionKeys<'_>> {
    Some(MountedTenantContext::of(ext)?.session_keys())
}

/// `org`'s data pool, from the same context as `request_org`.
/// `None` when no context is mounted.
pub(crate) async fn request_pool(
    ext: &axum::http::Extensions,
    org: &Org,
) -> Option<Result<Pool, TenancyError>> {
    Some(MountedTenantContext::of(ext)?.pool_for(ext, org).await)
}

/// The tenant and pool this request's credential must be checked
/// against — resolved from **this request**, never captured when the
/// router was built.
///
/// **Fails closed.** No context, no tenant, or a resolver error all
/// reject — an unresolvable tenant is exactly the case where guessing
/// is what the vulnerability was.
async fn tenant_pool(
    parts: &Parts,
    ext: &axum::http::Extensions,
) -> Result<(Arc<Org>, Pool), Response> {
    let org = match request_org(parts, ext).await {
        Some(Ok(Some(org))) => org,
        Some(Ok(None)) => return Err(ApiError::not_found("unknown tenant").into_response()),
        Some(Err(e)) => {
            tracing::error!(target: "rustango::tenancy::middleware", error = %e, "require_auth: tenant resolution failed");
            return Err(ApiError::internal("tenant resolution failed").into_response());
        }
        None => {
            tracing::error!(
                target: "rustango::tenancy::middleware", "require_auth ran without a tenant context in request extensions — \
                 mount the tenancy layer (server::Builder::tenant_pools) ahead of it"
            );
            return Err(ApiError::internal("tenant context missing").into_response());
        }
    };
    match request_pool(ext, &org).await {
        Some(Ok(pool)) => Ok((org, pool)),
        Some(Err(TenancyError::PoolBusy)) => Err(TenancyError::pool_busy_response()),
        Some(Err(TenancyError::Maintenance { .. })) => Err(TenancyError::maintenance_response()),
        Some(Err(e)) => {
            tracing::error!(target: "rustango::tenancy::middleware", error = %e, slug = %org.slug, "require_auth: tenant pool failed");
            Err(ApiError::internal("tenant pool unavailable").into_response())
        }
        None => Err(ApiError::internal("tenant context missing").into_response()),
    }
}

// ------------------------------------------------------------------ Internal states

#[derive(Clone)]
struct AuthState {
    backends: Arc<Vec<BoxedBackend>>,
    required: bool, // false = optional_auth
}

#[derive(Clone)]
struct PermState {
    codename: &'static str,
}

// ------------------------------------------------------------------ Middleware handlers

async fn auth_middleware(
    State(state): State<AuthState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // Backends read the request's own parts: no copy of headers or extensions.
    let (mut parts, body) = req.into_parts();

    // The tenant for THIS request, not for the router.
    let (org, pool) = match tenant_pool(&parts, &parts.extensions).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    // Tokens bind to the org id, so an org without one cannot authenticate.
    let Some(tenant) = super::TenantSlug::of(&org) else {
        tracing::error!(target: "rustango::tenancy::middleware", slug = %org.slug, "require_auth: resolved org has no id");
        return ApiError::internal("tenant has no id").into_response();
    };
    // An outer layer already bound another tenant: never mix the two.
    if parts
        .extensions
        .get::<super::TenantSlug>()
        .is_some_and(|t| *t != tenant)
    {
        return ApiError::forbidden("tenant mismatch").into_response();
    }
    // Scope the Basic and API-key limits to this tenant and client, for the
    // backends only: both are put back once they have run.
    let client_ip =
        crate::auth::login_throttle::ClientIp::from_parts(&parts.extensions, &parts.headers);
    let outer_tenant = parts.extensions.insert(tenant.clone());
    let outer_ip = parts.extensions.insert(client_ip);

    let mut authenticated: Option<AuthUser> = None;
    let mut error_response: Option<Response> = None;

    for backend in state.backends.iter() {
        match backend.authenticate(&parts, &pool).await {
            Ok(Some(user)) => {
                authenticated = Some(user);
                break;
            }
            Ok(None) => {}
            Err(AuthError::Inactive) => {
                error_response = Some(ApiError::forbidden("account inactive").into_response());
                break;
            }
            Err(AuthError::Refused(refused)) => {
                error_response = Some(refused.into_response());
                break;
            }
            // A failed lookup is an outage, not a bad credential: a 401
            // would make clients drop a valid token.
            Err(e @ (AuthError::Database(_) | AuthError::Exec(_))) => {
                let status = StatusCode::SERVICE_UNAVAILABLE;
                error_response = Some(ApiError::logged(status, "require_auth", e).into_response());
                break;
            }
            Err(e @ AuthError::InvalidToken) => {
                error_response = Some(ApiError::unauthorized(e.to_string()).into_response());
                break;
            }
        }
    }
    restore(&mut parts.extensions, outer_tenant);
    restore(&mut parts.extensions, outer_ip);
    let sent = crate::auth::bearer::Sent::of(&parts.headers);
    let mut req = Request::from_parts(parts, body);

    if let Some(resp) = error_response {
        return crate::auth::bearer::challenge(resp, sent);
    }

    match authenticated {
        Some(user) => {
            req.extensions_mut().insert(AuthenticatedUser::from(user));
            req.extensions_mut().insert(tenant);
            next.run(req).await
        }
        None if state.required => crate::auth::bearer::challenge(
            ApiError::unauthorized("authentication required").into_response(),
            sent,
        ),
        None => next.run(req).await,
    }
}

/// Put back what `ext` held of `T` before a temporary insert.
fn restore<T: Clone + Send + Sync + 'static>(ext: &mut axum::http::Extensions, prev: Option<T>) {
    match prev {
        Some(v) => ext.insert(v),
        None => ext.remove::<T>(),
    };
}

async fn perm_middleware(
    State(state): State<PermState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let user = req.extensions().get::<AuthenticatedUser>().cloned();
    let Some(user) = user else {
        return crate::auth::bearer::challenge(
            ApiError::unauthorized("authentication required").into_response(),
            crate::auth::bearer::Sent::of(req.headers()),
        );
    };
    // Same tenant as the credential was checked against —
    // a permission read against the wrong database is how tenant A's
    // admin became tenant B's admin.
    let (parts, body) = req.into_parts();
    let pool = match tenant_pool(&parts, &parts.extensions).await {
        Ok((_, p)) => p,
        Err(resp) => return resp,
    };
    let req = Request::from_parts(parts, body);
    // A failed read is an outage, not a missing permission.
    let uid = permissions::UserId::new(user.id);
    let ok = match permissions::has_perm_pool(uid, state.codename, &pool).await {
        Ok(ok) => ok,
        Err(e) => {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            return ApiError::logged(status, "require_perm", e).into_response();
        }
    };
    if !ok {
        return ApiError::forbidden(format!("permission required: {}", state.codename))
            .into_response();
    }
    next.run(req).await
}

// ------------------------------------------------------------------ RouterAuthExt

/// Extension trait that adds auth middleware to an axum `Router`.
///
/// Call order matters: outer layer runs first. The usual pattern:
///
/// ```text
/// .require_perm("post.add")   // inner — runs after auth
/// .require_auth(backends)     // outer — runs first
/// ```
///
/// # These took a `Pool` until 0.57.11
///
/// Dropping the argument is the migration:
///
/// ```text
/// .require_auth(backends, pool.clone())  →  .require_auth(backends)
/// .require_perm("post.add", pool)        →  .require_perm("post.add")
/// ```
///
/// The pool now comes from the tenant resolved for each request. A
/// caller-supplied one authenticated every host against one database,
/// so no variant accepts one.
///
/// The tenancy layer must be mounted outside these — without a
/// `TenantContext` in extensions they fail closed with a 500 rather
/// than guess a database.
pub trait RouterAuthExt<S> {
    /// Require a valid identity for all routes in this router. Injects
    /// [`AuthenticatedUser`] into extensions on success; returns 401 on failure.
    fn require_auth(self, backends: Vec<BoxedBackend>) -> Self;

    /// Like [`RouterAuthExt::require_auth`] but does NOT return 401 for
    /// anonymous requests. Useful for routes that serve both
    /// authenticated and anonymous users.
    fn optional_auth(self, backends: Vec<BoxedBackend>) -> Self;

    /// Require `codename` permission on the already-resolved
    /// [`AuthenticatedUser`]. Must be placed inside (closer to handlers
    /// than) a `require_auth` layer.
    fn require_perm(self, codename: &'static str) -> Self;
}

impl<S: Clone + Send + Sync + 'static> RouterAuthExt<S> for Router<S> {
    fn require_auth(self, backends: Vec<BoxedBackend>) -> Self {
        let state = AuthState {
            backends: Arc::new(backends),
            required: true,
        };
        self.layer(axum::middleware::from_fn_with_state(state, auth_middleware))
    }

    fn optional_auth(self, backends: Vec<BoxedBackend>) -> Self {
        let state = AuthState {
            backends: Arc::new(backends),
            required: false,
        };
        self.layer(axum::middleware::from_fn_with_state(state, auth_middleware))
    }

    fn require_perm(self, codename: &'static str) -> Self {
        let state = PermState { codename };
        self.layer(axum::middleware::from_fn_with_state(state, perm_middleware))
    }
}
