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
//!         Some(u) => format!("hello {}", u.username()).into_response(),
//!         None    => StatusCode::UNAUTHORIZED.into_response(),
//!     }
//! }
//! ```

use crate::auth::access::Outcome;
use crate::auth::bearer::Sent;
#[cfg(feature = "sso")]
use crate::tenancy::impersonation_handoff::JtiBlacklist;
use crate::tenancy::session::SessionSecret;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{Extensions, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{middleware, Router};

use crate::http::api_errors::ApiError;
use crate::sql::{schema_alias, Pool};
use crate::tenancy::extractors::{MountedTenantContext, TenantRejection};

pub use crate::auth::principal::{AuthenticatedUser, CurrentUser};

use super::auth_backends::{AuthError, BoxedBackend};
use super::TenancyError;
use crate::auth::{bearer, permissions, SubjectResolver};
use crate::core::tenant::{Org, TenantSlug};

// ------------------------------------------------------------------ Tenant pool resolution

/// This request's Org, from the context [`MountedTenantContext`] picks.
/// `None` when no context is mounted; `Some(Ok(None))` for an unknown tenant.
pub(crate) async fn request_org(
    parts: &Parts,
    ext: &Extensions,
) -> Option<Result<Option<Arc<Org>>, TenancyError>> {
    Some(MountedTenantContext::of(ext)?.resolve(parts).await)
}

/// [`request_org`] for `core::tenant::RequestTenant`, which cannot name
/// [`TenantRejection`].
impl crate::core::tenant::MountedLookup for crate::core::tenant::Mounted {
    type Error = TenantRejection;

    fn resolve(parts: &Parts) -> Option<crate::core::tenant::Resolving<'_>> {
        let ctx = MountedTenantContext::of(&parts.extensions)?;
        Some(Box::pin(async move {
            ctx.resolve(parts).await.map_err(TenantRejection::from)
        }))
    }

    fn mounted(ext: &Extensions) -> bool {
        MountedTenantContext::of(ext).is_some()
    }

    fn no_id(org: &Org) -> TenantRejection {
        TenantRejection::Internal(format!("tenant `{}` has no id", org.slug))
    }

    fn refusal(why: Option<&TenantRejection>) -> Response {
        why.cloned()
            .unwrap_or_else(|| TenantRejection::Unavailable("the tenant is unknown".into()))
            .into_response()
    }
}

/// Signing keys and registry pool of the mounted tenant context.
pub(crate) struct SessionKeys<'a> {
    pub session: &'a SessionSecret,
    pub operator: &'a SessionSecret,
    pub registry: Pool,
    /// The context's store of spent handoff ids.
    #[cfg(feature = "sso")]
    pub jti: &'a Arc<dyn crate::auth::jti_store::JtiStore>,
}

#[cfg(feature = "sso")]
impl SessionKeys<'_> {
    /// Where this context's SSO hand-offs are spent.
    pub(crate) fn spent(&self) -> JtiBlacklist {
        JtiBlacklist::with_store(Arc::clone(self.jti))
    }
}

/// The mounted context's [`SessionKeys`]. `None` when no context is mounted.
pub(crate) fn session_keys(ext: &Extensions) -> Option<SessionKeys<'_>> {
    Some(MountedTenantContext::of(ext)?.session_keys())
}

/// `org`'s data pool, from the same context as `request_org`.
/// `None` when no context is mounted.
pub(crate) async fn request_pool(
    ext: &Extensions,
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
async fn tenant_pool(parts: &Parts, ext: &Extensions) -> Result<(Arc<Org>, Pool), Response> {
    let resolved = async {
        let org = request_org(parts, ext)
            .await
            .ok_or(TenantRejection::MissingContext)??
            .ok_or(TenantRejection::NotFound)?;
        let pool = request_pool(ext, &org)
            .await
            .ok_or(TenantRejection::MissingContext)??;
        Ok::<_, TenantRejection>((org, pool))
    };
    resolved.await.map_err(IntoResponse::into_response)
}

/// The routed org for a permission gate; `None` when no tenant context is
/// mounted, for a route whose pool was fixed at mount.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub(crate) async fn gate_org(parts: &Parts) -> Option<Result<Arc<Org>, Outcome>> {
    let found = request_org(parts, &parts.extensions).await?;
    Some(
        found
            .map_err(gate_failed)
            .and_then(|org| org.ok_or(Outcome::Forbidden)),
    )
}

/// `org`'s pool for a permission gate.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub(crate) async fn gate_pool(parts: &Parts, org: &Org) -> Result<Pool, Outcome> {
    request_pool(&parts.extensions, org)
        .await
        .unwrap_or_else(|| Err(TenancyError::Resolution("no tenant context".into())))
        .map_err(gate_failed)
}

/// No such tenant is a refusal; anything else is an outage.
fn gate_failed(e: TenancyError) -> Outcome {
    let cause = e.to_string();
    match TenantRejection::from(e) {
        TenantRejection::NotFound => Outcome::Forbidden,
        _ => Outcome::Unavailable(cause),
    }
}

/// `403` when an outer layer already bound another tenant than `tenant`:
/// an auth layer never mixes the two.
pub(crate) fn refuse_other_binding(ext: &Extensions, tenant: &TenantSlug) -> Result<(), Response> {
    if ext.get::<TenantSlug>().is_some_and(|t| t != tenant) {
        return Err(ApiError::forbidden("tenant mismatch").into_response());
    }
    Ok(())
}

// ------------------------------------------------------------------ Internal states

#[derive(Clone)]
struct AuthState {
    backends: Arc<Vec<BoxedBackend>>,
    required: bool, // false = optional_auth
}

#[derive(Clone)]
struct PermState {
    rule: Arc<permissions::PermRule>,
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
    let Some(tenant) = TenantSlug::of(&org) else {
        tracing::error!(target: "rustango::tenancy::middleware", slug = %org.slug, "require_auth: resolved org has no id");
        return ApiError::internal("tenant has no id").into_response();
    };
    if let Err(resp) = refuse_other_binding(&parts.extensions, &tenant) {
        return resp;
    }
    // Scope the Basic and API-key limits to this tenant and client, for the
    // backends only: both are put back once they have run.
    let client_ip =
        crate::auth::login_throttle::ClientIp::from_parts(&parts.extensions, &parts.headers);
    let outer_tenant = parts.extensions.insert(tenant.clone());
    let outer_ip = parts.extensions.insert(client_ip);

    let mut authenticated: Option<AuthenticatedUser> = None;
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
            Err(e @ (AuthError::Database(_) | AuthError::Exec(_) | AuthError::Revocations(_))) => {
                error_response = Some(ApiError::outage("require_auth", e).into_response());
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
    let sent = Sent::of(&parts.headers);
    let mut req = Request::from_parts(parts, body);

    if let Some(resp) = error_response {
        return bearer::challenge(resp, sent);
    }

    match authenticated {
        Some(user) => {
            if let Some(key) = user.api_key_id() {
                req.extensions_mut().insert(key.clone());
            }
            req.extensions_mut().insert(user);
            req.extensions_mut().insert(tenant);
            // A bare connection in the handler names this tenant's schemas.
            schema_alias::with_pool_schema_names(&pool, next.run(req)).await
        }
        None if state.required => bearer::challenge(
            ApiError::unauthorized("authentication required").into_response(),
            sent,
        ),
        None => schema_alias::with_pool_schema_names(&pool, next.run(req)).await,
    }
}

/// Put back what `ext` held of `T` before a temporary insert.
fn restore<T: Clone + Send + Sync + 'static>(ext: &mut Extensions, prev: Option<T>) {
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
    let (mut parts, body) = req.into_parts();
    let perms = match caller_perms(&mut parts).await {
        Ok(perms) => perms,
        Err(resp) => return resp,
    };
    if !perms.satisfies(&state.rule) {
        return ApiError::forbidden(format!("permission required: {}", state.rule)).into_response();
    }
    next.run(Request::from_parts(parts, body)).await
}

/// The auth layer's user's codenames on this request's tenant, read once per
/// request: the next gate and the handler's [`permissions::CallerPerms`] reuse it.
async fn caller_perms(parts: &mut Parts) -> Result<permissions::CallerPerms, Response> {
    let Some(user) = parts.extensions.get::<AuthenticatedUser>().cloned() else {
        return Err(unauthenticated(parts));
    };
    // Same tenant as the credential was checked against —
    // a permission read against the wrong database is how tenant A's
    // admin became tenant B's admin.
    let (org, pool) = tenant_pool(parts, &parts.extensions).await?;
    if let Some(tenant) = TenantSlug::of(&org) {
        refuse_other_binding(&parts.extensions, &tenant)?;
    }
    read_perms(parts, user.id(), &pool).await
}

fn unauthenticated(parts: &Parts) -> Response {
    bearer::challenge(
        ApiError::unauthorized("authentication required").into_response(),
        Sent::of(&parts.headers),
    )
}

/// A failed read is an outage, not a missing permission.
async fn read_perms(
    parts: &mut Parts,
    uid: crate::core::UserId,
    pool: &Pool,
) -> Result<permissions::CallerPerms, Response> {
    permissions::CallerPerms::read(&mut parts.extensions, uid, pool)
        .await
        .map_err(|e| ApiError::outage("require_perm", e).into_response())
}

/// The handler's caller is the auth layer's user, else the tenant session's,
/// as the decorator gates see it; a credential of another tenant is refused.
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for permissions::CallerPerms {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        let (org, pool) = tenant_pool(parts, &parts.extensions).await?;
        if let Some(tenant) = TenantSlug::of(&org) {
            refuse_other_binding(&parts.extensions, &tenant)?;
        }
        let uid = match crate::auth::access::Caller::signed_in(parts, &org).await {
            Ok(Some(user)) => user.caller.id,
            Ok(None) => return Err(unauthenticated(parts)),
            Err(refused) => {
                return Err(refused
                    .refusal()
                    .unwrap_or_else(|| ApiError::forbidden("permission denied").into_response()))
            }
        };
        read_perms(parts, uid, &pool).await
    }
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
pub trait RouterAuthExt<S>: sealed::Sealed {
    /// Require a valid identity for all routes in this router. Injects
    /// [`AuthenticatedUser`] into extensions on success; returns 401 on failure.
    fn require_auth(self, backends: Vec<BoxedBackend>) -> Self;

    /// Like [`RouterAuthExt::require_auth`] but does NOT return 401 for
    /// anonymous requests. Useful for routes that serve both
    /// authenticated and anonymous users.
    fn optional_auth(self, backends: Vec<BoxedBackend>) -> Self;

    /// Require `rule` (a codename, or a [`PermRule`](permissions::PermRule)
    /// for any or all of several) of the already-resolved
    /// [`AuthenticatedUser`]. Must be placed inside (closer to handlers
    /// than) a `require_auth` layer.
    fn require_perm(self, rule: impl Into<permissions::PermRule>) -> Self;

    /// `require_perm(PermRule::any(codenames))`. An empty list admits nobody.
    fn require_any_perm(self, codenames: &[&str]) -> Self
    where
        Self: Sized,
    {
        self.require_perm(permissions::PermRule::any(codenames))
    }

    /// `require_perm(PermRule::all(codenames))`. An empty list admits nobody.
    fn require_all_perm(self, codenames: &[&str]) -> Self
    where
        Self: Sized,
    {
        self.require_perm(permissions::PermRule::all(codenames))
    }

    /// Publish the [`ActingSubject`](crate::auth::ActingSubject) `resolver`
    /// decides for each signed-in request. Must be placed inside (closer to
    /// handlers than) the auth layer; outside it sees no principal and sets none.
    fn resolve_subject<R: SubjectResolver>(self, resolver: R) -> Self;
}

impl<S: Clone + Send + Sync + 'static> RouterAuthExt<S> for Router<S> {
    fn require_auth(self, backends: Vec<BoxedBackend>) -> Self {
        let state = AuthState {
            backends: Arc::new(backends),
            required: true,
        };
        self.layer(middleware::from_fn_with_state(state, auth_middleware))
    }

    fn optional_auth(self, backends: Vec<BoxedBackend>) -> Self {
        let state = AuthState {
            backends: Arc::new(backends),
            required: false,
        };
        self.layer(middleware::from_fn_with_state(state, auth_middleware))
    }

    fn require_perm(self, rule: impl Into<permissions::PermRule>) -> Self {
        let state = PermState {
            rule: Arc::new(rule.into()),
        };
        self.layer(middleware::from_fn_with_state(state, perm_middleware))
    }

    fn resolve_subject<R: SubjectResolver>(self, resolver: R) -> Self {
        self.layer(middleware::from_fn_with_state(
            Arc::new(resolver),
            subject_middleware::<R>,
        ))
    }
}

/// Only `Router` takes these layers: a new method is not a breaking change.
mod sealed {
    pub trait Sealed {}
    impl<S> Sealed for axum::Router<S> {}
}

async fn subject_middleware<R: SubjectResolver>(
    State(resolver): State<Arc<R>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    crate::auth::subject::publish(resolver.as_ref(), &mut parts).await;
    next.run(Request::from_parts(parts, body)).await
}
