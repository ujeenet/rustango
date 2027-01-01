//! Authentication: password hashing and validation, JWT, TOTP, passkeys,
//! API keys, signed cookies, the session store, permissions, login
//! throttling, OAuth2 and SSO.

/// The access rule every generated surface mounts with; see [`access::RouteAccess`].
#[cfg(any(feature = "admin", feature = "template_views"))]
pub mod access;

/// Generic password hash/verify + strength heuristic. See [`passwords::hash`].
#[cfg(feature = "passwords")]
pub mod passwords;

/// Pluggable `PASSWORD_HASHERS` chain with **upgrade-on-login**. The first
/// [`password_hashers::PasswordHasher`] in the list writes new hashes, and
/// every entry verifies its own format. A login that matches an older
/// hasher returns a fresh hash, so you can store the upgrade.
pub mod password_hashers;

/// Pluggable `AUTH_PASSWORD_VALIDATORS` chain — run an ordered list of
/// [`password_validators::PasswordValidator`]s at signup and password
/// change. Built-ins: `MinimumLengthValidator`, `MaximumLengthValidator`,
/// `NumericPasswordValidator`, `UserAttributeSimilarityValidator`,
/// `CommonPasswordValidator`.
pub mod password_validators;

/// Standalone JWT (HS256; RS256 / ES256 with `jwt-asym`) — sign / verify / decode for magic links,
/// microservice tokens, third-party SSO. See [`jwt::encode`] +
/// [`jwt::decode`].
#[cfg(feature = "jwt")]
pub mod jwt;

/// RS256 / ES256 keys and the JWKS cache shared by SSO and `jwt`.
#[cfg(any(feature = "sso", feature = "jwt-asym"))]
pub(crate) mod jwks;

/// A present claim that is no NumericDate.
#[cfg(any(feature = "jwt", feature = "sso"))]
#[derive(Debug)]
pub(crate) struct NotADate;

/// A NumericDate claim, integer or not (RFC 7519 allows a fraction);
/// `round` picks the safe whole second.
#[cfg(any(feature = "jwt", feature = "sso"))]
pub(crate) fn numeric_date(
    claim: Option<&serde_json::Value>,
    round: fn(f64) -> f64,
) -> Result<Option<u64>, NotADate> {
    let Some(v) = claim else {
        return Ok(None);
    };
    if let Some(n) = v.as_u64() {
        return Ok(Some(n));
    }
    match v.as_f64().map(round) {
        // Saturates past u64::MAX, which no clock reaches.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(f) if f >= 0.0 => Ok(Some(f as u64)),
        _ => Err(NotADate),
    }
}

/// Pluggable JTI revocation / single-use store. The JWT routers default
/// to `tenancy::DbJtiStore`; implement [`jti_store::JtiStore`] for another.
pub mod jti_store;

/// TOTP — RFC 6238 time-based one-time passwords for 2FA.
/// See [`totp::generate`] / [`totp::verify`] / [`totp::otpauth_url`].
#[cfg(feature = "totp")]
pub mod totp;

/// Passkey / WebAuthn — credential storage
/// ([`passkey::WebauthnCredential`] plus the store API) and the
/// registration / assertion ceremonies, verified in pure Rust (CBOR +
/// ES256).
#[cfg(feature = "passkey")]
pub mod passkey;

/// AWS-style canonical request signed with SHA-256, replay-bounded
/// by an X-Date tolerance window. See [`hmac_auth::HmacAuthLayer`].
#[cfg(feature = "hmac-auth")]
pub mod hmac_auth;

/// Generic API key generation + verification (argon2id-hashed).
/// See [`api_keys::generate_key`] / [`api_keys::verify_key`].
#[cfg(feature = "api_keys")]
pub mod api_keys;

/// The id of the API key a request proved: [`ApiKeyId`].
#[cfg(any(feature = "tenancy", feature = "hmac-auth"))]
mod api_key_id;
#[cfg(any(feature = "tenancy", feature = "hmac-auth"))]
pub use api_key_id::ApiKeyId;

#[cfg(any(feature = "admin", feature = "tenancy", feature = "mcp"))]
pub(crate) mod basic;

/// The `Authorization: Bearer` credential: [`bearer::token`] reads it the
/// way every built-in token login does.
#[cfg(feature = "_axum")]
pub mod bearer;

/// Access gates — `login_required` middleware and
/// `?next=` round-trip helpers.
#[cfg(feature = "_axum")]
pub mod decorators;

/// Pre-built auth flows — password reset, email verification, magic-link login.
/// See [`flows::PasswordReset`] / [`flows::EmailVerification`].
#[cfg(feature = "auth_flows")]
pub mod flows;

/// Whose grants and what they hold: the one reader every check shares.
#[cfg(feature = "admin")]
pub(crate) mod account_audit;
#[cfg(feature = "admin")]
pub(crate) mod grants;

#[cfg(feature = "tenancy")]
pub mod permissions;

/// Who a request acts as: [`Principal`], [`AuthenticatedUser`], [`CurrentUser`].
#[cfg(feature = "tenancy")]
pub mod principal;

/// Who a request acts for: [`ActingSubject`], set by a [`SubjectResolver`].
#[cfg(feature = "tenancy")]
pub mod subject;

/// The per-tenant [`User`] model.
#[cfg(feature = "tenancy")]
pub mod user;

/// Typed user and agent ids; ungated, so `sessions` names a user without `tenancy`.
pub use crate::core::{AgentId, UserId};

#[cfg(feature = "tenancy")]
pub use principal::{
    AuthenticatedUser, CurrentUser, OptionalPrincipal, Principal, PrincipalKind, Unauthenticated,
};
#[cfg(feature = "tenancy")]
pub use subject::{ActingSubject, SubjectResolver};
#[cfg(feature = "tenancy")]
pub use user::User;

/// Per-row permission hooks and queryset scopes, run by the admin and ViewSets.
#[cfg(feature = "admin")]
pub mod object_permissions;

/// Per-account login lockout — defends against credential stuffing.
/// Cache-backed counter + lock flag. See [`account_lockout::Lockout`].
#[cfg(feature = "cache")]
pub mod account_lockout;

/// `[auth] login_field`: username or email for tenant sign-in.
#[cfg(any(feature = "config", feature = "tenancy"))]
pub mod login_field;

/// Per-IP, per-account and global limits in front of every built-in
/// password login. See [`login_throttle::LoginThrottle`].
#[cfg(feature = "admin")]
pub mod login_throttle;

/// OAuth2 / OIDC social login. Works with plain OAuth2 providers (GitHub,
/// Discord) and OIDC ones (Google, Microsoft, Keycloak) through their
/// `/userinfo` endpoint. Per-tenant config via [`oauth2::OAuth2Registry`];
/// the optional axum router is [`oauth2::router`] (needs `admin`).
#[cfg(feature = "oauth2")]
pub mod oauth2;

/// Signed-cookie session primitives — an HMAC-SHA256 key wrapper and a
/// `sign(secret, msg)` helper, shared by every layer that sets a signed
/// cookie so the crypto lives in one place. See [`signed_cookie::SessionSecret`].
/// `csrf` too: its cookie reads `session::secure_cookies`.
#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
pub mod signed_cookie;

/// Server-side sessions backed by [`crate::cache::Cache`] — opaque cookie
/// ID, server-stored bag of typed values, revocable per-session.
/// See [`session_store::Session`] + [`session_store::SessionStore`].
#[cfg(feature = "sessions")]
pub mod session_store;

#[cfg(feature = "admin")]
pub(crate) mod outer_session;

/// SSO (OpenID Connect / social OAuth) login core, independent of the
/// admin. Holds the shared handshake pieces (`ResolvedSso`,
/// `build_provider`, `verified_email`, …) and the DB-backed
/// [`sso::SsoProvider`] model. The admin, the tenant console and member
/// auth all build on it; the `admin-sso` feature adds the admin login
/// wiring.
#[cfg(feature = "sso")]
pub mod sso;
