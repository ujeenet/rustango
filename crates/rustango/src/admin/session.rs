//! Signed-cookie session auth for the bare `admin` module: a `/login`
//! form, a signed cookie and a sidebar `Logout`, without the tenancy
//! stack.
//!
//! The HMAC primitive ([`crate::auth::signed_cookie::SessionSecret`] and
//! [`crate::auth::signed_cookie::sign`]) lives at the crate root and is shared with
//! `tenancy::session`. Each module adds its own payload on top, so the
//! two cookies differ in name and shape while the crypto stays in one
//! place.

use crate::auth::object_permissions;
use crate::orm::audit::AuditSource;
use crate::sql;
use axum::http::request::Parts;
use axum::http::HeaderValue;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use crate::auth::signed_cookie::SessionSecret as AdminSessionSecret;
use crate::auth::signed_cookie::{IdleLimit, PasswordFingerprint, SealedToken};

tokio::task_local! {
    /// Per-request session, set by the `require_session` middleware, so
    /// deep-stack helpers such as the chrome context can read the
    /// current user without every handler passing it down. Tokio clears
    /// it when the scoped future finishes.
    pub(crate) static CURRENT_SESSION: AdminSession;
}

/// The current request's session, if the middleware installed one.
/// `None` outside an admin request, or when the request is
/// unauthenticated.
#[must_use]
pub fn current() -> Option<AdminSession> {
    CURRENT_SESSION.try_with(|s| s.clone()).ok()
}

/// `work` with this request's session in scope, for a task that outlives the
/// request: an `admin_post_*` receiver may ask who wrote.
pub(crate) fn carried(work: sql::AfterCommit) -> sql::AfterCommit {
    match current() {
        Some(session) => Box::pin(CURRENT_SESSION.scope(session, work)),
        None => work,
    }
}

/// The one "acts as superuser" rule for admin writes: a grant not scoped
/// to codenames and, when signed in, a superuser session.
pub(crate) fn acting_superuser(grant: &super::access::AdminGrant) -> bool {
    !grant.is_scoped() && current().is_none_or(|s| s.is_superuser)
}

/// Whether a superuser-only page of the admin lets this request write: a live
/// superuser, whatever the session still says, or an admin mounted without
/// auth, which has no session to judge.
pub(crate) fn superuser_or_open(parts: &Parts) -> bool {
    from_extensions(&parts.extensions).is_none() || object_permissions::is_superuser(parts)
}

/// The request's session: the extension, else the task-local. A
/// handler that reads only one of them misses the other mount path.
#[must_use]
pub fn from_extensions(extensions: &axum::http::Extensions) -> Option<AdminSession> {
    extensions.get::<AdminSession>().cloned().or_else(current)
}

/// Scope the task-local to the request's [`from_extensions`] session, so a
/// custom gate that sets only the extension is seen by every reader.
pub(crate) async fn scope_request_session(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    match from_extensions(req.extensions()) {
        Some(s) => CURRENT_SESSION.scope(s, next.run(req)).await,
        None => next.run(req).await,
    }
}

tokio::task_local! {
    /// Per-request CSRF token, set by `csrf_context`.
    ///
    /// Same reasoning as `CURRENT_SESSION`: `chrome_context` builds the
    /// variables for every admin template and is called from many
    /// render sites. A task-local avoids threading one request-scoped
    /// value through all of them.
    pub(crate) static CURRENT_CSRF_TOKEN: String;
}

/// The current request's CSRF token, if the admin middleware installed
/// one.
///
/// `None` outside an admin request, so `chrome_context` treats a
/// missing token as normal: hand-rendered pages and tests run with no
/// request in scope. This does not weaken enforcement. `CsrfLayer`
/// still rejects an unsafe request whatever the template rendered.
#[must_use]
pub fn current_csrf_token() -> Option<String> {
    CURRENT_CSRF_TOKEN.try_with(Clone::clone).ok()
}

/// Session lifetime: 8 hours, so an operator signs in once a workday.
pub(crate) const DEFAULT_TTL_SECS: i64 = 8 * 60 * 60;

/// Cookie name the admin session is stored under. Distinct from any
/// `tenancy` cookies so the two layers can coexist on one host.
pub(crate) const SESSION_COOKIE: &str = "rustango_admin_session";

/// The session the login middleware puts in the request extensions on
/// every authenticated request. Use it as an extractor in an admin
/// handler to see who is signed in.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AdminSession {
    /// Primary key of the [`AdminUser`](super::user::AdminUser) row, or of
    /// the tenant user in the tenant admin. `None` while an operator
    /// impersonates: no user row is signed in then.
    #[serde(with = "user_id_wire")]
    pub user_id: Option<i64>,
    /// Username, cached on the cookie so the chrome can render
    /// "Signed in as …" without a query per request.
    pub username: String,
    /// The user's `is_superuser` flag at login time, cached on the
    /// cookie so the chrome's visibility check needs no query.
    pub is_superuser: bool,
    /// `Some(operator id)` when an operator is impersonating a tenant;
    /// then `user_id` is `None` and `username` empty.
    #[serde(default)]
    pub impersonated_by: Option<i64>,
}

/// `user_id` keeps its stored form: `0` stands for "no user", as before.
mod user_id_wire {
    use serde::{Deserialize, Deserializer, Serializer};

    #[allow(clippy::ref_option)]
    pub(super) fn serialize<S: Serializer>(id: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i64(id.unwrap_or(0))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        Ok(Some(i64::deserialize(d)?).filter(|&id| id != 0))
    }
}

with_setters!(AdminSession {
    with_user_id => user_id: Option<i64>,
    with_username => username: String,
    with_is_superuser => is_superuser: bool,
    with_impersonated_by => impersonated_by: Option<i64>,
});

impl AdminSession {
    /// A signed-in user's session.
    #[must_use]
    pub fn new(user_id: i64, username: impl Into<String>, is_superuser: bool) -> Self {
        Self {
            user_id: Some(user_id),
            username: username.into(),
            is_superuser,
            impersonated_by: None,
        }
    }

    /// An operator impersonating a tenant, as superuser.
    #[must_use]
    pub fn impersonation(operator_id: i64) -> Self {
        Self {
            user_id: None,
            username: String::new(),
            is_superuser: true,
            impersonated_by: Some(operator_id),
        }
    }

    /// Who authored a write, by id only: a username could pose as an
    /// operator. `as_token()` gives `user:<id>` or `operator:<id>:impersonating`.
    #[must_use]
    pub fn actor(&self) -> AuditSource {
        match (self.impersonated_by, self.user_id) {
            (Some(id), _) => AuditSource::Custom(format!("operator:{id}:impersonating")),
            (None, id) => AuditSource::User {
                id: id.map(|id| id.to_string()).unwrap_or_default(),
            },
        }
    }
}

/// Wire payload: signed, then base64-encoded. Wraps [`AdminSession`]
/// with an `exp` timestamp so an expired cookie fails closed.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Serialize, Deserialize)]
struct CookiePayload {
    user_id: i64,
    username: String,
    is_superuser: bool,
    /// Unix timestamp the session expires at.
    exp: i64,
    /// Fingerprint of the user's `password_hash` at login. The gate
    /// recomputes it from the current hash on every request, so a
    /// password change or reset invalidates every cookie minted before
    /// it. `#[serde(default)]` lets older cookies decode: they carry
    /// `""`, which never matches, so they need one fresh login.
    #[serde(default)]
    auth_hash: PasswordFingerprint,
    /// Issued-at, Unix seconds; checked against `sessions_revoked_at`.
    /// `0` for older cookies.
    #[serde(default)]
    iat: i64,
    /// Last activity, Unix seconds, under [`Builder::idle_timeout`](super::Builder::idle_timeout).
    /// Absent without one and in older cookies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seen: Option<i64>,
}

/// The user a fresh admin cookie signs in: a real row, never an impersonation.
pub(crate) struct CookieUser {
    pub(crate) id: i64,
    pub(crate) username: String,
    pub(crate) is_superuser: bool,
}

impl CookieUser {
    pub(crate) fn new(id: i64, username: impl Into<String>, is_superuser: bool) -> Self {
        Self {
            id,
            username: username.into(),
            is_superuser,
        }
    }
}

/// What the gate checks a cookie against the user's live row with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CookieAuth {
    /// The signed-in user's id.
    pub(crate) user_id: i64,
    /// Fingerprint of the password hash at login.
    pub(crate) auth_hash: PasswordFingerprint,
    /// Issued-at, Unix seconds.
    pub(crate) iat: i64,
    /// Expiry, Unix seconds: a re-minted cookie keeps it.
    pub(crate) exp: i64,
    /// Last activity, Unix seconds, when the cookie says.
    pub(crate) seen: Option<i64>,
}

impl crate::auth::signed_cookie::Expiring for CookiePayload {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

/// Seal tag of the admin session cookie, apart from every other token kind.
const ADMIN_SESSION_TAG: &[u8] = b"rustango-admin-session-v1";

/// Sign a fresh session and return the cookie value to set. Lasts 8
/// hours. `auth_hash` is the fingerprint of the user's current
/// `password_hash`; `sessions_revoked_at` is the user's logout cut-off.
#[must_use]
pub(crate) fn encode(
    secret: &AdminSessionSecret,
    session: CookieUser,
    auth_hash: &PasswordFingerprint,
    sessions_revoked_at: Option<DateTime<Utc>>,
    idle: Option<IdleLimit>,
) -> String {
    encode_for(
        secret,
        session,
        auth_hash,
        sessions_revoked_at,
        DEFAULT_TTL_SECS,
        idle,
    )
}

/// [`encode`] for a cookie expiring at `exp` (Unix seconds), at most 8 hours out.
pub(crate) fn encode_until(
    secret: &AdminSessionSecret,
    session: CookieUser,
    auth_hash: &PasswordFingerprint,
    sessions_revoked_at: Option<DateTime<Utc>>,
    exp: i64,
    idle: Option<IdleLimit>,
) -> String {
    let left = (exp - Utc::now().timestamp()).clamp(1, DEFAULT_TTL_SECS);
    encode_for(secret, session, auth_hash, sessions_revoked_at, left, idle)
}

/// [`encode`] with a lifetime of `ttl_secs`.
pub(crate) fn encode_for(
    secret: &AdminSessionSecret,
    session: CookieUser,
    auth_hash: &PasswordFingerprint,
    sessions_revoked_at: Option<DateTime<Utc>>,
    ttl_secs: i64,
    idle: Option<IdleLimit>,
) -> String {
    let payload = CookiePayload {
        user_id: session.id,
        username: session.username,
        is_superuser: session.is_superuser,
        exp: Utc::now().timestamp() + ttl_secs,
        auth_hash: auth_hash.clone(),
        iat: crate::auth::signed_cookie::issued_at(sessions_revoked_at),
        seen: IdleLimit::stamp(idle),
    };
    seal(secret, &payload)
}

fn seal(secret: &AdminSessionSecret, payload: &CookiePayload) -> String {
    SealedToken::seal(secret.key(), ADMIN_SESSION_TAG, payload)
}

fn open(secret: &AdminSessionSecret, value: &str) -> Option<CookiePayload> {
    SealedToken::open(secret.key(), ADMIN_SESSION_TAG, value).ok()
}

/// The cookie `value` with activity now. Its sign-in time, expiry and
/// password binding stay, so it lives no longer and a logout still ends it.
pub(crate) fn touched(secret: &AdminSessionSecret, value: &str, idle: IdleLimit) -> Option<String> {
    let mut payload = open(secret, value)?;
    payload.seen = IdleLimit::stamp(Some(idle));
    Some(seal(secret, &payload))
}

/// The `Set-Cookie` of the session cookie `value`; an empty one deletes it.
pub(crate) fn set_cookie(value: &str, secure: bool) -> Option<HeaderValue> {
    let gone = if value.is_empty() { "; Max-Age=0" } else { "" };
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={value}; Path=/; HttpOnly; SameSite=Lax{gone}{secure}"
    ))
    .ok()
}

/// Verify and decode a cookie value. Returns `Some` only when the
/// signature is valid **and** the payload has not expired. Every other
/// case, such as a malformed or tampered cookie, returns `None`, and the
/// caller must treat the request as unauthenticated. The [`CookieAuth`]
/// lets the gate drop sessions from before a password change or logout.
#[must_use]
pub(crate) fn decode_full(
    secret: &AdminSessionSecret,
    value: &str,
) -> Option<(AdminSession, CookieAuth)> {
    let payload = open(secret, value)?;
    Some((
        AdminSession::new(payload.user_id, payload.username, payload.is_superuser),
        CookieAuth {
            user_id: payload.user_id,
            auth_hash: payload.auth_hash,
            iat: payload.iat,
            exp: payload.exp,
            seen: payload.seen,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(user_id: i64, username: &str, is_superuser: bool) -> AdminSession {
        AdminSession::new(user_id, username, is_superuser)
    }

    fn user(user_id: i64, username: &str, is_superuser: bool) -> CookieUser {
        CookieUser::new(user_id, username, is_superuser)
    }

    /// Both halves of the rule: the grant and the session.
    #[tokio::test]
    async fn acting_superuser_needs_an_unscoped_grant_and_a_superuser_session() {
        use super::super::access::AdminGrant;
        assert!(
            acting_superuser(&AdminGrant::Ungated),
            "no login is full access"
        );
        assert!(!acting_superuser(&AdminGrant::none()));
        let under = |su: bool, grant: AdminGrant| {
            CURRENT_SESSION.scope(session(1, "u", su), async move { acting_superuser(&grant) })
        };
        assert!(under(true, AdminGrant::Full).await);
        assert!(
            !under(false, AdminGrant::Full).await,
            "a non-superuser session"
        );
        assert!(
            !under(true, AdminGrant::none()).await,
            "a scoped grant wins"
        );
    }

    /// A session made before the user lost the flag is judged by today's grant.
    #[test]
    fn a_stale_superuser_session_does_not_open_superuser_pages() {
        use super::super::access::{AdminGrant, AdminRequest};
        let parts = |s: Option<AdminSession>, grant: AdminGrant| {
            let (mut parts, ()) = axum::http::Request::new(()).into_parts();
            if let Some(s) = s {
                parts.extensions.insert(s);
            }
            parts.extensions.insert(AdminRequest::TenantUsers);
            parts.extensions.insert(grant);
            parts
        };
        let su = |is| Some(session(1, "u", is));
        assert!(superuser_or_open(&parts(None, AdminGrant::Ungated)));
        assert!(superuser_or_open(&parts(su(true), AdminGrant::Full)));
        assert!(!superuser_or_open(&parts(su(true), AdminGrant::none())));
        assert!(!superuser_or_open(&parts(su(false), AdminGrant::Full)));
    }

    #[test]
    fn round_trip_recovers_session_fields_and_auth_hash() {
        let secret = AdminSessionSecret::from_bytes(vec![42u8; 32]);
        let fp = PasswordFingerprint::of(&secret, "$argon2id$fake-hash");
        let cookie = encode(&secret, user(7, "alice", true), &fp, None, None);
        let (s, auth) = decode_full(&secret, &cookie).expect("valid cookie verifies");
        assert_eq!(s.user_id, Some(7));
        assert_eq!(auth.user_id, 7);
        assert!(s.is_superuser);
        assert_eq!(auth.auth_hash, fp);
        assert!(auth.iat > 0);
    }

    /// A re-minted cookie keeps a short SSO expiry and never outlives 8 hours.
    #[test]
    fn a_reminted_cookie_keeps_its_expiry() {
        let secret = AdminSessionSecret::from_bytes(vec![42u8; 32]);
        let fp = PasswordFingerprint::of(&secret, "$argon2id$fake-hash");
        let short = encode_for(&secret, user(7, "alice", true), &fp, None, 600, None);
        let exp = decode_full(&secret, &short).unwrap().1.exp;
        let again = encode_until(&secret, user(7, "alice", true), &fp, None, exp, None);
        assert!((decode_full(&secret, &again).unwrap().1.exp - exp).abs() <= 1);
        let far = Utc::now().timestamp() + 10 * DEFAULT_TTL_SECS;
        let capped = encode_until(&secret, user(7, "alice", true), &fp, None, far, None);
        let left = decode_full(&secret, &capped).unwrap().1.exp - Utc::now().timestamp();
        assert!(left <= DEFAULT_TTL_SECS);
    }

    #[test]
    fn auth_hash_changes_with_password_hash() {
        // The fingerprint changes with the password hash, so the
        // gate's compare invalidates old cookies.
        let secret = AdminSessionSecret::from_bytes(vec![9u8; 32]);
        let before = PasswordFingerprint::of(&secret, "$argon2id$old");
        let after = PasswordFingerprint::of(&secret, "$argon2id$new");
        assert_ne!(before, after);
    }

    /// An impersonation carries no user id, not a 0 that could name a row;
    /// the stored form still writes and reads that 0.
    #[test]
    fn an_impersonation_has_no_user_id() {
        let s = AdminSession::impersonation(9);
        assert_eq!(s.user_id, None);
        assert_eq!(s.impersonated_by, Some(9));
        assert_eq!(session(7, "alice", false).user_id, Some(7));
        let stored = serde_json::to_value(&s).unwrap();
        assert_eq!(stored["user_id"], 0);
        let mut null = stored.clone();
        null["user_id"] = serde_json::Value::Null;
        let back: AdminSession = serde_json::from_value(stored).unwrap();
        assert_eq!(back.user_id, None);
        assert!(
            serde_json::from_value::<AdminSession>(null).is_err(),
            "the stored form is an i64"
        );
    }

    #[test]
    fn tampered_signature_rejected() {
        let secret = AdminSessionSecret::from_bytes(vec![1u8; 32]);
        let cookie = encode(
            &secret,
            user(1, "bob", false),
            &PasswordFingerprint::default(),
            None,
            None,
        );
        let (body, _sig) = cookie.split_once('.').unwrap();
        let bad = format!("{body}.AAAA");
        assert!(decode_full(&secret, &bad).is_none());
    }

    #[test]
    fn wrong_secret_rejected() {
        let secret_a = AdminSessionSecret::from_bytes(vec![1u8; 32]);
        let secret_b = AdminSessionSecret::from_bytes(vec![2u8; 32]);
        let cookie = encode(
            &secret_a,
            user(1, "bob", false),
            &PasswordFingerprint::default(),
            None,
            None,
        );
        assert!(decode_full(&secret_b, &cookie).is_none());
    }

    /// A renewal moves only the last activity; a cookie from before the
    /// limit reads as before.
    #[test]
    fn a_renewed_cookie_differs_only_in_its_last_activity() {
        let secret = AdminSessionSecret::from_bytes(vec![7u8; 32]);
        let fp = PasswordFingerprint::of(&secret, "hash");
        let limit = IdleLimit::new(Some(std::time::Duration::from_secs(60))).unwrap();
        let old = encode_for(&secret, user(7, "alice", true), &fp, None, 600, None);
        let (_, before) = decode_full(&secret, &old).expect("decodes");
        assert_eq!(before.seen, None);
        let renewed = touched(&secret, &old, limit).expect("renewed");
        let (session, after) = decode_full(&secret, &renewed).expect("decodes");
        assert_eq!(
            (session.username.as_str(), session.is_superuser),
            ("alice", true)
        );
        assert!(after.seen.is_some());
        assert_eq!(
            CookieAuth {
                seen: None,
                ..after
            },
            before
        );
        assert_eq!(touched(&secret, "junk", limit), None);
    }

    #[test]
    fn the_session_cookie_header_sets_and_deletes() {
        let text = |v: &str, s| set_cookie(v, s).unwrap().to_str().unwrap().to_owned();
        assert_eq!(
            text("v", true),
            "rustango_admin_session=v; Path=/; HttpOnly; SameSite=Lax; Secure"
        );
        assert_eq!(
            text("", false),
            "rustango_admin_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
        );
        assert!(set_cookie("a\nb", false).is_none());
    }
}
