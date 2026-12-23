//! One-time codes that hand a finished member SSO sign-in to an app's own
//! frontend.
//!
//! An app whose frontend keeps its own tokens (not the framework's session
//! cookie) cannot read the result of a redirect sign-in directly. The member
//! SSO routes ([`super::member_auth`]) run the sign-in and call the app's
//! [`OnSignIn`](super::member_auth::OnSignIn) hook, which answers with
//! [`SsoSignIn::redirect_with_code`]: a redirect to the frontend with a code
//! in the URL fragment. The frontend posts the code to the app, and the app
//! calls [`redeem_app_code`] for the signed-in user.
//!
//! ## What keeps a code safe
//!
//! * **Short.** It lives [`HANDOFF_TTL_SECS`] (60 seconds).
//! * **Single use on every replica.** Redeeming records its id in the
//!   registry's spent-token table ([`DbJtiStore`](super::DbJtiStore)).
//! * **Bound** to the tenant (slug and org id), the sign-in page and the
//!   browser: the redirect sets [`BROWSER_COOKIE`], the code holds its
//!   SHA-256, and redeeming needs the same cookie.
//! * **Not leaked.** The code rides in the fragment, which browsers never
//!   send to a server, and the redirect says `Referrer-Policy: no-referrer`
//!   and `Cache-Control: no-store`.
//! * **Rechecked.** Redeeming checks the provider is still offered on the
//!   page and reloads the user: a deactivated user, a changed password or
//!   a logout everywhere since the sign-in refuses the code.

use axum::http::request::Parts;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::impersonation_handoff::{random_id, JtiBlacklist, APP_CODE_TAG};
pub use super::impersonation_handoff::{HandoffError, HANDOFF_TTL_SECS};
use super::member_auth::SsoSignIn;
use crate::auth::signed_cookie::{secure_cookies, PasswordFingerprint, SessionSecret};
use crate::auth::sso::link::LinkSource;
use crate::auth::User;

/// The cookie [`SsoSignIn::redirect_with_code`] sets, so only that browser
/// can redeem the code. `__Host-` prefixed over HTTPS.
pub const BROWSER_COOKIE: &str = "rustango_sso_browser";

/// The browser cookie outlives the code a little, for a slow frontend.
const BROWSER_TTL_SECS: i64 = 2 * HANDOFF_TTL_SECS;

/// Spent ids of this kind in the shared spent-token table.
const JTI_PREFIX: &str = "sso-app:";

/// The signed code. Ids only: no email, no token.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppCode {
    org: i64,
    slug: String,
    uid: i64,
    provider: String,
    shared: bool,
    page: String,
    next: Option<String>,
    ttl: i64,
    /// SHA-256 (hex) of the browser cookie.
    bind: String,
    jti: String,
    exp: i64,
    iat: i64,
    pwf: PasswordFingerprint,
}

impl crate::auth::signed_cookie::Expiring for AppCode {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

/// The browser cookie: `Path=/`, so a path-prefix tenant gets `__Host-` too.
fn browser_cookie() -> crate::auth::sso::FlowCookie<'static> {
    crate::auth::sso::FlowCookie::new(BROWSER_COOKIE, "/", secure_cookies())
}

impl SsoSignIn {
    /// A `303` to `path` (under the tenant's path prefix) with a one-time
    /// code in the fragment (`#code=…`), binding it to this browser. The
    /// frontend reads the fragment, clears it (`history.replaceState`) and
    /// posts the code to the app, which calls [`redeem_app_code`].
    ///
    /// # Errors
    /// [`HandoffError::UnsafePath`] for a `path` that is not a local path
    /// under the tenant's prefix; [`HandoffError::InsecureCookies`] when
    /// cookies are not `Secure` outside the dev tier.
    pub fn redirect_with_code(&self, path: &str) -> Result<Response, HandoffError> {
        if !super::sso_central::cookies_ok() {
            return Err(HandoffError::InsecureCookies);
        }
        let target = if self.mount_path == "/" {
            path.to_owned()
        } else {
            format!("{}{path}", self.mount_path)
        };
        let target = crate::auth::decorators::safe_next(&target)
            .filter(|t| !t.contains('#'))
            .ok_or(HandoffError::UnsafePath)?;
        let uid = *self.user.id.get().ok_or(HandoffError::UserGone)?;
        let browser = random_id::<32>();
        let now = chrono::Utc::now().timestamp();
        let code = AppCode {
            org: self.tenant.org_id,
            slug: self.tenant.slug.clone(),
            uid,
            provider: self.provider.clone(),
            shared: self.key.source() == LinkSource::Shared,
            page: self.page.as_str().to_owned(),
            next: self.next.clone(),
            ttl: self.session_ttl,
            bind: crate::crypto::internal::sha256_hex(browser.as_bytes()),
            jti: random_id::<16>(),
            exp: now + HANDOFF_TTL_SECS,
            iat: crate::auth::signed_cookie::issued_at(self.user.sessions_revoked_at),
            pwf: PasswordFingerprint::of(&self.secret, &self.user.password_hash),
        };
        let sealed =
            crate::auth::signed_cookie::SealedToken::seal(self.secret.key(), APP_CODE_TAG, &code);
        let location = HeaderValue::from_str(&format!("{target}#code={sealed}"))
            .map_err(|_| HandoffError::UnsafePath)?;
        let cookie = HeaderValue::from_str(&browser_cookie().set(&browser, BROWSER_TTL_SECS))
            .map_err(|_| HandoffError::Malformed)?;
        let mut resp = StatusCode::SEE_OTHER.into_response();
        let h = resp.headers_mut();
        h.insert(header::LOCATION, location);
        h.append(header::SET_COOKIE, cookie);
        no_leak(h);
        Ok(resp)
    }
}

/// `no-referrer` and `no-store`, for any response that carries a code.
pub fn no_leak(headers: &mut axum::http::HeaderMap) {
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

/// A redeemed code: who signed in, where, and how.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AppSignIn {
    /// The user, reloaded from the tenant's `rustango_users`.
    pub user: User,
    pub tenant: crate::core::tenant::TenantSlug,
    /// The provider's slug.
    pub provider: String,
    /// The sign-in page the flow started on.
    pub page: crate::auth::sso::policy::LoginPage,
    /// The checked `?next` from the start URL.
    pub next: Option<String>,
    /// The longest session the provider allows, in seconds. An app that
    /// issues its own tokens must end them, and their refreshes, by then.
    pub session_ttl: i64,
    /// The provider's rules as of the redeem.
    policy: crate::auth::sso::policy::EffectivePolicy,
}

impl AppSignIn {
    /// A session of `base` seconds, cut to what the provider allows this
    /// user, by the rule the cookie sign-ins use.
    pub(crate) fn session_ttl_within(&self, base: i64) -> i64 {
        self.policy.session_ttl(base, self.user.is_superuser)
    }

    /// `Set-Cookie` values that remove the browser cookie; send them with
    /// the redeem's answer.
    #[must_use]
    pub fn clear_browser_cookie(&self) -> Vec<String> {
        browser_cookie().clear()
    }
}

/// Redeem `code` once, for this request's tenant and browser, as a sign-in
/// on `page`. Checks the signature and expiry, the tenant, the page, the
/// browser cookie and that the provider is still offered on the page; then
/// spends the code and reloads the user.
///
/// # Errors
/// [`HandoffError::Malformed`], [`HandoffError::BadSignature`],
/// [`HandoffError::Expired`], [`HandoffError::WrongTenant`] (also with no
/// tenant on the request), [`HandoffError::WrongPage`],
/// [`HandoffError::WrongBrowser`], [`HandoffError::ProviderGone`],
/// [`HandoffError::AlreadyUsed`], [`HandoffError::UserGone`], and
/// [`HandoffError::StoreUnavailable`] when the registry or tenant database
/// cannot be read.
pub async fn redeem_app_code(
    parts: &Parts,
    code: &str,
    page: crate::auth::sso::policy::LoginPage,
) -> Result<AppSignIn, HandoffError> {
    open_app_code(parts, code, page, true).await
}

/// The user `code` signs in, every check of [`redeem_app_code`] but the
/// spend: for a step that must pass before the code is used up.
#[cfg(feature = "totp")]
pub(crate) async fn peek_app_code(
    parts: &Parts,
    code: &str,
    page: crate::auth::sso::policy::LoginPage,
) -> Result<User, HandoffError> {
    open_app_code(parts, code, page, false)
        .await
        .map(|s| s.user)
}

async fn open_app_code(
    parts: &Parts,
    code: &str,
    page: crate::auth::sso::policy::LoginPage,
    spend: bool,
) -> Result<AppSignIn, HandoffError> {
    use crate::tenancy::middleware::{request_org, request_pool, session_keys};
    let keys = session_keys(&parts.extensions).ok_or(HandoffError::WrongTenant)?;
    let org = match request_org(parts, &parts.extensions).await {
        Some(Ok(Some(org))) => org,
        Some(Err(_)) => return Err(HandoffError::StoreUnavailable),
        _ => return Err(HandoffError::WrongTenant),
    };
    let tenant = crate::core::tenant::TenantSlug::of(&org).ok_or(HandoffError::WrongTenant)?;
    let c: AppCode =
        crate::auth::signed_cookie::SealedToken::open(keys.session.key(), APP_CODE_TAG, code)
            .map_err(super::session::SessionError::from)?;
    if !tenant.binds(&c.slug, c.org) {
        return Err(HandoffError::WrongTenant);
    }
    if c.page != page.as_str() {
        return Err(HandoffError::WrongPage);
    }
    let sent = browser_cookie()
        .read(&parts.headers)
        .filter(|b| !b.is_empty())
        .ok_or(HandoffError::WrongBrowser)?;
    let sent = crate::crypto::internal::sha256_hex(sent.as_bytes());
    if !crate::crypto::internal::constant_time_compare(sent.as_bytes(), c.bind.as_bytes()) {
        return Err(HandoffError::WrongBrowser);
    }
    let pool = match request_pool(&parts.extensions, &org).await {
        Some(Ok(p)) => p,
        _ => return Err(HandoffError::StoreUnavailable),
    };
    // Still offered here, from the same side: a tenant row that now hides
    // a shared one, a disabled row or a narrowed page refuses.
    let registry = c.shared.then_some(&keys.registry);
    let policy =
        match super::sso::resolve_provider(&pool, registry, &c.provider, Some(page), String::new())
            .await
        {
            Ok(Some(p)) if (p.key.source() == LinkSource::Shared) == c.shared => p.policy,
            Ok(_) => return Err(HandoffError::ProviderGone),
            Err(_) => return Err(HandoffError::StoreUnavailable),
        };
    if spend {
        JtiBlacklist::with_store(super::used_jti::default_store(keys.registry.clone()))
            .mark_used(&format!("{JTI_PREFIX}{}", c.jti), c.exp)
            .await?;
    }
    let user = super::member_auth::find_tenant_user(&pool, c.uid)
        .await
        .map_err(|_| HandoffError::StoreUnavailable)?
        .filter(|u| u.active && survives(keys.session, &c, u))
        .ok_or(HandoffError::UserGone)?;
    Ok(AppSignIn {
        user,
        tenant,
        provider: c.provider,
        page,
        next: c.next,
        session_ttl: c.ttl,
        policy,
    })
}

/// No password change or logout everywhere since the sign-in.
fn survives(secret: &SessionSecret, c: &AppCode, u: &User) -> bool {
    crate::tenancy::session::session_survives(
        secret,
        &c.pwf,
        c.iat,
        &u.password_hash,
        u.password_changed_at,
        u.sessions_revoked_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A code never opens as an impersonation handoff token under the same key.
    #[test]
    fn the_code_tag_is_its_own() {
        let secret = SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec());
        let acme = crate::core::tenant::TenantSlug::new(1, "acme");
        let code = AppCode {
            org: 1,
            slug: "acme".into(),
            uid: 7,
            provider: "corp".into(),
            shared: false,
            page: "member".into(),
            next: None,
            ttl: 60,
            bind: String::new(),
            jti: random_id::<16>(),
            exp: chrono::Utc::now().timestamp() + 60,
            iat: 0,
            pwf: PasswordFingerprint::of(&secret, "$h"),
        };
        let sealed =
            crate::auth::signed_cookie::SealedToken::seal(secret.key(), APP_CODE_TAG, &code);
        assert_eq!(
            super::super::impersonation_handoff::decode(&secret, &acme, &sealed).unwrap_err(),
            HandoffError::BadSignature
        );
    }
}
