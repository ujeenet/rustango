//! URL-token handoff for operator-as-superuser impersonation.
//!
//! The operator console and the tenant admin sit on different origins,
//! so the console cannot set a cookie the tenant admin will read. A
//! `Domain=.<apex>` cookie works on real DNS but not on `localhost`,
//! which Chromium treats as a public-suffix TLD. A token in the URL
//! works everywhere.
//!
//! ## The flow
//!
//! 1. The console mints a short-lived token, signed with HMAC-SHA256
//!    over the tenant session secret, holding `op_id`, `slug`, `exp`
//!    and a single-use `jti`.
//! 2. It redirects to
//!    `<scheme>://<sub>.<apex>:<port><handoff_url>?token=<signed>`,
//!    setting no cookie of its own.
//! 3. The tenant admin checks the signature, the expiry, the slug and
//!    that the `jti` is unused. It then sets the usual
//!    `rustango_tenant_session` cookie host-scoped, with no `Domain=`,
//!    and redirects to the admin index.
//!
//! ## Security
//!
//! The signature stops tampering. The signed `slug` is checked against
//! the resolved tenant, so a token cannot be replayed on another
//! tenant. The `jti` goes into [`JtiBlacklist`] on redemption, so a
//! second use gives [`HandoffError::AlreadyUsed`]. The token lives 60
//! seconds; the cookie it produces keeps the normal impersonation TTL.
//!
//! The token does land in browser history. Single use and the short
//! TTL bound that, and the handoff response sends
//! `Referrer-Policy: no-referrer` so it does not leak through
//! `Referer`.
//!
//! The tenant admin backs [`JtiBlacklist`] with a
//! [`DbJtiStore`](crate::tenancy::DbJtiStore) on the registry, so a
//! redeemed token is refused on every replica. Ended impersonations are
//! kept there too.

use std::sync::Arc;

use base64::Engine;
use serde::{Deserialize, Serialize};

use super::session::SessionError;
pub use super::session::{PasswordFingerprint, SessionSecret};

/// Signature domain of this token kind: it never verifies as another kind.
const HANDOFF_DOMAIN_TAG: &[u8] = b"rustango-impersonation-handoff-v1";

/// Signature domain of an SSO app code ([`super::sso_handoff`]).
#[cfg(feature = "sso")]
pub(crate) const APP_CODE_TAG: &[u8] = b"rustango-sso-app-code-v1";

/// Signature domain of a tenant's start of a central sign-in ([`super::sso_central`]).
#[cfg(feature = "sso")]
pub(crate) const START_TAG: &[u8] = b"rustango-sso-central-start-v1";

/// Signature domain of the central host's flow cookie.
#[cfg(feature = "sso")]
pub(crate) const CENTRAL_FLOW_TAG: &[u8] = b"rustango-sso-central-flow-v1";

/// Signature domain of the central host's hand-back to the tenant.
#[cfg(feature = "sso")]
pub(crate) const FINISH_TAG: &[u8] = b"rustango-sso-handoff-v1";

/// Token lifetime, 60 seconds. Click, redirect, redeem: nothing real
/// takes longer, and a wider window only helps an attacker.
pub const HANDOFF_TTL_SECS: i64 = 60;

/// Errors decoding or validating a handoff token.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum HandoffError {
    /// Token shape is wrong (no `.` separator, bad base64, bad JSON).
    #[error("handoff token malformed")]
    Malformed,
    /// HMAC signature didn't verify.
    #[error("handoff token signature invalid")]
    BadSignature,
    /// `exp` is in the past.
    #[error("handoff token expired")]
    Expired,
    /// The `slug` field doesn't match the resolved tenant slug.
    #[error("handoff token bound to a different tenant")]
    WrongTenant,
    /// The `jti` has already been redeemed.
    #[error("handoff token already used")]
    AlreadyUsed,
    /// The JTI store, or the database a redeem reads, failed. Answer 503.
    #[error("handoff token store unavailable")]
    StoreUnavailable,
    /// Redeemed from another browser than the one it was issued to.
    #[error("handoff token bound to another browser")]
    WrongBrowser,
    /// Redeemed for another sign-in page than the one it was issued on.
    #[error("handoff token issued for another sign-in page")]
    WrongPage,
    /// The provider is no longer offered on the page.
    #[error("handoff token's provider is no longer offered")]
    ProviderGone,
    /// The user is gone, inactive, or signed out everywhere since.
    #[error("handoff token's user can no longer sign in")]
    UserGone,
    /// The redirect target is not a local path under the tenant.
    #[error("handoff redirect target is not a local path")]
    UnsafePath,
    /// Cookies are not `Secure` outside the dev tier.
    #[error("handoff needs Secure cookies outside the dev tier")]
    InsecureCookies,
}

impl From<SessionError> for HandoffError {
    fn from(e: SessionError) -> Self {
        match e {
            SessionError::Malformed => Self::Malformed,
            SessionError::BadSignature => Self::BadSignature,
            SessionError::Expired => Self::Expired,
            SessionError::WrongTenant => Self::WrongTenant,
        }
    }
}

/// Signed payload carried in the `?token=` query parameter.
///
/// The field names are short so the token fits comfortably in a
/// `Location` header: about 150 bytes encoded.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct HandoffPayload {
    /// Operator id from `rustango_operators`. Ends up in the
    /// impersonation cookie's `imp` field.
    pub op: i64,
    /// Tenant slug this token was minted for. Checked against the
    /// resolved org, so a leaked URL cannot be used on another tenant.
    pub slug: String,
    /// Org id this token was minted for; checked with the slug. Required:
    /// a token without it fails to parse rather than reading as org 0.
    pub org: i64,
    /// Expiry as Unix seconds.
    pub exp: i64,
    /// Single-use id: 16 random bytes, base64url. Recorded in
    /// [`JtiBlacklist`] on redemption; a second use gives
    /// [`HandoffError::AlreadyUsed`].
    pub jti: String,
    /// The operator's [`PasswordFingerprint`]. Copied into the
    /// impersonation cookie, so an operator password change ends it.
    pub pwf: PasswordFingerprint,
    /// Issued-at, Unix seconds; the impersonation session inherits it (#1855).
    #[serde(default)]
    pub iat: i64,
}

with_setters!(HandoffPayload {
    with_op => op: i64,
    with_slug => slug: String,
    with_org => org: i64,
    with_exp => exp: i64,
    with_jti => jti: String,
    with_pwf => pwf: PasswordFingerprint,
    with_iat => iat: i64,
});

impl HandoffPayload {
    /// Build a fresh payload with a random `jti` and `exp = now + ttl`.
    /// `pwf` is the fingerprint of the operator's current hash.
    #[must_use]
    pub fn new(
        op_id: i64,
        tenant: &crate::core::tenant::TenantSlug,
        ttl_secs: i64,
        pwf: PasswordFingerprint,
    ) -> Self {
        let now = chrono::Utc::now().timestamp();
        let jti = random_id::<16>();
        Self {
            op: op_id,
            slug: tenant.slug.clone(),
            org: tenant.org_id,
            exp: now + ttl_secs,
            jti,
            pwf,
            iat: now,
        }
    }
}

/// `N` random bytes from the OS CSPRNG, base64url. A guessable id would let
/// someone who saw one handoff URL predict the next and slip past the
/// single-use check.
pub(crate) fn random_id<const N: usize>() -> String {
    use rand::{rngs::OsRng, RngCore};
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes[..]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

impl crate::auth::signed_cookie::Expiring for HandoffPayload {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

/// Sign and encode a payload as `<b64(json)>.<b64(hmac)>`. It shares the
/// tenant session key but not its tag, so neither verifies as the other.
#[must_use]
pub fn mint(secret: &SessionSecret, payload: &HandoffPayload) -> String {
    crate::auth::signed_cookie::SealedToken::seal(secret.key(), HANDOFF_DOMAIN_TAG, payload)
}

/// Verify a handoff token, decode it, and check it is bound to
/// `tenant` (slug and org id).
///
/// It does not check the `jti`. The caller does that, so it can
/// `mark_used` in the same step that mints the cookie.
///
/// # Errors
/// See [`HandoffError`].
pub fn decode(
    secret: &SessionSecret,
    tenant: &crate::core::tenant::TenantSlug,
    value: &str,
) -> Result<HandoffPayload, HandoffError> {
    let payload: HandoffPayload =
        crate::auth::signed_cookie::SealedToken::open(secret.key(), HANDOFF_DOMAIN_TAG, value)
            .map_err(SessionError::from)?;
    if !tenant.binds(&payload.slug, payload.org) {
        return Err(HandoffError::WrongTenant);
    }
    Ok(payload)
}

/// Tracks which handoff tokens have been redeemed.
///
/// Storage comes from [`crate::auth::jti_store::JtiStore`]; the tenant admin
/// uses a [`DbJtiStore`](crate::tenancy::DbJtiStore) on the registry.
pub struct JtiBlacklist {
    store: Arc<dyn crate::auth::jti_store::JtiStore>,
}

impl JtiBlacklist {
    #[cfg(test)]
    fn new() -> Self {
        Self {
            store: Arc::new(crate::auth::jti_store::InMemoryJtiStore::new()),
        }
    }

    /// Back the blacklist with `store`, shared by every replica.
    #[must_use]
    pub fn with_store(store: Arc<dyn crate::auth::jti_store::JtiStore>) -> Self {
        Self { store }
    }

    /// `true` if the jti was already marked used, or the store failed.
    pub async fn is_used(&self, jti: &str) -> bool {
        crate::auth::jti_store::or_closed(self.store.is_used(jti).await, true)
    }

    /// Check and record in one step. Gives `Err(AlreadyUsed)` if the
    /// jti is already there, otherwise stores `(jti, exp)`. The store
    /// prunes expired entries.
    ///
    /// # Errors
    /// [`HandoffError::AlreadyUsed`] when the jti was already redeemed,
    /// [`HandoffError::StoreUnavailable`] when the store failed.
    pub async fn mark_used(&self, jti: &str, exp: i64) -> Result<(), HandoffError> {
        match self.store.mark_used(jti, exp).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(HandoffError::AlreadyUsed),
            Err(e) => {
                tracing::error!(target: "rustango::tenancy", error = %e, "handoff jti store failed");
                Err(HandoffError::StoreUnavailable)
            }
        }
    }

    /// Revoke the impersonation session `sid` until its cookie's `exp`.
    /// `false` when the store recorded nothing, so the session still works.
    #[must_use]
    pub async fn end_session(&self, sid: &str, exp: i64) -> bool {
        let key = Self::ended_key(sid);
        // `false` from `mark_used` is "already ended": it must read back.
        match self.store.mark_used(&key, exp).await {
            Ok(true) => true,
            Ok(false) => crate::auth::jti_store::or_closed(self.store.is_used(&key).await, false),
            Err(e) => {
                tracing::error!(target: "rustango::tenancy", error = %e, "impersonation revoke failed");
                false
            }
        }
    }

    /// `true` once [`Self::end_session`] revoked `sid`.
    ///
    /// # Errors
    /// The store failed: refuse the request, answer `503`, and keep the
    /// cookie. It says nothing about the session.
    pub async fn session_ended(
        &self,
        sid: &str,
    ) -> Result<bool, crate::auth::jti_store::JtiStoreError> {
        self.store.is_used(&Self::ended_key(sid)).await
    }

    /// The `:` keeps it apart from a handoff jti, which is base64url.
    fn ended_key(sid: &str) -> String {
        format!("ended:{sid}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SessionSecret {
        SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec())
    }

    fn acme() -> crate::core::tenant::TenantSlug {
        crate::core::tenant::TenantSlug::new(1, "acme")
    }

    /// A tenant that reuses a purged tenant's slug refuses its handoff tokens.
    #[test]
    fn rejects_token_minted_for_a_purged_tenant_with_the_slug() {
        let secret = key();
        let token = mint(&secret, &payload(60));
        let heir = crate::core::tenant::TenantSlug::new(2, "acme");
        assert_eq!(
            decode(&secret, &heir, &token).unwrap_err(),
            HandoffError::WrongTenant,
        );
    }

    /// A token with no `org` fails to parse, so it cannot pass for org 0.
    #[test]
    fn rejects_token_without_an_org() {
        let secret = key();
        let mut json = serde_json::to_value(payload(60)).unwrap();
        json.as_object_mut().unwrap().remove("org");
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&json).unwrap());
        let sig =
            crate::auth::signed_cookie::sign_tagged(&secret, HANDOFF_DOMAIN_TAG, b64.as_bytes());
        let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
        let zero = crate::core::tenant::TenantSlug::new(0, "acme");
        assert_eq!(
            decode(&secret, &zero, &format!("{b64}.{sig_b64}")).unwrap_err(),
            HandoffError::Malformed,
        );
    }

    /// A store that records nothing.
    struct Broken;

    impl crate::auth::jti_store::JtiStore for Broken {
        fn is_used<'a>(
            &'a self,
            _: &'a str,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async { Err(crate::auth::jti_store::JtiStoreError::new("down")) })
        }
        fn mark_used<'a>(
            &'a self,
            _: &'a str,
            _: i64,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async { Err(crate::auth::jti_store::JtiStoreError::new("down")) })
        }
    }

    /// Ending a session reports a store that did not record it, and a
    /// second end of the same session is still a success.
    #[tokio::test]
    async fn end_session_reports_a_failed_revoke() {
        let exp = chrono::Utc::now().timestamp() + 60;
        let broken = JtiBlacklist::with_store(Arc::new(Broken));
        assert!(!broken.end_session("s1", exp).await);
        assert!(
            broken.session_ended("s1").await.is_err(),
            "a failed store is not an ended session"
        );
        assert!(broken.is_used("j").await, "a failed store fails closed");
        assert_eq!(
            broken.mark_used("j", exp).await.unwrap_err(),
            HandoffError::StoreUnavailable
        );
        let ok = JtiBlacklist::new();
        assert!(ok.end_session("s1", exp).await);
        assert!(ok.end_session("s1", exp).await, "already ended counts");
        assert!(ok.session_ended("s1").await.unwrap());
    }

    fn payload(ttl: i64) -> HandoffPayload {
        HandoffPayload::new(7, &acme(), ttl, PasswordFingerprint::of(&key(), "$h"))
    }

    #[test]
    fn round_trip_valid_payload() {
        let secret = key();
        let payload = payload(60);
        let token = mint(&secret, &payload);
        let back = decode(&secret, &acme(), &token).unwrap();
        assert_eq!(back, payload);
    }

    #[test]
    fn rejects_token_minted_for_a_different_tenant() {
        let secret = key();
        let payload = payload(60);
        let token = mint(&secret, &payload);
        assert_eq!(
            decode(
                &secret,
                &crate::core::tenant::TenantSlug::new(2, "globex"),
                &token
            )
            .unwrap_err(),
            HandoffError::WrongTenant,
        );
    }

    #[test]
    fn rejects_tampered_signature() {
        let secret = key();
        let payload = payload(60);
        let token = mint(&secret, &payload);
        // Flip a byte in the middle of the signature, not the last one.
        // The last base64 char of a 32-byte HMAC has only some valid
        // values, so flipping it can give `Malformed` instead of the
        // `BadSignature` this test is about.
        let mut bytes = token.into_bytes();
        let dot = bytes
            .iter()
            .rposition(|&b| b == b'.')
            .expect("token has `payload.sig` shape");
        let mid_sig = dot + 1 + (bytes.len() - dot - 1) / 2;
        bytes[mid_sig] = if bytes[mid_sig] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert_eq!(
            decode(&secret, &acme(), &tampered).unwrap_err(),
            HandoffError::BadSignature,
        );
    }

    #[test]
    fn rejects_token_signed_with_a_different_secret() {
        let s1 = key();
        let s2 = SessionSecret::from_bytes(b"b-other-secret-thirty-two-bytes-x".to_vec());
        let token = mint(&s1, &payload(60));
        assert_eq!(
            decode(&s2, &acme(), &token).unwrap_err(),
            HandoffError::BadSignature,
        );
    }

    #[test]
    fn rejects_expired_token() {
        let secret = key();
        let token = mint(&secret, &payload(-10));
        assert_eq!(
            decode(&secret, &acme(), &token).unwrap_err(),
            HandoffError::Expired,
        );
    }

    #[test]
    fn rejects_malformed_token() {
        let secret = key();
        assert_eq!(
            decode(&secret, &acme(), "not-a-token").unwrap_err(),
            HandoffError::Malformed,
        );
        // A malformed sig segment (non-base64) reports Malformed
        // before any constant-time compare runs.
        assert_eq!(
            decode(&secret, &acme(), "abc.!!!").unwrap_err(),
            HandoffError::Malformed,
        );
    }

    #[test]
    fn jtis_are_unique_across_mints() {
        let p1 = payload(60);
        let p2 = payload(60);
        assert_ne!(p1.jti, p2.jti, "random jti collision is unacceptable");
    }

    #[tokio::test]
    async fn jti_blacklist_first_use_succeeds_second_fails() {
        let bl = JtiBlacklist::new();
        let jti = "abc123";
        let exp = chrono::Utc::now().timestamp() + 60;
        bl.mark_used(jti, exp).await.unwrap();
        assert!(bl.is_used(jti).await);
        assert_eq!(
            bl.mark_used(jti, exp).await.unwrap_err(),
            HandoffError::AlreadyUsed
        );
    }

    #[tokio::test]
    async fn jti_blacklist_with_store_delegates_to_swapped_backend() {
        // v0.47 — proves the multi-instance hook: an Arc<dyn JtiStore>
        // passed via `with_store` is the source of truth, not the
        // default in-memory map. Two JtiBlacklist handles built from
        // the same store share state — that's exactly what a Redis-
        // backed store would give a multi-process deployment.
        use crate::auth::jti_store::{InMemoryJtiStore, JtiStore};
        use std::sync::Arc;
        let shared: Arc<dyn JtiStore> = Arc::new(InMemoryJtiStore::new());
        let bl_a = JtiBlacklist::with_store(Arc::clone(&shared));
        let bl_b = JtiBlacklist::with_store(Arc::clone(&shared));
        let jti = "shared-token";
        let exp = chrono::Utc::now().timestamp() + 60;
        bl_a.mark_used(jti, exp).await.unwrap();
        assert!(
            bl_b.is_used(jti).await,
            "second handle on the shared store must see the mark"
        );
        assert_eq!(
            bl_b.mark_used(jti, exp).await.unwrap_err(),
            HandoffError::AlreadyUsed,
            "single-use guard must hold across handles on the shared store"
        );
    }

    // v0.47 — JTI pruning behaviour moved to the `JtiStore` trait
    // and is covered by `jti_store::tests::expired_entries_are_pruned_on_next_mark`.
    // The duplicate JtiBlacklist-level test reached into `bl.inner`
    // directly which is no longer a field (storage is now an
    // `Arc<dyn JtiStore>`).

    /// `HANDOFF_TTL_SECS` is short by design — long enough for the
    /// browser to redirect, short enough that browser-history leak
    /// is bounded. Pin the value so a future caller can't quietly
    /// bump it to "5 minutes" without thinking about the trade-off.
    #[test]
    fn handoff_ttl_default_is_one_minute() {
        assert_eq!(HANDOFF_TTL_SECS, 60);
    }
}
