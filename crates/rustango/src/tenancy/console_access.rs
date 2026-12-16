//! Who may enter the tenant console: one rule for each request, the password
//! sign-in and the SSO sign-in, and the one place a console session is minted.

use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use cookie::time::Duration as CookieDuration;
use cookie::{Cookie, SameSite};

use super::auth::User;
use super::routes::RouteConfig;
use super::session::SessionSecret;
use super::tenant_console::{self, TenantSessionPayload};
use crate::auth::login_throttle::LoginAttempt;
use crate::core::tenant::{Org, TenantSlug};
use crate::orm::signals::auth::AuthRequestMeta;

/// Who may enter the tenant console. Operators who open it from the
/// operator console always enter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ConsoleAccess {
    /// Superusers and holders of `auth.access_admin`.
    #[default]
    AccessAdmin,
    /// Superusers only, whatever their roles grant.
    SuperusersOnly,
    /// Any active user, limited to their table permissions.
    AnyActiveUser,
}

/// What a rule needs to decide for one user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Enter,
    Refuse,
    /// Enter only while the user holds this codename.
    Needs(&'static str),
}

impl ConsoleAccess {
    /// The rule `require_access_admin(required)` meant.
    #[must_use]
    pub(crate) const fn from_required(required: bool) -> Self {
        if required {
            Self::AccessAdmin
        } else {
            Self::AnyActiveUser
        }
    }

    /// The rule for an active user; the codename read is the caller's.
    #[must_use]
    pub(crate) const fn verdict(self, is_superuser: bool) -> Verdict {
        match (self, is_superuser) {
            (Self::AnyActiveUser, _) | (_, true) => Verdict::Enter,
            (Self::SuperusersOnly, false) => Verdict::Refuse,
            (Self::AccessAdmin, false) => {
                Verdict::Needs(crate::auth::permissions::ACCESS_ADMIN_CODENAME)
            }
        }
    }
}

/// Why [`console_access`] kept a user out.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConsoleRefused {
    #[error("no console access")]
    NoAccess,
    /// The permission read failed: refused, never let in.
    #[error("console access unreadable: {0}")]
    Storage(#[source] super::TenancyError),
    /// The user's second-factor device could not be read: refused.
    #[cfg(feature = "totp")]
    #[error("second-factor device unreadable: {0}")]
    Device(#[source] crate::sql::ExecError),
}

/// Whether `user` may enter the console under `rule`, read on `pool`.
pub(crate) async fn console_access(
    rule: ConsoleAccess,
    pool: &crate::sql::Pool,
    user: &User,
) -> Result<(), ConsoleRefused> {
    let Some(&uid) = user.id.get().filter(|_| user.active) else {
        return Err(ConsoleRefused::NoAccess);
    };
    let codename = match rule.verdict(user.is_superuser) {
        Verdict::Enter => return Ok(()),
        Verdict::Refuse => return Err(ConsoleRefused::NoAccess),
        Verdict::Needs(c) => c,
    };
    match crate::auth::permissions::has_perm(
        crate::auth::permissions::UserId::new(uid),
        codename,
        pool,
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(ConsoleRefused::NoAccess),
        Err(e) => Err(ConsoleRefused::Storage(e)),
    }
}

/// Whether `landing` opens the console, once the browser resolves it.
/// Elsewhere the session cookie serves the app's own pages.
pub(crate) fn leads_to_console(routes: &RouteConfig, landing: &str) -> bool {
    use super::routes::path_is_under;
    use crate::auth::decorators::{has_dot_segment, resolved_path};
    let admin = &routes.admin_url;
    let raw = landing.split(['?', '#']).next().unwrap_or_default();
    let path = resolved_path(landing);
    // A dot segment could resolve anywhere: count it as the console.
    admin.trim_end_matches('/').is_empty()
        || has_dot_segment(&path)
        || path_is_under(raw, admin)
        || path_is_under(&path, admin)
}

/// What a sign-in the access rule refused shows, before the tenant's own note.
pub(crate) const NO_ACCESS: &str =
    "Your account has no access to the admin. Ask your administrator for access.";

/// The tenant's `access_denied_message`, if set and readable.
#[cfg(feature = "sso")]
pub(crate) async fn denied_note(pool: &crate::sql::Pool) -> Option<String> {
    crate::auth::sso::policy::TenantSettings::load(pool)
        .await
        .ok()?
        .access_denied_message
}

/// [`NO_ACCESS`] and the tenant's note, for the password form's flash.
pub(crate) async fn refusal_text(
    #[cfg_attr(not(feature = "sso"), allow(unused_variables))] pool: &crate::sql::Pool,
) -> String {
    #[cfg(feature = "sso")]
    if let Some(note) = denied_note(pool).await {
        return format!("{NO_ACCESS} {note}");
    }
    NO_ACCESS.to_owned()
}

/// How a console sign-in proved who the user is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Via {
    Password,
    /// The provider slug, so a later refusal is audited against its link.
    Sso {
        provider: String,
    },
}

/// The signal `source` of a console SSO sign-in.
pub(crate) const SSO_SIGNAL_SOURCE: &str = "tenant_admin_sso";

impl Via {
    /// The `user_logged_in` / `user_login_failed` source.
    #[must_use]
    pub(crate) const fn signal_source(&self) -> &'static str {
        match self {
            Self::Password => "tenant_admin",
            Self::Sso { .. } => SSO_SIGNAL_SOURCE,
        }
    }
}

/// A console sign-in whose credential (password or IdP) has been checked.
pub(crate) struct ConsoleSignIn<'a> {
    pub(crate) org: &'a Org,
    pub(crate) tenant: &'a TenantSlug,
    pub(crate) secret: &'a SessionSecret,
    /// The tenant's pool, never the registry.
    pub(crate) pool: &'a crate::sql::Pool,
    pub(crate) routes: &'a RouteConfig,
    pub(crate) cookie_path: &'a str,
    pub(crate) rule: ConsoleAccess,
    /// The saved, active user, read after the credential check.
    pub(crate) user: &'a User,
    pub(crate) ttl_secs: i64,
    /// Where the browser goes: the checked `next` or landing rule.
    pub(crate) landing: String,
    pub(crate) via: Via,
    pub(crate) request: AuthRequestMeta,
}

/// The last steps of every console sign-in: second factor, access, mint.
/// Callers render the refusal: the password form and the SSO notice differ.
pub(crate) async fn finish_tenant_admin(
    s: ConsoleSignIn<'_>,
    attempt: LoginAttempt,
) -> Result<Response, ConsoleRefused> {
    // The code is asked before the access check, so a password alone never
    // tells whether the account has console access.
    #[cfg(feature = "totp")]
    if let Some(prompt) = super::console_totp::prompt(&s)
        .await
        .map_err(ConsoleRefused::Device)?
    {
        attempt.prompted().await;
        return Ok(prompt);
    }
    enter(s, attempt).await
}

/// Access, then mint: a sign-in that owes no code, or whose code was right.
pub(crate) async fn enter(
    s: ConsoleSignIn<'_>,
    attempt: LoginAttempt,
) -> Result<Response, ConsoleRefused> {
    let Some(&uid) = s.user.id.get() else {
        return Err(ConsoleRefused::NoAccess);
    };
    // A cookie that serves only app pages needs no console access (the
    // request check still guards the console).
    if leads_to_console(s.routes, &s.landing) {
        if let Err(e) = console_access(s.rule, s.pool, s.user).await {
            if matches!(e, ConsoleRefused::NoAccess) {
                // The credential was right; only the console is closed.
                attempt.succeeded().await;
            }
            return Err(e);
        }
    }
    attempt.succeeded().await;
    let mut resp = Redirect::to(&s.landing).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        session_cookie(s.secret, s.tenant, uid, s.cookie_path, s.user, s.ttl_secs),
    );
    crate::orm::signals::auth::send_user_logged_in(
        crate::orm::signals::auth::UserLoggedInContext {
            source: s.via.signal_source(),
            user_id: uid,
            username: s.user.username.clone(),
            is_superuser: s.user.is_superuser,
            request: s.request,
            tenant: Some(s.org.slug.clone()),
        },
    )
    .await;
    Ok(resp)
}

/// A new tenant session cookie for the saved `user`, bound to its current hash.
pub(crate) fn session_cookie(
    secret: &SessionSecret,
    tenant: &TenantSlug,
    uid: i64,
    cookie_path: &str,
    user: &User,
    ttl_secs: i64,
) -> HeaderValue {
    let mut payload = TenantSessionPayload::new(
        crate::core::UserId::new(uid),
        tenant,
        ttl_secs,
        super::session::PasswordFingerprint::of(secret, &user.password_hash),
    );
    payload.iat = crate::auth::signed_cookie::issued_at(user.sessions_revoked_at);
    let cookie_value = tenant_console::encode(secret, &payload);
    let cookie = Cookie::build((tenant_console::COOKIE_NAME, cookie_value))
        .path(cookie_path.to_owned())
        .http_only(true)
        .same_site(SameSite::Lax)
        // Secure in production; off in dev so plain-HTTP login works.
        .secure(crate::auth::signed_cookie::secure_cookies())
        .max_age(CookieDuration::seconds(ttl_secs))
        .build();
    HeaderValue::from_str(&cookie.to_string()).expect("cookie is ascii")
}

#[cfg(test)]
mod tests {
    use super::{leads_to_console, ConsoleAccess, Verdict};
    use crate::tenancy::routes::RouteConfig;

    #[test]
    fn each_rule_decides_once() {
        use ConsoleAccess::*;
        let codename = crate::auth::permissions::ACCESS_ADMIN_CODENAME;
        assert_eq!(AccessAdmin.verdict(false), Verdict::Needs(codename));
        assert_eq!(AccessAdmin.verdict(true), Verdict::Enter);
        assert_eq!(SuperusersOnly.verdict(false), Verdict::Refuse);
        assert_eq!(SuperusersOnly.verdict(true), Verdict::Enter);
        assert_eq!(AnyActiveUser.verdict(false), Verdict::Enter);
        assert_eq!(ConsoleAccess::from_required(true), AccessAdmin);
        assert_eq!(ConsoleAccess::from_required(false), AnyActiveUser);
    }

    /// Only a landing under the admin opens the console, however it is spelled.
    #[test]
    fn only_admin_landings_open_the_console() {
        let host = RouteConfig::default();
        let pre = RouteConfig::default().under_prefix("/t1");
        for to in [
            "/admin",
            "/admin/",
            "/admin/users?x=1",
            "/app/../admin/",
            "/%61dmin/",
        ] {
            assert!(leads_to_console(&host, to), "{to}");
        }
        for to in ["/", "/app", "/administer", "/app?next=/admin"] {
            assert!(!leads_to_console(&host, to), "{to}");
        }
        assert!(leads_to_console(&pre, "/t1/admin/"));
        assert!(!leads_to_console(&pre, "/t1/"));
        assert!(!leads_to_console(&pre, "/admin/"));
    }
}
