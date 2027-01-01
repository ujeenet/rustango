//! The `SessionUser` and `SessionOperator` extractors read the
//! current user or operator from the browser's session cookie.
//!
//! Neither can fail. An anonymous request gives `None` rather than a
//! rejection, so a public route can use them without forcing every
//! visitor to log in.
//!
//! # Usage
//!
//! ```ignore
//! use rustango::tenancy::extractors::{SessionUser, SessionOperator, Tenant};
//!
//! // Tenant route — identifies the browser-session user:
//! pub async fn profile(
//!     mut t: Tenant,
//!     SessionUser(user): SessionUser,
//! ) -> impl IntoResponse {
//!     match user {
//!         Some(u) => format!("hello, {}", u.username).into_response(),
//!         None    => StatusCode::UNAUTHORIZED.into_response(),
//!     }
//! }
//!
//! // Operator console route — identifies the logged-in operator:
//! pub async fn operator_dashboard(
//!     SessionOperator(op): SessionOperator,
//! ) -> impl IntoResponse {
//!     match op {
//!         Some(o) => format!("operator: {}", o.username).into_response(),
//!         None    => StatusCode::UNAUTHORIZED.into_response(),
//!     }
//! }
//! ```

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use std::convert::Infallible;

use crate::tenancy::auth::{Operator, User};
use crate::tenancy::middleware::{request_org, request_pool, session_keys};
use crate::tenancy::{operator_console, session, tenant_console};

const LOG: &str = "rustango::tenancy::session";

// ------------------------------------------------------------------ SessionUser

/// Reads the `rustango_tenant_session` cookie and returns the
/// matching [`User`], or `None` when the session is missing or has
/// expired. It never rejects.
///
/// It needs the [`crate::server::Builder`] stack, because it takes
/// the session secret and the resolver from the tenant context
/// extension that `Builder::serve` adds, on any backend.
///
/// The cookie is bound to the tenant slug, so a cookie minted for
/// `acme` never authenticates on `globex`.
pub struct SessionUser(pub Option<User>);

impl<S: Send + Sync> FromRequestParts<S> for SessionUser {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let user = Self::read(parts).await.unwrap_or_else(|e| {
            // Never a rejection, so the log is where an outage shows.
            tracing::error!(target: LOG, error = %e, "session user not read; the visitor counts as signed out");
            None
        });
        Ok(SessionUser(user))
    }
}

impl SessionUser {
    /// The session's user; `Err` when the tenant, its pool or the user row
    /// could not be read, so an access gate can answer 503, not 401.
    pub(crate) async fn read(parts: &Parts) -> Result<Option<User>, String> {
        // Resolve the tenant: needed for the slug check, and for the
        // pool that holds the user row.
        let org = match request_org(parts, &parts.extensions).await {
            Some(Ok(Some(o))) => o,
            Some(Err(e)) => return Err(e.to_string()),
            _ => return Ok(None),
        };
        Self::read_for(parts, &org).await
    }

    /// [`Self::read`] on a request already resolved to `org`.
    pub(crate) async fn read_for(
        parts: &Parts,
        org: &crate::core::tenant::Org,
    ) -> Result<Option<User>, String> {
        let Some(keys) = session_keys(&parts.extensions) else {
            return Ok(None);
        };

        let cookie_value = match extract_cookie(parts, tenant_console::COOKIE_NAME) {
            Some(v) => v,
            None => return Ok(None),
        };

        let Some(tenant) = crate::core::tenant::TenantSlug::of(org) else {
            return Ok(None);
        };
        let payload = match tenant_console::decode(keys.session, &tenant, &cookie_value) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };

        let pool = match request_pool(&parts.extensions, org).await {
            Some(Ok(p)) => p,
            Some(Err(e)) => return Err(e.to_string()),
            None => return Ok(None),
        };

        // An impersonation cookie names no tenant user.
        let Some(uid) = payload.user_id() else {
            return Ok(None);
        };
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        let users = User::objects()
            .where_(User::id.eq(uid.get()))
            .fetch(&pool)
            .await
            .map_err(|e| e.to_string())?;

        let user = users.into_iter().next().filter(|u| u.active);
        // Reject a session minted before the user's last password
        // change or logout, as `tenancy::admin::validate_session` does.
        let user = user.filter(|u| {
            session::session_survives(
                keys.session,
                &payload.pwf,
                payload.iat,
                &u.password_hash,
                u.password_changed_at,
                u.sessions_revoked_at,
            )
        });
        Ok(user)
    }
}

// ------------------------------------------------------------------ SessionOperator

/// Reads the `rustango_op_session` cookie and returns the matching
/// [`Operator`], or `None` when the session is missing or has
/// expired. It never rejects.
///
/// It uses the `operator_secret` that [`crate::server::Builder`] put
/// in the tenant context, on any backend.
pub struct SessionOperator(pub Option<Operator>);

impl<S: Send + Sync> FromRequestParts<S> for SessionOperator {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let Some(keys) = session_keys(&parts.extensions) else {
            return Ok(SessionOperator(None));
        };

        let cookie_value = match extract_cookie(parts, operator_console::session::COOKIE_NAME) {
            Some(v) => v,
            None => return Ok(SessionOperator(None)),
        };

        let payload = match operator_console::session::decode(keys.operator, &cookie_value) {
            Ok(p) => p,
            Err(_) => return Ok(SessionOperator(None)),
        };

        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        let ops = Operator::objects()
            .where_(Operator::id.eq(payload.oid))
            .fetch(&keys.registry)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(target: LOG, error = %e, "session operator not read; the visitor counts as signed out");
                Vec::new()
            });

        let op = ops.into_iter().next().filter(|o| {
            o.active
                && session::session_survives(
                    keys.operator,
                    &payload.pwf,
                    payload.iat,
                    &o.password_hash,
                    o.password_changed_at,
                    o.sessions_revoked_at,
                )
        });
        Ok(SessionOperator(op))
    }
}

// ------------------------------------------------------------------ helpers

fn extract_cookie(parts: &Parts, name: &str) -> Option<String> {
    crate::http::cookies::cookie_from_headers(&parts.headers, name).map(str::to_owned)
}
