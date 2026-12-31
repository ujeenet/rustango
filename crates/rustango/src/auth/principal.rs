//! Who a request is acting as — one type, whatever authenticated it.
//!
//! A request can arrive carrying a session cookie, a Bearer access token, or an
//! MCP agent token, and each of those middlewares has historically left behind
//! a different extension: [`AuthenticatedUser`], `CurrentMember`, `McpAgent`.
//! Anything downstream that needs "which user is this" — a queryset scoped to
//! its owner, an audit line, a permission check — then has to know which auth
//! path ran, and gets it wrong for the paths nobody tested.
//!
//! [`Principal`] is that answer, resolved once from whatever is present. It is
//! deliberately *not* another auth mechanism: it authenticates nothing, mints
//! nothing, and reads only what a verifying middleware already proved.
//!
//! ```no_run
//! use rustango::auth::Principal;
//!
//! async fn handler(principal: Principal) -> String {
//!     format!("hello, user {}", principal.user_id())
//! }
//! ```

use crate::auth::{bearer, ApiKeyId};
#[cfg(feature = "mcp")]
use crate::mcp::auth::McpAgent;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use std::convert::Infallible;

use crate::core::tenant::TenantSlug;
use crate::core::{AgentId, UserId};

/// How the request proved who it is. Kept because the answer sometimes
/// matters: an agent token acts *for* a user but is not that user sitting at a
/// browser, and an audit trail that cannot tell them apart is worth less.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PrincipalKind {
    /// A signed-in user: a tenant session cookie, a Bearer access token, an
    /// API key or Basic auth.
    User,
    /// A machine token acting on behalf of the user who minted it.
    Agent(AgentId),
}

/// The identity behind a request.
///
/// Populated by whichever middleware verified the request; see
/// [`Principal::from_parts`] for the resolution order. Absence means
/// unauthenticated — never "assume anonymous is fine".
///
/// ```
/// use rustango::auth::{Principal, UserId};
/// use rustango::core::tenant::TenantSlug;
///
/// let p = Principal::user(UserId::new(7))
///     .superuser(true)
///     .tenant(TenantSlug::new(1, "acme"));
/// assert_eq!(p.user_id(), UserId::new(7));
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Principal {
    user_id: UserId,
    is_superuser: bool,
    tenant: Option<TenantSlug>,
    kind: PrincipalKind,
}

impl Principal {
    /// A signed-in user: not a superuser, bound to no tenant.
    #[must_use]
    pub fn user(user_id: UserId) -> Self {
        Self {
            user_id,
            is_superuser: false,
            tenant: None,
            kind: PrincipalKind::User,
        }
    }

    /// A signed-in superuser. Convenience for tests and for middleware that
    /// has already read the flag.
    #[must_use]
    pub fn admin(user_id: UserId) -> Self {
        Self::user(user_id).superuser(true)
    }

    /// An agent token acting for `owner`, pinned to `tenant`. Never a
    /// superuser: it is bounded by its key's grants, not the owner's rights.
    #[must_use]
    pub fn agent(owner: UserId, agent: AgentId, tenant: TenantSlug) -> Self {
        Self {
            user_id: owner,
            is_superuser: false,
            tenant: Some(tenant),
            kind: PrincipalKind::Agent(agent),
        }
    }

    /// Set the superuser flag. Ignored for an agent, which is never one.
    #[must_use]
    pub fn superuser(mut self, is_superuser: bool) -> Self {
        self.is_superuser = is_superuser && self.kind == PrincipalKind::User;
        self
    }

    /// Bind to the tenant the credential was checked against.
    #[must_use]
    pub fn tenant(mut self, tenant: TenantSlug) -> Self {
        self.tenant = Some(tenant);
        self
    }

    /// `rustango_users.id`. For an agent token this is the **owner**, so work
    /// done by a key scopes to the person who created it.
    #[must_use]
    pub fn user_id(&self) -> UserId {
        self.user_id
    }

    /// Authoritative only as of whenever the middleware last read the row.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.is_superuser
    }

    /// The tenant the credential is pinned to, when it carries one. A token
    /// without this cannot be checked against the resolved tenant.
    #[must_use]
    pub fn tenant_slug(&self) -> Option<&TenantSlug> {
        self.tenant.as_ref()
    }

    /// How the request proved who it is.
    #[must_use]
    pub fn kind(&self) -> PrincipalKind {
        self.kind
    }

    /// The agent, when an agent token authenticated the request.
    #[must_use]
    pub fn agent_id(&self) -> Option<AgentId> {
        match self.kind {
            PrincipalKind::Agent(id) => Some(id),
            PrincipalKind::User => None,
        }
    }

    /// Resolve from whatever a verifying middleware left in the extensions.
    ///
    /// Order, most specific first:
    /// 1. an explicit [`Principal`] — an app that resolved its own wins;
    /// 2. [`AuthenticatedUser`] — `require_auth`, the Bearer middleware, any
    ///    auth backend, a tenant session gate;
    /// 3. an `McpAgent` **that owns a user** — the agent acts as that user. A
    ///    standalone machine agent has no user to act as and yields `None`,
    ///    which is what keeps an ownership filter from matching everyone's rows.
    ///
    /// An admin session is never read: its user lives in another table.
    ///
    /// Returns `None` when the request is unauthenticated. This function
    /// verifies nothing on its own — a forged extension would be trusted, so
    /// nothing may insert one without checking a credential first.
    #[must_use]
    pub fn from_parts(parts: &Parts) -> Option<Self> {
        if let Some(p) = parts.extensions.get::<Self>() {
            return Some(p.clone());
        }
        if let Some(u) = parts.extensions.get::<AuthenticatedUser>() {
            let p = Self::user(u.id).superuser(u.is_superuser);
            return Some(match parts.extensions.get::<TenantSlug>() {
                Some(t) => p.tenant(t.clone()),
                None => p,
            });
        }
        #[cfg(feature = "mcp")]
        if let Some(agent) = parts.extensions.get::<McpAgent>() {
            return agent
                .user_id
                .map(|owner| Self::agent(owner, agent.agent_id, agent.tenant_binding()));
        }
        None
    }

    /// Whether this principal may act on a row owned by `owner`.
    ///
    /// Superusers pass only when the caller opts in, because "admins see
    /// everything" is a product decision, not a framework one.
    #[must_use]
    pub fn may_access(&self, owner: UserId, superuser_sees_all: bool) -> bool {
        self.user_id == owner || (superuser_sees_all && self.is_superuser)
    }
}

/// Rejection for the [`Principal`] extractor: 401, never 403 — the request did
/// not say who it is, which is a different failure from saying so and being
/// refused.
#[derive(Debug)]
pub struct Unauthenticated;

impl IntoResponse for Unauthenticated {
    fn into_response(self) -> Response {
        let err = crate::http::api_errors::ApiError::unauthorized("authentication required");
        bearer::challenge(err.into_response(), bearer::Sent::Nothing)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Principal {
    type Rejection = Unauthenticated;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Self::from_parts(parts).ok_or(Unauthenticated)
    }
}

/// [`Principal`] where absence is a valid answer — a page that renders
/// differently when signed in, rather than one that refuses.
#[derive(Clone, Debug)]
pub struct OptionalPrincipal(pub Option<Principal>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPrincipal {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(Principal::from_parts(parts)))
    }
}

/// An agent token, or a `Principal` no `AuthenticatedUser` stands behind:
/// a session cookie must not stand in for either.
pub(crate) fn non_user_credential(parts: &Parts) -> bool {
    #[cfg(feature = "mcp")]
    if parts.extensions.get::<McpAgent>().is_some() {
        return true;
    }
    parts.extensions.get::<AuthenticatedUser>().is_none() && Principal::from_parts(parts).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        axum::http::Request::builder()
            .body(())
            .expect("request")
            .into_parts()
            .0
    }

    #[test]
    fn unauthenticated_requests_have_no_principal() {
        assert!(Principal::from_parts(&parts()).is_none());
    }

    #[tokio::test]
    async fn the_rejection_is_an_api_error() {
        let r = Unauthenticated.into_response();
        assert_eq!(r.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert!(r.headers().contains_key("www-authenticate"));
        let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"], "unauthorized");
    }

    #[test]
    fn an_authenticated_user_becomes_a_user_principal() {
        let mut p = parts();
        p.extensions
            .insert(AuthenticatedUser::new(UserId::new(7), "ada").superuser(true));
        p.extensions.insert(TenantSlug::new(1, "acme"));
        let principal = Principal::from_parts(&p).expect("principal");
        assert_eq!(principal.user_id(), UserId::new(7));
        assert!(principal.is_superuser());
        assert_eq!(principal.tenant_slug(), Some(&TenantSlug::new(1, "acme")));
        assert_eq!(principal.kind(), PrincipalKind::User);
    }

    #[test]
    fn an_explicit_principal_wins_over_a_derived_one() {
        // An app that resolved its own identity — from a signed header, say —
        // must not have it silently replaced by a lower-precedence source.
        let mut p = parts();
        p.extensions
            .insert(AuthenticatedUser::new(UserId::new(7), "ada"));
        p.extensions
            .insert(Principal::user(UserId::new(99)).tenant(TenantSlug::new(1, "acme")));
        assert_eq!(
            Principal::from_parts(&p).expect("principal").user_id(),
            UserId::new(99)
        );
    }

    #[test]
    fn access_is_ownership_unless_superusers_are_let_through() {
        let (seven, eight) = (UserId::new(7), UserId::new(8));
        let owner = Principal::user(seven);
        assert!(owner.may_access(seven, false));
        assert!(!owner.may_access(eight, false));

        let admin = Principal::admin(UserId::new(1));
        assert!(!admin.may_access(eight, false), "opt-in, not automatic");
        assert!(admin.may_access(eight, true));
    }

    #[test]
    fn an_agent_is_never_a_superuser() {
        let agent = Principal::agent(UserId::new(7), AgentId::new(3), TenantSlug::new(1, "acme"))
            .superuser(true);
        assert!(!agent.is_superuser());
        assert_eq!(agent.agent_id(), Some(AgentId::new(3)));
        assert_eq!(agent.kind(), PrincipalKind::Agent(AgentId::new(3)));
    }
}

// ------------------------------------------------------------------ AuthenticatedUser

/// What an auth backend or session gate proved: the user behind a request.
/// Put in the request extensions by
/// [`RouterAuthExt::require_auth`](crate::tenancy::middleware::RouterAuthExt::require_auth)
/// and the tenant session gates. Consume via the [`CurrentUser`] extractor
/// or [`Principal`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuthenticatedUser {
    id: UserId,
    username: String,
    is_superuser: bool,
    api_key: Option<ApiKeyId>,
}

impl AuthenticatedUser {
    /// A user a custom [`AuthBackend`](crate::tenancy::auth_backends::AuthBackend)
    /// verified; not a superuser until [`Self::superuser`] says so.
    #[must_use]
    pub fn new(id: UserId, username: impl Into<String>) -> Self {
        Self {
            id,
            username: username.into(),
            is_superuser: false,
            api_key: None,
        }
    }

    /// Record the API key that proved this user.
    #[must_use]
    pub(crate) fn via_api_key(mut self, key: ApiKeyId) -> Self {
        self.api_key = Some(key);
        self
    }

    /// The API key that proved this user, if one did.
    #[must_use]
    pub fn api_key_id(&self) -> Option<&ApiKeyId> {
        self.api_key.as_ref()
    }

    /// The `user` row as an identity, with its superuser flag.
    ///
    /// # Errors
    /// [`UnsavedRow`](crate::sql::UnsavedRow) for a user never saved.
    pub fn of(user: &crate::auth::User) -> Result<Self, crate::sql::UnsavedRow> {
        Ok(Self::new(user.user_id()?, user.username.clone()).superuser(user.is_superuser))
    }

    /// Set the superuser flag.
    #[must_use]
    pub fn superuser(mut self, is_superuser: bool) -> Self {
        self.is_superuser = is_superuser;
        self
    }

    /// `rustango_users.id`.
    #[must_use]
    pub fn id(&self) -> UserId {
        self.id
    }

    /// Login handle.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Org-admin within this tenant, as of the backend's read.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.is_superuser
    }
}

// ------------------------------------------------------------------ CurrentUser extractor

/// Axum extractor that reads the [`AuthenticatedUser`] injected by
/// [`RouterAuthExt::require_auth`](crate::tenancy::middleware::RouterAuthExt::require_auth). Returns `None` for anonymous requests
/// (when the middleware is not in the stack).
///
/// ```ignore
/// async fn handler(CurrentUser(user): CurrentUser) -> impl IntoResponse {
///     match user {
///         Some(u) => format!("hello {}", u.username()).into_response(),
///         None    => StatusCode::UNAUTHORIZED.into_response(),
///     }
/// }
/// ```
pub struct CurrentUser(pub Option<AuthenticatedUser>);

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(CurrentUser(
            parts.extensions.get::<AuthenticatedUser>().cloned(),
        ))
    }
}
