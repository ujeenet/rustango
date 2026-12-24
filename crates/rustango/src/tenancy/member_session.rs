//! The session of a tenant's own user (`rustango_users`) on the app's pages:
//! its cookie, the [`CurrentMember`] extractor and logout.
//!
//! The cookie is bound to the tenant and signed in its own domain, so it never
//! passes as an admin or tenant console cookie, nor they as it.

use std::convert::Infallible;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use serde::{Deserialize, Serialize};

use crate::auth::signed_cookie::{secure_cookies, PasswordFingerprint, SessionSecret};
use crate::auth::User;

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

/// `"; Secure"`, empty on a named development tier so local-HTTP SSO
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
/// with `; Secure` as [`secure_cookies`] says. Changing the user's password
/// ends the session. On a path-prefix tenant use [`mint_cookie_for`].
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

/// [`mint_cookie`] for a sign-in page of your own on any tenant: the cookie's
/// path is `org`'s path prefix when `request_path` (the full path, e.g.
/// `OriginalUri`) is under it, so tenants on one host keep their own sign-ins.
/// [`logout_at`] clears it.
///
/// # Errors
/// [`crate::sql::UnsavedRow`] if `user` or `org` was never saved.
pub fn mint_cookie_for(
    secret: &SessionSecret,
    user: &User,
    org: &crate::core::tenant::Org,
    request_path: &str,
    ttl: i64,
) -> Result<String, crate::sql::UnsavedRow> {
    let tenant = crate::core::tenant::TenantSlug::new(org.id.require()?, org.slug.as_str());
    let path = super::routes::cookie_path(org, request_path);
    mint_cookie_at(secret, user, &tenant, ttl, path)
}

/// [`mint_cookie`] scoped to `path`, a path-prefix tenant's prefix (#2098).
pub(super) fn mint_cookie_at(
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
pub(super) fn clear_cookie_at(path: &str) -> String {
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

/// [`logout`] for a cookie of [`mint_cookie_for`] or of the SSO pages: it clears
/// `org`'s path prefix when `request_path` (the full path, e.g. `OriginalUri`) is
/// under it. A cookie of [`mint_cookie`] is on `/`, which only [`logout`] clears.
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
    let path = super::routes::cookie_path(org, request_path);
    Ok(clear_cookie_at(path))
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
pub(super) fn extract_cookie(parts: &Parts, name: &str) -> Option<String> {
    crate::http::cookies::cookie_from_headers(&parts.headers, name).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;
    use crate::tenancy::session::SessionError;
    use crate::tenancy::tenant_console;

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
}
