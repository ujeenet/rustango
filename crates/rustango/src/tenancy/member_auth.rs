//! Member (end-user) social SSO — OpenID Connect / social OAuth login
//! for a **tenant's own user pool** (`rustango_users`), with optional
//! auto-provisioning.
//!
//! This is the member-facing analogue of the admin/tenant-console SSO
//! (`crate::tenancy::sso`, [`crate::admin::sso`]). It reuses the exact
//! same admin-INDEPENDENT [`crate::auth::sso`] OAuth2 core and the DB-backed
//! [`SsoProvider`] rows that already live in each tenant's storage — the
//! difference is the *session it mints*. Because the core lives in the
//! `sso` feature (not `admin-sso`), member SSO builds with just
//! `tenancy + sso` — no auto-admin required. Like the admin flows it signs
//! in by `(provider, sub)` link; unlike them it can **auto-provision** (and
//! link) a new tenant user when no account has the verified IdP email.
//!
//! [`SsoProvider`]: crate::auth::sso::SsoProvider
//!
//! ## Two routes, per-slug (matches the tenant-SSO shape)
//!
//! * `GET {login_base}/sso/{slug}` — begin the handshake, redirect to
//!   the IdP.
//! * `GET {login_base}/sso/{slug}/callback` — complete the handshake,
//!   find-or-provision the member, mint the member session cookie.
//!
//! Mount the router returned by [`member_sso_router`] into a
//! [`crate::server::Builder`] stack (it reads the `TenantContext`
//! extension the builder injects — the flow is mount-agnostic, so no
//! separate `SessionSecret` extension is required).
//!
//! ## Session cookie — domain-separated from admin/tenant cookies
//!
//! The member cookie (`rustango_member_session`) is
//! **security-critically** domain-separated from the tenant-console
//! cookie: the signed message is prefixed with a per-domain tag, so a
//! member cookie can never validate as a tenant/admin cookie and
//! vice-versa even though both are signed with the same
//! `RUSTANGO_SESSION_SECRET`. Same wire format
//! (`<base64url(payload)>.<base64url(hmac)>`), same tenant-slug binding.
//!
//! ## v1 scope / trims
//!
//! * Providers resolve through [`crate::tenancy::sso::resolve_provider`]:
//!   the tenant's own [`SsoProvider`] rows, and with
//!   [`MemberAuthConfig::shared_providers`] also the registry-wide
//!   [`crate::tenancy::sso::SharedSsoProvider`] rows under the tenant's
//!   override. Only rows offered on the sign-in page
//!   ([`MemberAuthConfig::page`]) are found. A shared row links by
//!   email here only when the tenant has an override row for it.
//! * Sign-up is the built-in one in `crate::auth::sso::policy::signup`.
//! * [`MemberAuthConfig::on_sign_in`] replaces the member cookie with the
//!   app's own last step, e.g. a one-time code for its own frontend
//!   ([`SsoSignIn::redirect_with_code`]).

use std::convert::Infallible;

use axum::body::Body;
use axum::extract::{Extension, FromRequestParts, Query, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde::{Deserialize, Serialize};

use crate::auth::signed_cookie::{secure_cookies, PasswordFingerprint, SessionSecret};
use crate::auth::sso::link::{Account, AccountLookup, EmailLookup, LinkSource, ProviderKey};
use crate::auth::sso::policy::{Identity, LoginPage, SignupMode, Surface};
use crate::auth::sso::{build_provider_for, open_flow, seal_flow, FlowPurpose, FlowScope};
use crate::auth::User;
use crate::sql::Pool;
use crate::tenancy::extractors::{Tenant, TenantScope};
use crate::tenancy::sso::{resolve_provider, TenantProvider};
use crate::tenancy::TenantDb;

// ===================================================================
// A. Member session codec — SECURITY-CRITICAL, domain-separated.
// ===================================================================

/// Member session cookie name. Distinct from `rustango_tenant_session`
/// and `rustango_op_session` so a host serving both member and admin
/// UIs never collides the two.
pub const MEMBER_COOKIE: &str = "rustango_member_session";

/// Domain-separation tag mixed into every member signature. A cookie
/// signed for one domain (member) can never validate under another
/// (tenant/admin) even though they share the HMAC key — the tag makes
/// the signed message disjoint. Bump the `-v1` suffix to force a
/// global member-session invalidation on a breaking payload change.
const MEMBER_DOMAIN_TAG: &[u8] = b"rustango-member-session-v1";

/// Cookie the sealed [`crate::auth::sso::OAuth2Flow`] round-trips in
/// between the begin redirect and the IdP callback. Short-lived,
/// `SameSite=Lax` so it survives the top-level redirect back from the
/// IdP. Distinct from the admin/tenant flow cookies.
const FLOW_COOKIE: &str = "rustango_member_sso_flow";

/// Max lifetime of the transient SSO flow cookie (10 minutes) — matches
/// the OAuth2 core's `MAX_FLOW_AGE_SECS`.
const FLOW_TTL_SECS: i64 = 600;

/// Principal payload carried inside the member cookie. Compact field
/// names keep the cookie short. `aud` pins the audience to `"member"`
/// so a payload minted for another surface (were the signature ever to
/// collide) is still refused.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct MemberSessionPayload {
    /// `rustango_users.id` in the tenant's storage.
    pub uid: i64,
    /// Tenant slug the cookie was minted for (cross-tenant replay guard).
    pub slug: String,
    /// Org id it was minted for, so a tenant that reuses the slug refuses it.
    pub org: i64,
    /// Expiry as Unix seconds.
    pub exp: i64,
    /// Issued-at as Unix seconds. A session issued before
    /// `rustango_users.password_changed_at` is rejected.
    pub iat: i64,
    /// Audience tag — always `"member"` for this codec.
    pub aud: String,
    /// Fingerprint of the user's `password_hash` at login. Any password
    /// change makes it stop matching (#1338).
    #[serde(default)]
    pub pwf: PasswordFingerprint,
}

with_setters!(MemberSessionPayload {
    with_uid => uid: i64,
    with_slug => slug: String,
    with_org => org: i64,
    with_exp => exp: i64,
    with_iat => iat: i64,
    with_aud => aud: String,
    with_pwf => pwf: PasswordFingerprint,
});

impl MemberSessionPayload {
    /// Mint a fresh member payload. `aud` is fixed to `"member"`; `iat`
    /// is now and `exp` is `iat + ttl_secs`. `pwf` is the
    /// [`PasswordFingerprint`] of the user's current hash.
    #[must_use]
    pub fn new(
        uid: i64,
        tenant: &crate::core::tenant::TenantSlug,
        ttl_secs: i64,
        pwf: PasswordFingerprint,
    ) -> Self {
        let iat = chrono::Utc::now().timestamp();
        Self {
            uid,
            slug: tenant.slug.clone(),
            org: tenant.org_id,
            exp: iat + ttl_secs,
            iat,
            aud: "member".to_owned(),
            pwf,
        }
    }
}

/// Distinct decode failures for the member codec. Kept separate from
/// the shared [`crate::tenancy::session::SessionError`] because the
/// member codec adds an audience check ([`Self::WrongAudience`]).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum MemberSessionError {
    /// Bad split, non-base64, or bad JSON.
    #[error("member session cookie is malformed")]
    Malformed,
    /// HMAC mismatch (covers tampering, secret rotation, and — by
    /// construction — a cookie minted for a different domain).
    #[error("member session signature mismatch")]
    BadSignature,
    /// `exp` in the past.
    #[error("member session expired")]
    Expired,
    /// `payload.slug` doesn't match the resolved tenant.
    #[error("member session is bound to a different tenant")]
    WrongTenant,
    /// `payload.aud` isn't `"member"`.
    #[error("member session has the wrong audience")]
    WrongAudience,
}

impl crate::auth::signed_cookie::Expiring for MemberSessionPayload {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

impl From<crate::auth::signed_cookie::SealError> for MemberSessionError {
    fn from(e: crate::auth::signed_cookie::SealError) -> Self {
        match e {
            crate::auth::signed_cookie::SealError::BadSignature => Self::BadSignature,
            crate::auth::signed_cookie::SealError::Expired => Self::Expired,
            _ => Self::Malformed,
        }
    }
}

/// Serialize and sign a member payload over the domain-tagged message.
#[must_use]
pub fn encode(secret: &SessionSecret, payload: &MemberSessionPayload) -> String {
    crate::auth::signed_cookie::SealedToken::seal(secret.key(), MEMBER_DOMAIN_TAG, payload)
}

/// Verify, deserialize, and tenant/audience-bind-check a member cookie
/// value. The signature is recomputed over the **same** domain-tagged
/// message [`encode`] produced, so a tenant/admin cookie fed here fails
/// with [`MemberSessionError::BadSignature`].
///
/// # Errors
/// * [`MemberSessionError::Malformed`] — bad split / base64 / JSON.
/// * [`MemberSessionError::BadSignature`] — HMAC mismatch.
/// * [`MemberSessionError::WrongAudience`] — `aud != "member"`.
/// * [`MemberSessionError::Expired`] — `exp` in the past.
/// * [`MemberSessionError::WrongTenant`] — another slug or org id.
pub fn decode(
    secret: &SessionSecret,
    tenant: &crate::core::tenant::TenantSlug,
    value: &str,
) -> Result<MemberSessionPayload, MemberSessionError> {
    let payload: MemberSessionPayload =
        crate::auth::signed_cookie::SealedToken::open(secret.key(), MEMBER_DOMAIN_TAG, value)?;
    if payload.aud != "member" {
        return Err(MemberSessionError::WrongAudience);
    }
    if !tenant.binds(&payload.slug, payload.org) {
        return Err(MemberSessionError::WrongTenant);
    }
    Ok(payload)
}

/// `"; Secure"` on the prod tier (HTTPS), empty in dev so local-HTTP SSO
/// works — the framework's session-cookie posture (audit H2), same as
/// the tenant login cookie (`crate::tenancy::sso`).
fn secure_suffix() -> &'static str {
    if secure_cookies() {
        "; Secure"
    } else {
        ""
    }
}

/// Build a `Set-Cookie` value minting a fresh member session for `user`
/// on `slug`, valid for `ttl` seconds. `HttpOnly; SameSite=Lax; Path=/`
/// with `; Secure` added on the prod tier. Changing the user's password
/// ends the session.
///
/// # Errors
/// [`crate::sql::UnsavedRow`] if `user` was never saved.
pub fn mint_cookie(
    secret: &SessionSecret,
    user: &User,
    tenant: &crate::core::tenant::TenantSlug,
    ttl: i64,
) -> Result<String, crate::sql::UnsavedRow> {
    mint_cookie_at(secret, user, tenant, ttl, "/")
}

/// [`mint_cookie`] scoped to `path`, a path-prefix tenant's prefix (#2098).
fn mint_cookie_at(
    secret: &SessionSecret,
    user: &User,
    tenant: &crate::core::tenant::TenantSlug,
    ttl: i64,
    path: &str,
) -> Result<String, crate::sql::UnsavedRow> {
    let uid = user.id.require()?;
    let pwf = PasswordFingerprint::of(secret, &user.password_hash);
    let mut payload = MemberSessionPayload::new(uid, tenant, ttl, pwf);
    payload.iat = crate::auth::signed_cookie::issued_at(user.sessions_revoked_at);
    let value = encode(secret, &payload);
    Ok(format!(
        "{MEMBER_COOKIE}={value}; HttpOnly; SameSite=Lax; Path={path}; Max-Age={ttl}{s}",
        s = secure_suffix(),
    ))
}

/// Build a `Set-Cookie` value that expires the member session (logout).
/// Only clears this browser; [`logout`] also ends the other sessions.
/// `Path=/`: on a path-prefix tenant use [`logout_at`].
#[must_use]
pub fn clear_cookie() -> String {
    clear_cookie_at("/")
}

/// [`clear_cookie`] for a cookie minted with `Path={path}`.
fn clear_cookie_at(path: &str) -> String {
    format!("{MEMBER_COOKIE}=; HttpOnly; SameSite=Lax; Path={path}; Max-Age=0")
}

/// Log `user` out on every device and return the [`clear_cookie`] value.
/// Pass the row [`CurrentMember`] just loaded from the tenant `pool`.
/// On a path-prefix tenant use [`logout_at`], which clears the right path.
///
/// # Errors
/// [`crate::sql::ExecError`] when the cut-off cannot be stored.
pub async fn logout(pool: &crate::sql::Pool, user: &User) -> Result<String, crate::sql::ExecError> {
    revoke_member_sessions(pool, user).await?;
    Ok(clear_cookie())
}

/// [`logout`] whose cookie clears the path SSO minted it with: `org`'s path
/// prefix when `request_path` (the full path, e.g. `OriginalUri`) is under it (#2251).
///
/// # Errors
/// [`crate::sql::ExecError`] when the cut-off cannot be stored.
pub async fn logout_at(
    pool: &crate::sql::Pool,
    user: &User,
    org: &crate::core::tenant::Org,
    request_path: &str,
) -> Result<String, crate::sql::ExecError> {
    revoke_member_sessions(pool, user).await?;
    Ok(Mount::at(org, request_path, "").clear_cookie())
}

async fn revoke_member_sessions(
    pool: &crate::sql::Pool,
    user: &User,
) -> Result<(), crate::sql::ExecError> {
    if let Some(&id) = user.id.get() {
        // No cookie here, so no skew cover: the cut-off is this node's clock.
        crate::auth::signed_cookie::revoke_sessions::<User>(pool, id, user.sessions_revoked_at, 0)
            .await?;
    }
    Ok(())
}

// ===================================================================
// B. `CurrentMember` extractor — member analogue of `SessionUser`.
// ===================================================================

/// Reads the `rustango_member_session` cookie and returns the
/// corresponding active [`User`] row, or `None` for anonymous / expired
/// / rotated-out sessions. Infallible (`Rejection = Infallible`) so it
/// composes with public routes.
///
/// Mirrors [`crate::tenancy::extractors::SessionUser`] but on the member codec
/// (slug-bound, audience-checked) and the member cookie. The resolved
/// org's slug validates the tenant binding — a member cookie minted for
/// `acme` never authenticates on `globex`.
pub struct CurrentMember(pub Option<User>);

impl<S: Send + Sync> FromRequestParts<S> for CurrentMember {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        use crate::tenancy::middleware::{request_org, request_pool, session_keys};

        let Some(keys) = session_keys(&parts.extensions) else {
            return Ok(CurrentMember(None));
        };

        let org = match request_org(parts, &parts.extensions).await {
            Some(Ok(Some(o))) => o,
            _ => return Ok(CurrentMember(None)),
        };

        let cookie_value = match extract_cookie(parts, MEMBER_COOKIE) {
            Some(v) => v,
            None => return Ok(CurrentMember(None)),
        };

        let Some(tenant) = crate::core::tenant::TenantSlug::of(&org) else {
            return Ok(CurrentMember(None));
        };
        let payload = match decode(keys.session, &tenant, &cookie_value) {
            Ok(p) => p,
            Err(_) => return Ok(CurrentMember(None)),
        };

        let pool = match request_pool(&parts.extensions, &org).await {
            Some(Ok(p)) => p,
            _ => return Ok(CurrentMember(None)),
        };

        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        let users = User::objects()
            .where_(User::id.eq(payload.uid))
            .fetch(&pool)
            .await
            .unwrap_or_default();

        let user = users.into_iter().next().filter(|u| u.active);
        // Reject a session minted before the user's last password
        // change or logout (parity with `SessionUser`).
        let user = user.filter(|u| {
            crate::tenancy::session::session_survives(
                keys.session,
                &payload.pwf,
                payload.iat,
                &u.password_hash,
                u.password_changed_at,
                u.sessions_revoked_at,
            )
        });
        Ok(CurrentMember(user))
    }
}

/// Pull one cookie value out of the `Cookie` request header by name.
fn extract_cookie(parts: &Parts, name: &str) -> Option<String> {
    crate::http::cookies::cookie_from_headers(&parts.headers, name).map(str::to_owned)
}

// ===================================================================
// C. Config.
// ===================================================================

/// Configuration for the member SSO router.
#[derive(Clone)]
#[non_exhaustive]
pub struct MemberAuthConfig {
    /// Path the SSO routes hang off — buttons link to
    /// `{login_base}/sso/{slug}`. Default `"/auth"`.
    pub login_base: String,
    /// Post-login destination when the begin URL had no (sanitized) `?next`;
    /// a `?next` on the callback is ignored.
    /// Default `"/"`.
    pub landing_url: String,
    /// Auto-create a tenant user from a verified IdP email the first
    /// time it's seen. When `false`, an unknown email is refused.
    /// Default `false`: the provider rows are shared with the tenant console.
    /// A provider's own `signup_mode` overrides it.
    pub auto_provision: bool,
    /// Member session lifetime in seconds. Default `604800` (7 days).
    pub session_ttl: i64,
    /// The sign-in page these routes serve: a provider row not offered on
    /// it (its `pages`) is neither listed nor found. Default
    /// [`LoginPage::MEMBER`].
    pub page: LoginPage,
    /// Also offer the registry-wide shared providers, narrowed by the
    /// tenant's override; the tenant's own row wins on a slug clash. A shared
    /// row links by email only when the tenant has an override row for it.
    /// Default `false`: the tenant's own providers only.
    pub shared_providers: bool,
    /// Finish the sign-in yourself: called with the admitted user instead
    /// of minting the member session cookie. Default `None`.
    pub on_sign_in: Option<OnSignIn>,
    /// Send a failed sign-in to this path (under a tenant's path prefix)
    /// with `?sso_error=<code>` instead of the built-in error page; see
    /// [`SsoFailure::code`]. Default `None`.
    pub error_url: Option<String>,
}

with_setters!(MemberAuthConfig {
    with_login_base => login_base: String,
    with_landing_url => landing_url: String,
    with_auto_provision => auto_provision: bool,
    with_session_ttl => session_ttl: i64,
    with_page => page: LoginPage,
    with_shared_providers => shared_providers: bool,
    with_on_sign_in => on_sign_in: Option<OnSignIn>,
    with_error_url => error_url: Option<String>,
});

impl Default for MemberAuthConfig {
    fn default() -> Self {
        Self {
            login_base: "/auth".to_owned(),
            landing_url: "/".to_owned(),
            auto_provision: false,
            session_ttl: 7 * 24 * 60 * 60,
            page: LoginPage::MEMBER,
            shared_providers: false,
            on_sign_in: None,
            error_url: None,
        }
    }
}

impl MemberAuthConfig {
    /// Refuse a config that cannot run safely here: a hook hands out
    /// one-time codes bound by a cookie, which needs `Secure` cookies
    /// outside the dev tier.
    ///
    /// # Errors
    /// [`super::TenancyError::Validation`] naming the problem.
    pub fn check(&self) -> Result<(), super::TenancyError> {
        check_config(self, super::sso_central::cookies_ok())
    }
}

fn check_config(config: &MemberAuthConfig, cookies_ok: bool) -> Result<(), super::TenancyError> {
    if config.on_sign_in.is_some() && !cookies_ok {
        return Err(super::TenancyError::Validation(
            "member SSO with an on_sign_in hook needs Secure cookies outside the dev tier \
             ([security] secure_cookies = true, served over HTTPS)"
                .into(),
        ));
    }
    Ok(())
}

/// A finished member SSO sign-in, handed to [`MemberAuthConfig::on_sign_in`].
/// The sign-in rules, link and sign-up already ran, and the user is active.
#[non_exhaustive]
pub struct SsoSignIn {
    /// The signed-in user, from the tenant's `rustango_users`.
    pub user: User,
    /// Sign-up made the account in this sign-in.
    pub created: bool,
    pub org: crate::core::tenant::Org,
    pub tenant: crate::core::tenant::TenantSlug,
    /// The tenant's pool.
    pub pool: Pool,
    /// The provider's slug.
    pub provider: String,
    /// The provider's link key: its row and whether it is the tenant's or shared.
    pub key: ProviderKey,
    /// The sign-in page the flow started on.
    pub page: LoginPage,
    /// The checked `?next` given to the start URL: a path on this site,
    /// under the tenant's prefix. `None`: none, or it failed the check.
    pub next: Option<String>,
    /// The longest session the provider allows: the shortest of
    /// [`MemberAuthConfig::session_ttl`] and its limits.
    pub session_ttl: i64,
    /// What the identity provider said about the user. `None` after a
    /// sign-in through the central SSO host, which keeps the claims.
    pub identity: Option<Identity>,
    /// Signs the one-time code of [`Self::redirect_with_code`].
    pub(crate) secret: SessionSecret,
    /// `/` or the tenant's path prefix.
    pub(crate) mount_path: String,
}

/// The future [`OnSignIn`] returns.
pub type SignInFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;

/// The last step of a member SSO sign-in, chosen by the app: e.g. redirect
/// to its frontend with a one-time code ([`SsoSignIn::redirect_with_code`]).
#[derive(Clone)]
pub struct OnSignIn(std::sync::Arc<dyn Fn(SsoSignIn) -> SignInFuture + Send + Sync>);

impl OnSignIn {
    /// Wrap an async closure.
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(SsoSignIn) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Response> + Send + 'static,
    {
        Self(std::sync::Arc::new(move |s| Box::pin(f(s))))
    }
}

// ===================================================================
// D. Router + handlers.
// ===================================================================

/// Build the member SSO router: begin + per-slug callback. Mount into a
/// [`crate::server::Builder`] stack — the handlers read the
/// `TenantContext` extension for the resolved tenant, its scoped
/// pool, and the session secret.
///
///
/// Each request is served for the backend of the tenant context mounted on
/// it, so a SQLite tenant works in a build that also enables `postgres`.
///
/// # Panics
/// At boot, when [`MemberAuthConfig::check`] refuses the config.
#[must_use]
pub fn member_sso_router(config: MemberAuthConfig) -> Router<()> {
    // `TenantScope` reads whichever tenant context is mounted, whatever its backend.
    sso_routes(
        config,
        Handlers {
            begin: get(sso_begin::<TenantScope>),
            callback: get(sso_callback::<TenantScope>),
            providers: get(sso_providers::<TenantScope>),
            handoff: get(sso_handoff::<TenantScope>),
        },
    )
}

/// The member router's handlers, for one tenant extractor.
struct Handlers {
    begin: axum::routing::MethodRouter<()>,
    callback: axum::routing::MethodRouter<()>,
    providers: axum::routing::MethodRouter<()>,
    handoff: axum::routing::MethodRouter<()>,
}

/// The member routes, plain and under a tenant's path prefix.
fn sso_routes(config: MemberAuthConfig, h: Handlers) -> Router<()> {
    if let Err(e) = config.check() {
        panic!("{e}");
    }
    let login = config.login_base.trim_end_matches('/').to_owned();
    let mut router = Router::new();
    // A path-prefix tenant reaches the same routes under its prefix (#2145).
    for mount in ["", "/{prefix}"] {
        router = router
            .route(&format!("{mount}{login}/providers"), h.providers.clone())
            .route(&format!("{mount}{login}/sso/{{slug}}"), h.begin.clone())
            .route(
                &format!("{mount}{login}/sso/{{slug}}/callback"),
                h.callback.clone(),
            )
            .route(
                &format!("{mount}{login}/sso/{{slug}}/handoff"),
                h.handoff.clone(),
            );
    }
    router.layer(Extension(config))
}

/// [`member_sso_router`] for a `Tenant<DB>` other than the default, e.g.
/// SQLite in a build that also enables `postgres` (#1741).
///
/// # Panics
/// As [`member_sso_router`].
#[must_use]
pub fn member_sso_router_for<DB>(config: MemberAuthConfig) -> Router<()>
where
    DB: TenantDb,
    Tenant<DB>: FromRequestParts<()> + Send,
{
    sso_routes(
        config,
        Handlers {
            begin: get(sso_begin::<Tenant<DB>>),
            callback: get(sso_callback::<Tenant<DB>>),
            providers: get(sso_providers::<Tenant<DB>>),
            handoff: get(sso_handoff::<Tenant<DB>>),
        },
    )
}

/// Path params; `prefix` is set on the path-prefix tenant routes.
#[derive(Deserialize)]
struct SsoPath {
    slug: String,
    prefix: Option<String>,
}

/// Path params of the provider list.
#[derive(Deserialize)]
struct ListPath {
    prefix: Option<String>,
}

/// Where this request's member routes live: `/` or the tenant's path
/// prefix. Every URL and cookie path the handlers emit goes through it (#2145).
struct Mount {
    /// `/` or the prefix (`/acme`), no trailing slash.
    path: String,
    /// `login_base` without a trailing slash.
    login: String,
    /// [`MemberAuthConfig::error_url`].
    error_url: Option<String>,
}

impl Mount {
    /// `None` when a prefixed route matched a path outside the prefix.
    fn of(
        t: &TenantScope,
        prefixed: bool,
        parts: &Parts,
        config: &MemberAuthConfig,
    ) -> Option<Self> {
        // The full path: the dispatcher may have cut the tenant's prefix off.
        let full = crate::http::urls::original_uri(&parts.uri, &parts.extensions).path();
        let mut mount = Self::at(&t.org, full, &config.login_base);
        mount.error_url.clone_from(&config.error_url);
        (!prefixed || mount.path != "/").then_some(mount)
    }

    /// The mount `org` is served under at `request_path` (#2098).
    fn at(org: &crate::core::tenant::Org, request_path: &str, login_base: &str) -> Self {
        Self {
            path: super::routes::cookie_path(org, request_path).to_owned(),
            login: login_base.trim_end_matches('/').to_owned(),
            error_url: None,
        }
    }

    /// Mint `user`'s member cookie under this mount.
    fn mint_cookie(
        &self,
        secret: &SessionSecret,
        user: &User,
        tenant: &crate::core::tenant::TenantSlug,
        ttl: i64,
    ) -> Result<String, crate::sql::UnsavedRow> {
        mint_cookie_at(secret, user, tenant, ttl, &self.path)
    }

    /// Expire the member cookie [`Self::mint_cookie`] set.
    fn clear_cookie(&self) -> String {
        clear_cookie_at(&self.path)
    }

    /// A site-absolute path as seen under this mount.
    fn url(&self, site_path: &str) -> String {
        if self.path == "/" {
            site_path.to_owned()
        } else {
            format!("{}{site_path}", self.path)
        }
    }

    /// A post-login `?next` this mount may land on: same-origin, and under
    /// the prefix on a path-prefix tenant (another tenant shares the origin).
    fn next(&self, raw: &str) -> Option<String> {
        crate::auth::decorators::safe_next(raw)
            .filter(|n| self.path == "/" || super::routes::path_is_under(n, &self.path))
    }

    fn login_url(&self) -> String {
        match self.url(&self.login) {
            u if u.is_empty() => "/".to_owned(),
            u => u,
        }
    }

    /// The absolute callback URL for a slug — must match at begin + callback.
    /// `None` when the host is not plain `host[:port]` (#2173).
    fn callback_uri(&self, parts: &Parts, slug: &str) -> Option<String> {
        Some(format!(
            "{}{}/sso/{slug}/callback",
            external_base(parts)?.trim_end_matches('/'),
            self.url(&self.login),
        ))
    }
}

/// Query params on the IdP callback (`?code=…&state=…` or `?error=…`).
/// A `?next` here is ignored: the landing was sealed into the flow at begin.
#[derive(Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The post-login `?next` on the begin URL (honored only when same-origin).
#[derive(Deserialize, Default)]
struct BeginParams {
    next: Option<String>,
}

/// Best-effort external scheme+host for building absolute redirect URIs:
/// the request scheme + `Host`. `X-Forwarded-Proto` / `X-Forwarded-Host`
/// count only from a proxy named in `RealIpLayer::trust_proxies` (#1842).
/// Default scheme is `https` for non-local hosts, `http` for
/// `localhost` / `127.` so local plain-HTTP dev works.
///
/// The result MUST be byte-identical at begin and callback — the
/// `redirect_uri` is part of the OAuth2 signature the IdP validates.
/// `None` when the host is not plain `host[:port]` (#2173).
#[must_use]
pub(crate) fn external_base(parts: &Parts) -> Option<String> {
    let headers = &parts.headers;
    fn first(v: &str) -> &str {
        v.split(',').next().unwrap_or(v).trim()
    }
    let forwarded = |name: &str| {
        crate::middleware::real_ip::trusted_forwarded(headers, &parts.extensions, name)
    };

    let proto = forwarded("x-forwarded-proto").map(str::to_owned);

    let raw = forwarded("x-forwarded-host")
        .or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(first)
        })
        .unwrap_or("localhost");
    let host = crate::http::urls::HostAuthority::parse(raw)?.to_string();

    let scheme = proto.unwrap_or_else(|| {
        if let Some(s) = parts.uri.scheme_str() {
            s.to_owned()
        } else if crate::http::urls::is_loopback_host(&host) {
            "http".to_owned()
        } else {
            "https".to_owned()
        }
    });

    Some(format!("{scheme}://{host}"))
}

/// `GET {login_base}/providers` — the buttons for this router's page, as
/// JSON: the same rows begin and callback resolve, so the list and the
/// sign-in never disagree.
fn sso_providers<T: Into<TenantScope>>(
    t: T,
    crate::forms::NulFreePath(path): crate::forms::NulFreePath<ListPath>,
    Extension(config): Extension<MemberAuthConfig>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_providers_in(t.into(), path, config, req)
}

async fn sso_providers_in(
    t: TenantScope,
    path: ListPath,
    config: MemberAuthConfig,
    req: Request,
) -> Response {
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, path.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let registry = config.shared_providers.then(|| t.registry());
    let listed = super::sso::list_providers(
        t.pool(),
        registry,
        Some(config.page),
        &mount.url(&mount.login),
    )
    .await;
    let mut resp = match listed {
        Ok(buttons) => axum::Json(buttons).into_response(),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, "SSO provider list failed");
            let body = axum::Json(serde_json::json!({ "error": "unavailable" }));
            (StatusCode::SERVICE_UNAVAILABLE, body).into_response()
        }
    };
    let h = resp.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::VARY,
        header::HeaderValue::from_static("Host, Cookie"),
    );
    resp
}

/// `GET {login_base}/sso/{slug}` — begin the OAuth2 flow, redirect to
/// the IdP, seal the flow into the transient flow cookie.
fn sso_begin<T: Into<TenantScope>>(
    t: T,
    crate::forms::NulFreePath(sso): crate::forms::NulFreePath<SsoPath>,
    Extension(config): Extension<MemberAuthConfig>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_begin_in(t.into(), sso, config, req)
}

async fn sso_begin_in(
    t: TenantScope,
    sso: SsoPath,
    config: MemberAuthConfig,
    req: Request,
) -> Response {
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, sso.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let slug = sso.slug.as_str();
    let scope = crate::auth::sso::policy::org_throttle_scope(&t.org);
    if let Err(refused) =
        crate::auth::sso::policy::throttle_check(&scope, &parts.extensions, &parts.headers).await
    {
        return refused;
    }
    let secret = t.session_secret().clone();
    let begin: BeginParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let Some(redirect_uri) = mount.callback_uri(&parts, slug) else {
        return sso_error(SsoFailure::Unavailable, &mount);
    };
    let found = match member_provider(&t, &config, slug, redirect_uri).await {
        Ok(f) => f,
        Err(failure) => return sso_error(failure, &mount),
    };
    use super::sso_central::{self as central, Purpose};
    match central::uses_central(t.registry(), found.key.source(), found.resolved.id).await {
        Ok(false) => {}
        Ok(true) => {
            return central::begin(central::Begin {
                org: &t.org,
                slug,
                row: found.resolved.id,
                purpose: Purpose::Member,
                page: config.page.as_str(),
                login_path: mount.url(&mount.login),
                open_signup: config.auto_provision,
                shared: config.shared_providers,
                ttl_cap: config.session_ttl,
                next: begin.next.as_deref().and_then(|n| mount.next(n)),
                secret: &secret,
                parts: &parts,
            })
            .unwrap_or_else(|why| sso_error(why.member(), &mount));
        }
        Err(()) => return sso_error(SsoFailure::Unavailable, &mount),
    }
    let provider = match build_provider_for(&found.resolved.sso, found.key.source()).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, slug, "build_provider failed");
            return sso_error(SsoFailure::Unavailable, &mount);
        }
    };

    let (authorize_url, mut flow) = provider.begin();
    // Sealed with the flow, so the unauthenticated callback cannot choose them.
    flow.next = begin.next.as_deref().and_then(|n| mount.next(n));
    flow.page = Some(config.page.as_str().to_owned());
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return sso_error(SsoFailure::Incomplete, &mount);
    };
    let sealed = seal_flow(
        &flow,
        FlowScope::for_tenant(FlowPurpose::Member, &tenant, slug),
        secret.key(),
    );
    let flow_cookie = flow_cookie(&mount.path).set(&sealed, FLOW_TTL_SECS);
    redirect_with_cookie(&authorize_url, &flow_cookie)
}

/// The provider `slug` on the router's page for this tenant: its own row, or with
/// [`MemberAuthConfig::shared_providers`] a shared one. A shared row with no
/// tenant override never links by email here.
async fn member_provider(
    t: &TenantScope,
    config: &MemberAuthConfig,
    slug: &str,
    redirect_uri: String,
) -> Result<TenantProvider, SsoFailure> {
    let page = config.page;
    let registry = config.shared_providers.then(|| t.registry());
    match resolve_provider(t.pool(), registry, slug, Some(page), redirect_uri).await {
        Ok(Some(f)) => Ok(f.for_member()),
        Ok(None) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", slug, %page, "SSO provider not found, disabled or not on this page");
            Err(SsoFailure::UnknownProvider)
        }
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, slug, "SSO provider resolve failed");
            Err(SsoFailure::Unavailable)
        }
    }
}

/// `GET {login_base}/sso/{slug}/callback` — exchange the code,
/// find-or-provision the member, mint the member session cookie.
fn sso_callback<T: Into<TenantScope>>(
    t: T,
    crate::forms::NulFreePath(sso): crate::forms::NulFreePath<SsoPath>,
    Extension(config): Extension<MemberAuthConfig>,
    Query(params): Query<CallbackParams>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_callback_in(t.into(), sso, config, params, req)
}

async fn sso_callback_in(
    t: TenantScope,
    sso: SsoPath,
    config: MemberAuthConfig,
    params: CallbackParams,
    req: Request,
) -> Response {
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, sso.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let slug = sso.slug.as_str();
    let clear_flow = |resp: Response| clear_flow(resp, &mount.path);
    let secret = t.session_secret().clone();

    if let Some(err) = params.error {
        tracing::warn!(target: "rustango::tenancy::member_auth", slug, error = %err, "IdP returned an error");
        return sso_error(SsoFailure::Denied, &mount);
    }
    let (Some(code), Some(state)) = (params.code, params.state) else {
        return sso_error(SsoFailure::Malformed, &mount);
    };

    let Some(sealed) = flow_cookie(&mount.path).read(&parts.headers) else {
        return sso_error(SsoFailure::Expired, &mount);
    };
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return sso_error(SsoFailure::Incomplete, &mount);
    };
    let flow = match open_flow(
        sealed,
        FlowScope::for_tenant(FlowPurpose::Member, &tenant, slug),
        secret.key(),
    ) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", error = %e, "open_flow failed");
            return sso_error(SsoFailure::Expired, &mount);
        }
    };
    // Sealed for this router's page: another router's flow never finishes here.
    if flow.page.as_deref() != Some(config.page.as_str()) {
        return clear_flow(sso_error(SsoFailure::UnknownProvider, &mount));
    }

    let pool = t.pool();
    let scope = crate::auth::sso::policy::org_throttle_scope(&t.org);
    let attempt =
        match crate::auth::sso::policy::throttle_begin(&scope, &parts.extensions, &parts.headers)
            .await
        {
            Ok(a) => a,
            Err(refused) => return clear_flow(refused),
        };
    // Claimed only past the throttle, so a throttled callback can be retried.
    if !crate::auth::sso::claim_flow(&flow) {
        tracing::warn!(target: "rustango::tenancy::member_auth", slug, "SSO flow already used");
        return clear_flow(sso_error(SsoFailure::Expired, &mount));
    }

    let Some(redirect_uri) = mount.callback_uri(&parts, slug) else {
        return clear_flow(sso_error(SsoFailure::Unavailable, &mount));
    };
    let found = match member_provider(&t, &config, slug, redirect_uri).await {
        Ok(f) => f,
        Err(failure) => return clear_flow(sso_error(failure, &mount)),
    };
    let key = &found.key;
    let provider = match build_provider_for(&found.resolved.sso, key.source()).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, "build_provider failed on callback");
            return clear_flow(sso_error(SsoFailure::Unavailable, &mount));
        }
    };

    let identity = match provider.complete(&flow, &code, &state).await {
        Ok((user, tokens)) => Identity::from_handshake(&provider, user, &tokens, &flow).await,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, "oauth2 complete failed");
            let failure = match e {
                crate::auth::oauth2::OAuthError::StateMismatch
                | crate::auth::oauth2::OAuthError::FlowExpired => SsoFailure::Expired,
                _ => SsoFailure::Upstream,
            };
            attempt.failed().await;
            return clear_flow(sso_error(failure, &mount));
        }
    };

    let policy = found
        .policy
        .clone()
        .default_signup(default_signup(config.auto_provision));
    let outcome = super::sso::admit_on(super::sso::AdmitOn {
        org: &t.org,
        pool,
        surface: Surface::Member,
        signal_source: MEMBER_SIGNAL_SOURCE,
        slug,
        key,
        policy: &policy,
        identity: &identity,
        parts: &parts,
    })
    .await;
    let admitted = match outcome {
        Ok(a) => a,
        // A finished sign-in that waits for approval: not a failed login.
        Err(super::sso::NotAdmitted::Pending) => {
            attempt.prompted().await;
            return clear_flow(sso_error(SsoFailure::Pending, &mount));
        }
        Err(super::sso::NotAdmitted::Refused) => {
            attempt.failed().await;
            // One answer for every refusal: the rule stays in the log and audit.
            return clear_flow(sso_error(SsoFailure::Refused, &mount));
        }
        Err(super::sso::NotAdmitted::Failed) => {
            return clear_flow(sso_error(SsoFailure::Incomplete, &mount));
        }
    };
    let member_id = admitted.user_id;

    let member = match tenant_user(pool, member_id).await {
        Some(u) if u.active => u,
        Some(_) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", member_id, "member deactivated during sign-in");
            return clear_flow(sso_error(SsoFailure::Refused, &mount));
        }
        None => {
            tracing::warn!(target: "rustango::tenancy::member_auth", member_id, "member missing after sign-in");
            return clear_flow(sso_error(SsoFailure::Incomplete, &mount));
        }
    };
    attempt.succeeded().await;
    let ttl = policy.session_ttl(config.session_ttl, member.is_superuser);
    let signed = Signed {
        user: member,
        created: admitted.created,
        tenant,
        key: key.clone(),
        next: flow.next.as_deref().and_then(|n| mount.next(n)),
        ttl,
        identity: Some(identity),
    };
    clear_flow(finish_member(&t, &config, &mount, slug, secret, signed, &parts).await)
}

/// An admitted member, about to get the session or the app's hook.
struct Signed {
    user: User,
    created: bool,
    tenant: crate::core::tenant::TenantSlug,
    key: ProviderKey,
    next: Option<String>,
    ttl: i64,
    identity: Option<Identity>,
}

/// The last step of every member sign-in: `user_logged_in`, then the app's
/// hook, else the member cookie and the landing.
async fn finish_member(
    t: &TenantScope,
    config: &MemberAuthConfig,
    mount: &Mount,
    slug: &str,
    secret: SessionSecret,
    s: Signed,
    parts: &Parts,
) -> Response {
    let Some(member_id) = s.user.id.get().copied() else {
        return sso_error(SsoFailure::Incomplete, mount);
    };
    crate::orm::signals::auth::send_user_logged_in(
        crate::orm::signals::auth::UserLoggedInContext {
            source: MEMBER_SIGNAL_SOURCE,
            user_id: member_id,
            username: s.user.username.clone(),
            is_superuser: s.user.is_superuser,
            request: crate::orm::signals::auth::meta_from_parts(
                &parts.extensions,
                &parts.headers,
                Some(parts.uri.path()),
            ),
            tenant: Some(t.org.slug.clone()),
        },
    )
    .await;
    if let Some(hook) = &config.on_sign_in {
        let sign_in = SsoSignIn {
            user: s.user,
            created: s.created,
            org: t.org.clone(),
            tenant: s.tenant,
            pool: t.pool().clone(),
            provider: slug.to_owned(),
            key: s.key,
            page: config.page,
            next: s.next,
            session_ttl: s.ttl,
            identity: s.identity,
            secret,
            mount_path: mount.path.clone(),
        };
        return (hook.0)(sign_in).await;
    }
    let Ok(cookie) = mount.mint_cookie(&secret, &s.user, &s.tenant, s.ttl) else {
        return sso_error(SsoFailure::Incomplete, mount);
    };
    let landing = safe_landing(s.next.as_deref(), &mount.url(&config.landing_url));
    redirect_with_cookie(&landing, &cookie)
}

/// `GET {login_base}/sso/{slug}/handoff` — finish a sign-in the central
/// SSO host ran: check the hand-back, then the session or the app's hook.
fn sso_handoff<T: Into<TenantScope>>(
    t: T,
    crate::forms::NulFreePath(sso): crate::forms::NulFreePath<SsoPath>,
    Extension(config): Extension<MemberAuthConfig>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_handoff_in(t.into(), sso, config, req)
}

async fn sso_handoff_in(
    t: TenantScope,
    sso: SsoPath,
    config: MemberAuthConfig,
    req: Request,
) -> Response {
    use super::sso_central as central;
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, sso.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let slug = sso.slug.as_str();
    let params: central::HandoffParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let mut resp = match (params.sso_error, params.t) {
        (Some(code), _) => sso_error(
            SsoFailure::from_code(&code).unwrap_or(SsoFailure::Expired),
            &mount,
        ),
        (None, None) => sso_error(SsoFailure::Expired, &mount),
        (None, Some(token)) => handoff_member(&t, &config, &mount, slug, &token, &parts).await,
    };
    for c in central::clear_bind_cookie() {
        if let Ok(v) = header::HeaderValue::from_str(&c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    super::sso_handoff::no_leak(resp.headers_mut());
    resp
}

async fn handoff_member(
    t: &TenantScope,
    config: &MemberAuthConfig,
    mount: &Mount,
    slug: &str,
    token: &str,
    parts: &Parts,
) -> Response {
    use super::sso_central::{self as central, Purpose};
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return sso_error(SsoFailure::Incomplete, mount);
    };
    let secret = t.session_secret().clone();
    let login_path = mount.url(&mount.login);
    let expect = central::Expect {
        purpose: Purpose::Member,
        page: config.page.as_str(),
        login_path: &login_path,
        slug,
        tenant: &tenant,
    };
    let handed = match central::redeem_finish(
        parts,
        token,
        &expect,
        &secret,
        t.registry(),
        t.pool(),
    )
    .await
    {
        Ok(h) => h,
        Err(super::impersonation_handoff::HandoffError::StoreUnavailable) => {
            return sso_error(SsoFailure::Unavailable, mount);
        }
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", slug, "SSO hand-back refused: {e}");
            return sso_error(SsoFailure::Expired, mount);
        }
    };
    // Still the same shared row on this router's page.
    let key = match member_provider(t, config, slug, String::new()).await {
        Ok(f) if f.key.source() == LinkSource::Shared && f.resolved.id == handed.row => f.key,
        Ok(_) => return sso_error(SsoFailure::UnknownProvider, mount),
        Err(failure) => return sso_error(failure, mount),
    };
    let signed = Signed {
        user: handed.user,
        created: handed.created,
        tenant,
        key,
        next: handed.next.as_deref().and_then(|n| mount.next(n)),
        ttl: handed.ttl,
        identity: None,
    };
    finish_member(t, config, mount, slug, secret, signed, parts).await
}

/// The auth-signal `source` for a member SSO sign-in.
const MEMBER_SIGNAL_SOURCE: &str = "member_sso";

/// The member flow's sign-up mode when the provider sets none.
pub(crate) fn default_signup(auto_provision: bool) -> SignupMode {
    if auto_provision {
        SignupMode::Open
    } else {
        SignupMode::Closed
    }
}

/// A tenant's users. Privileged = superuser, or holds any role or admin
/// permission; a read error counts as privileged.
pub struct TenantAccounts<'a>(pub &'a Pool);

impl TenantAccounts<'_> {
    async fn account(&self, user: &User) -> Result<Option<Account>, String> {
        let Some(user_id) = user.id.get().copied() else {
            return Ok(None);
        };
        let privileged = user.is_superuser || holds_permissions(self.0, user_id).await;
        let a = Account::new(user_id, privileged, user.active)
            .with_superuser(user.is_superuser)
            .with_created_at(user.created_at);
        Ok(Some(match user.joined() {
            Some(at) => a.with_joined_at(at),
            None => a,
        }))
    }
}

/// Whether `user_id` holds any role (even one with no permission yet) or
/// permission; a read error counts as yes. Under an app source that replaces
/// the framework tables, only its codenames count: leftover roles mean nothing.
async fn holds_permissions(pool: &Pool, user_id: i64) -> bool {
    use crate::core::Model as _;
    use crate::sql::ExistsPool as _;
    let roles_count =
        !crate::auth::grants::managed_elsewhere(crate::auth::permissions::UserRole::SCHEMA.table);
    let has_role = if roles_count {
        crate::auth::permissions::UserRole::objects()
            .filter("user_id", user_id)
            .exists(pool)
            .await
    } else {
        Ok(false)
    };
    if !matches!(has_role, Ok(false)) {
        return true;
    }
    crate::auth::permissions::user_permissions(crate::auth::permissions::UserId::new(user_id), pool)
        .await
        .map_or(true, |perms| !perms.is_empty())
}

/// Whether some active user with an email is not privileged, so email
/// linking could sign them in (#2359).
pub(crate) async fn any_email_linkable(pool: &Pool) -> Result<bool, crate::sql::ExecError> {
    let ids = crate::query::QuerySet::<User>::new()
        .filter("active", true)
        .filter("is_superuser", false)
        .filter("email__isnull", false)
        .exclude("email", "")
        .values_list_flat("id")
        .fetch::<i64>(pool)
        .await?;
    // Sign-in's own rule; stops at the first user without permissions.
    for id in ids {
        if !holds_permissions(pool, id).await {
            return Ok(true);
        }
    }
    Ok(false)
}

impl AccountLookup for TenantAccounts<'_> {
    const TENANT_USERS: bool = true;

    async fn by_id(&self, id: i64) -> Result<Option<Account>, String> {
        match find_tenant_user(self.0, id)
            .await
            .map_err(|e| e.to_string())?
        {
            Some(u) => self.account(&u).await,
            None => Ok(None),
        }
    }

    async fn by_email(&self, email: &str) -> Result<EmailLookup, String> {
        use crate::sql::FetcherPool as _;
        let rows = User::objects()
            .filter("email__iexact", email.to_owned())
            .fetch(self.0)
            .await
            .map_err(|e| format!("lookup: {e}"))?;
        match EmailLookup::pick(&rows, email, |u| u.email.as_deref()) {
            Ok(Some(u)) => Ok(self
                .account(u)
                .await?
                .map_or(EmailLookup::Missing, EmailLookup::Found)),
            Ok(None) => Ok(EmailLookup::Missing),
            Err(()) => Ok(EmailLookup::Collides),
        }
    }
}

/// The tenant user with this id; a driver error is an error, not "missing".
pub(crate) async fn find_tenant_user(
    pool: &Pool,
    id: i64,
) -> Result<Option<User>, crate::sql::ExecError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    Ok(User::objects()
        .where_(User::id.eq(id))
        .fetch(pool)
        .await?
        .into_iter()
        .next())
}

/// The tenant user with this id, if it can be read.
pub(crate) async fn tenant_user(pool: &Pool, id: i64) -> Option<User> {
    find_tenant_user(pool, id).await.ok().flatten()
}

/// Sanitize a `?next` redirect target: only a same-origin absolute
/// path is honored, else fall back to `landing`.
///
/// Delegates to `auth_decorators::safe_next`, the one hardened copy of
/// this rule. The hand-rolled version here checked `starts_with('/')`
/// and `!starts_with("//")` and accepted `/\evil.example/x`, which a
/// browser rewrites to `//evil.example/x` — and the result goes
/// straight into `LOCATION` via `redirect_with_cookie`. Found by the
/// ratchet added with the #1526 re-fix; the review of PR #1604 caught
/// the two sibling copies and missed this one.
fn safe_landing(next: Option<&str>, landing: &str) -> String {
    next.and_then(crate::auth::decorators::safe_next)
        .unwrap_or_else(|| landing.to_owned())
}

/// A `303 See Other` redirect carrying a single `Set-Cookie`.
/// IdP discovery can yield bytes a header rejects: a 500, not a panic.
fn redirect_with_cookie(location: &str, cookie: &str) -> Response {
    let (Ok(location), Ok(cookie)) = (
        header::HeaderValue::from_str(location),
        header::HeaderValue::from_str(cookie),
    ) else {
        tracing::error!(target: "rustango::error", "member sso: redirect URL or cookie is not a valid header value");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut resp = StatusCode::SEE_OTHER.into_response();
    resp.headers_mut().insert(header::LOCATION, location);
    resp.headers_mut().insert(header::SET_COOKIE, cookie);
    resp
}

/// Append a flow-cookie-clearing `Set-Cookie` to a response.
fn clear_flow(mut resp: Response, path: &str) -> Response {
    for c in flow_cookie(path).clear() {
        if let Ok(v) = c.parse() {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// The member flow cookie under `path`: `__Host-` at `/` over HTTPS.
fn flow_cookie(path: &str) -> crate::auth::sso::FlowCookie<'_> {
    crate::auth::sso::FlowCookie::new(FLOW_COOKIE, path, secure_cookies())
}

/// Why a member sign-in stopped: picks the error page's status and text,
/// or the `?sso_error=` code sent to [`MemberAuthConfig::error_url`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SsoFailure {
    /// Missing secret, bad config, provider discovery down.
    Unavailable,
    UnknownProvider,
    /// The IdP said no.
    Denied,
    Malformed,
    /// No, stale or mismatched flow state.
    Expired,
    /// The code exchange or userinfo call failed.
    Upstream,
    /// Any refused sign-in; which rule refused it is never shown.
    Refused,
    /// Our own read or write failed after the IdP answered.
    Incomplete,
    /// The account waits for approval; told only to the one who signed in.
    Pending,
}

impl SsoFailure {
    /// The `?sso_error=` value: `unavailable`, `unknown_provider`, `denied`
    /// (the identity provider said no), `invalid`, `expired`, `upstream`,
    /// `refused` (any sign-in rule; which one stays in the server log),
    /// `incomplete` or `pending` (the account waits for approval).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::UnknownProvider => "unknown_provider",
            Self::Denied => "denied",
            Self::Malformed => "invalid",
            Self::Expired => "expired",
            Self::Upstream => "upstream",
            Self::Refused => "refused",
            Self::Incomplete => "incomplete",
            Self::Pending => "pending",
        }
    }

    /// The failure a [`Self::code`] names.
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        [
            Self::Unavailable,
            Self::UnknownProvider,
            Self::Denied,
            Self::Malformed,
            Self::Expired,
            Self::Upstream,
            Self::Refused,
            Self::Incomplete,
            Self::Pending,
        ]
        .into_iter()
        .find(|f| f.code() == code)
    }

    fn status(self) -> StatusCode {
        match self {
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::UnknownProvider => StatusCode::NOT_FOUND,
            Self::Malformed | Self::Expired => StatusCode::BAD_REQUEST,
            Self::Upstream => StatusCode::BAD_GATEWAY,
            Self::Denied | Self::Refused | Self::Pending => StatusCode::FORBIDDEN,
            Self::Incomplete => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "Sign-in is temporarily unavailable.",
            Self::UnknownProvider => "That sign-in method is not available.",
            Self::Denied => "Sign-in was cancelled or denied.",
            Self::Malformed => "Malformed sign-in response.",
            Self::Expired => "Your sign-in session expired. Please try again.",
            Self::Upstream => "Sign-in failed. Please try again.",
            Self::Refused => {
                "You can't sign in with this account. Please contact your administrator."
            }
            Self::Incomplete => "Could not complete sign-in.",
            Self::Pending => {
                "Your account is waiting for approval. You can sign in once it is approved."
            }
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Pending => "Waiting for approval",
            _ => "Sign-in error",
        }
    }
}

/// The failure page: its own status, never cached, kept by the error-page
/// layer. With [`MemberAuthConfig::error_url`], a redirect there instead.
fn sso_error(failure: SsoFailure, mount: &Mount) -> Response {
    if let Some(url) = &mount.error_url {
        let sep = if url.contains('?') { '&' } else { '?' };
        let to = format!("{}{sep}sso_error={}", mount.url(url), failure.code());
        let mut resp = match header::HeaderValue::from_str(&to) {
            Ok(v) => {
                let mut r = StatusCode::SEE_OTHER.into_response();
                r.headers_mut().insert(header::LOCATION, v);
                r
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        return resp;
    }
    let back = crate::text::html_escape(&mount.login_url());
    let message = crate::text::html_escape(failure.message());
    let title = failure.title();
    // The inlined theme carries the request's nonce: strict CSP (#2144).
    let style = crate::styles::inline_style();
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title>{style}\
         <body class=\"rg-standalone rg-error\"><main><h1>{title}</h1><p class=\"message\">{message}</p>\
         <p class=\"actions\"><a class=\"btn btn-primary\" href=\"{back}\">Back to sign-in</a></p></main></body>"
    );
    let mut resp = Response::builder()
        .status(failure.status())
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(html))
        .expect("valid response");
    resp.extensions_mut()
        .insert(crate::http::error_pages::KeepBody);
    resp
}

#[cfg(test)]
mod tests {
    /// A hook needs Secure cookies outside dev; the plain member cookie does not.
    #[test]
    fn a_hook_needs_secure_cookies_outside_dev() {
        use axum::response::IntoResponse as _;
        let plain = super::MemberAuthConfig::default();
        assert!(super::check_config(&plain, false).is_ok());
        let hook = plain.with_on_sign_in(Some(super::OnSignIn::new(|_| async {
            axum::http::StatusCode::OK.into_response()
        })));
        assert!(super::check_config(&hook, true).is_ok());
        assert!(super::check_config(&hook, false).is_err());
    }

    use super::*;
    use crate::tenancy::session::SessionError;
    use crate::tenancy::tenant_console;
    use base64::Engine as _;

    fn secret() -> SessionSecret {
        SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec())
    }

    fn fp() -> PasswordFingerprint {
        PasswordFingerprint::of(&secret(), "$argon2id$test")
    }

    /// An unsaved user has no id to sign: an error, not a panic.
    #[cfg(feature = "testkit")]
    #[test]
    fn mint_cookie_refuses_an_unsaved_user() {
        let user = crate::testkit::user();
        let tenant = crate::core::tenant::TenantSlug::new(1, "acme");
        assert!(mint_cookie(&secret(), &user, &tenant, 60).is_err());
    }

    /// #2560 — provisioning a user from any verified email is opt-in.
    #[test]
    fn member_sso_does_not_auto_provision_by_default() {
        assert!(!MemberAuthConfig::default().auto_provision);
    }

    /// A sign-up waiting for approval gets its own page, not a refusal.
    #[tokio::test]
    async fn a_pending_signup_gets_the_waiting_page() {
        let mount = Mount {
            path: "/".into(),
            login: "/login".into(),
            error_url: None,
        };
        let resp = sso_error(SsoFailure::Pending, &mount);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("<h1>Waiting for approval</h1>"), "{html}");
        assert!(
            html.contains("waiting for approval. You can sign in once"),
            "{html}"
        );
    }

    /// #2144: the SSO error page passes a strict CSP: no style attribute,
    /// and its `<style>` carries the request's nonce.
    #[tokio::test]
    async fn sso_error_page_passes_a_strict_csp() {
        use crate::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt as _, Nonce};
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route(
                "/",
                axum::routing::get(|axum::Extension(n): axum::Extension<Nonce>| async move {
                    let mount = Mount {
                        path: "/".into(),
                        login: "/login".into(),
                        error_url: None,
                    };
                    let mut resp = sso_error(SsoFailure::Malformed, &mount);
                    resp.headers_mut()
                        .insert("x-nonce", n.value().parse().unwrap());
                    resp
                }),
            )
            .csp_nonce(CspNonceLayer::default());
        let req = axum::http::Request::new(Body::empty());
        let resp = app.oneshot(req).await.unwrap();
        let nonce = resp.headers()["x-nonce"].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(!html.contains(" style="), "{html}");
        assert!(
            html.contains(&format!(r#"<style nonce="{nonce}">"#)),
            "{html}"
        );
    }

    // ---- A. domain separation (security-critical) -------------------

    #[test]
    fn member_cookie_round_trips() {
        let s = secret();
        let value = encode(&s, &MemberSessionPayload::new(7, &acme(), 3600, fp()));
        let back = decode(&s, &acme(), &value).expect("round-trips");
        assert_eq!(back.uid, 7);
        assert_eq!(back.slug, "acme");
        assert_eq!(back.aud, "member");
    }

    #[test]
    fn member_cookie_never_validates_as_tenant_cookie() {
        // A member cookie fed to the tenant-console decoder must fail —
        // the domain tag makes the signed message disjoint, so the HMAC
        // never matches.
        let s = secret();
        let member_value = encode(&s, &MemberSessionPayload::new(7, &acme(), 3600, fp()));
        let err = tenant_console::decode(
            &s,
            &crate::core::tenant::TenantSlug::new(1, "acme"),
            &member_value,
        )
        .unwrap_err();
        assert!(
            matches!(err, SessionError::BadSignature),
            "member cookie must not validate as a tenant cookie, got {err:?}"
        );
    }

    #[test]
    fn tenant_cookie_never_validates_as_member_cookie() {
        let s = secret();
        let tenant_value = tenant_console::encode(
            &s,
            &tenant_console::TenantSessionPayload::new(
                crate::core::UserId::new(7),
                &crate::core::tenant::TenantSlug::new(1, "acme"),
                3600,
                fp(),
            ),
        );
        let err = decode(&s, &acme(), &tenant_value).unwrap_err();
        assert!(
            matches!(err, MemberSessionError::BadSignature),
            "tenant cookie must not validate as a member cookie, got {err:?}"
        );
    }

    #[test]
    fn member_decode_rejects_wrong_slug() {
        let s = secret();
        let value = encode(&s, &MemberSessionPayload::new(7, &acme(), 3600, fp()));
        assert_eq!(
            decode(
                &s,
                &crate::core::tenant::TenantSlug::new(2, "globex"),
                &value
            )
            .unwrap_err(),
            MemberSessionError::WrongTenant
        );
    }

    #[test]
    fn member_decode_rejects_expired() {
        let s = secret();
        let value = encode(&s, &MemberSessionPayload::new(7, &acme(), -10, fp()));
        assert_eq!(
            decode(&s, &acme(), &value).unwrap_err(),
            MemberSessionError::Expired
        );
    }

    #[test]
    fn member_decode_rejects_tampered_signature() {
        let s = secret();
        let value = encode(&s, &MemberSessionPayload::new(7, &acme(), 3600, fp()));
        let (_, sig) = value.split_once('.').unwrap();
        let evil = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"uid":999,"slug":"acme","exp":9999999999,"iat":0,"aud":"member"}"#);
        let tampered = format!("{evil}.{sig}");
        assert_eq!(
            decode(&s, &acme(), &tampered).unwrap_err(),
            MemberSessionError::BadSignature
        );
    }

    fn acme() -> crate::core::tenant::TenantSlug {
        crate::core::tenant::TenantSlug::new(1, "acme")
    }

    /// A tenant that reuses a purged tenant's slug refuses its member cookies,
    /// and a cookie with no `org` does not parse.
    #[test]
    fn member_decode_rejects_a_purged_tenants_cookie() {
        let s = secret();
        let value = encode(&s, &MemberSessionPayload::new(7, &acme(), 3600, fp()));
        let heir = crate::core::tenant::TenantSlug::new(2, "acme");
        assert_eq!(
            decode(&s, &heir, &value).unwrap_err(),
            MemberSessionError::WrongTenant
        );
        let mut json =
            serde_json::to_value(MemberSessionPayload::new(7, &acme(), 3600, fp())).unwrap();
        json.as_object_mut().unwrap().remove("org");
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&json).unwrap());
        let sig = crate::auth::signed_cookie::sign_tagged(&s, MEMBER_DOMAIN_TAG, b64.as_bytes());
        let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
        let zero = crate::core::tenant::TenantSlug::new(0, "acme");
        assert_eq!(
            decode(&s, &zero, &format!("{b64}.{sig_b64}")).unwrap_err(),
            MemberSessionError::Malformed
        );
    }

    #[test]
    fn member_decode_rejects_wrong_audience() {
        let s = secret();
        // Hand-mint a payload with a non-"member" audience, correctly
        // signed under the member domain tag — only `aud` is wrong.
        let payload = MemberSessionPayload {
            uid: 7,
            slug: "acme".to_owned(),
            org: 1,
            exp: chrono::Utc::now().timestamp() + 3600,
            iat: chrono::Utc::now().timestamp(),
            aud: "admin".to_owned(),
            pwf: fp(),
        };
        let value = encode(&s, &payload);
        assert_eq!(
            decode(&s, &acme(), &value).unwrap_err(),
            MemberSessionError::WrongAudience
        );
    }

    #[test]
    fn member_decode_rejects_malformed() {
        let s = secret();
        assert_eq!(
            decode(&s, &acme(), "not-a-cookie").unwrap_err(),
            MemberSessionError::Malformed
        );
    }

    // ---- external_base (pure) ---------------------------------------

    fn parts_with(headers: &[(&str, &str)]) -> Parts {
        let mut b = axum::http::Request::builder().uri("/auth/sso/google/callback");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap().into_parts().0
    }

    /// A client can't pick the `redirect_uri` host with forwarded headers (#1842).
    #[test]
    fn external_base_ignores_forwarded_headers_from_an_untrusted_peer() {
        let parts = parts_with(&[
            ("x-forwarded-proto", "http"),
            ("x-forwarded-host", "evil.example.com"),
            ("host", "gym.example.com"),
        ]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("https://gym.example.com")
        );
    }

    #[test]
    fn external_base_honors_forwarded_headers_from_a_trusted_proxy() {
        let mut parts = parts_with(&[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "g.example.com"),
            ("host", "internal:8080"),
        ]);
        parts
            .extensions
            .insert(crate::middleware::real_ip::TrustedRealIp(
                [203, 0, 113, 9].into(),
            ));
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("https://g.example.com")
        );
    }

    #[test]
    fn external_base_localhost_defaults_to_http() {
        let parts = parts_with(&[("host", "downtown.localhost:8080")]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("http://downtown.localhost:8080")
        );
    }

    /// A public host that only contains `localhost` stays https.
    #[test]
    fn external_base_localhost_lookalike_stays_https() {
        for host in [
            "localhost.evil.com",
            "notlocalhost.com:8443",
            "127.evil.com",
        ] {
            assert_eq!(
                external_base(&parts_with(&[("host", host)])).as_deref(),
                Some(format!("https://{host}").as_str()),
                "{host}"
            );
        }
        let parts = parts_with(&[("host", "127.0.0.1:8080")]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn external_base_public_host_defaults_to_https() {
        let parts = parts_with(&[("host", "gym.example.com")]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("https://gym.example.com")
        );
    }

    /// The `redirect_uri` never takes userinfo from the Host (#2173).
    #[test]
    fn external_base_refuses_a_host_with_userinfo() {
        for host in ["good.com:1@evil.com:2", "good.com@evil.com"] {
            assert_eq!(
                external_base(&parts_with(&[("host", host)])),
                None,
                "{host}"
            );
        }
        let mut parts = parts_with(&[("x-forwarded-host", "a@evil.com"), ("host", "gym.test")]);
        parts
            .extensions
            .insert(crate::middleware::real_ip::TrustedRealIp(
                [203, 0, 113, 9].into(),
            ));
        assert_eq!(external_base(&parts), None);
    }

    /// #2251 — logout clears the member cookie at the path SSO minted it with.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn logout_clears_the_cookie_where_it_was_minted() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<User>(&pool)
            .await
            .unwrap();
        let mut user = crate::testkit::user();
        user.insert(&pool).await.unwrap();
        let org = crate::testkit::org_with(|o| {
            o.path_prefix = Some("/acme".into());
        });
        let path_of = |cookie: &str| {
            cookie
                .split("; ")
                .find_map(|a| a.strip_prefix("Path="))
                .map(str::to_owned)
        };
        let minted = Mount::at(&org, "/acme/auth/sso/corp/callback", "/auth")
            .mint_cookie(
                &secret(),
                &user,
                &crate::core::tenant::TenantSlug::new(1, "acme"),
                60,
            )
            .unwrap();
        let cleared = logout_at(&pool, &user, &org, "/acme/logout").await.unwrap();
        assert_eq!(path_of(&minted).as_deref(), Some("/acme"));
        assert_eq!(path_of(&cleared), path_of(&minted));
    }

    /// Under a path prefix, `?next` must stay under it.
    #[test]
    fn a_prefix_mount_lands_only_under_its_prefix() {
        let at = |path: &str| Mount {
            path: path.into(),
            login: "/auth".into(),
            error_url: None,
        };
        assert_eq!(
            at("/acme").next("/acme/dash").as_deref(),
            Some("/acme/dash")
        );
        assert_eq!(at("/acme").next("/acme").as_deref(), Some("/acme"));
        assert_eq!(at("/acme").next("/globex/dash"), None);
        assert_eq!(at("/acme").next("/acmex"), None);
        assert_eq!(
            at("/").next("/globex/dash").as_deref(),
            Some("/globex/dash")
        );
        assert_eq!(at("/").next("//evil.example"), None);
    }

    // ---- safe_landing -----------------------------------------------

    #[test]
    fn safe_landing_only_allows_same_origin_paths() {
        assert_eq!(safe_landing(Some("/dashboard"), "/"), "/dashboard");
        assert_eq!(safe_landing(Some("//evil.com"), "/"), "/");
        assert_eq!(safe_landing(Some("https://evil.com"), "/"), "/");
        assert_eq!(safe_landing(None, "/home"), "/home");
        // The case the hand-rolled version accepted: starts with `/`,
        // is not `//`, and the browser rewrites `\` to `/` so it
        // leaves as protocol-relative `//evil.com/x` (#1526).
        assert_eq!(safe_landing(Some("/\\evil.com/x"), "/"), "/");
        assert_eq!(safe_landing(Some("/%5Cevil.com/x"), "/"), "/");
    }

    #[test]
    fn redirect_with_cookie_rejects_bad_header_bytes_without_panicking() {
        let resp = redirect_with_cookie("https://idp.test/auth\n?x=1", "f=1; Path=/");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().get(header::LOCATION).is_none());
        let ok = redirect_with_cookie("https://idp.test/auth", "f=1; Path=/");
        assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    }
}
