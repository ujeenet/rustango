//! Signed-cookie session primitives: the HMAC-SHA256 key wrapper plus
//! the shared sign and verify helpers.
//!
//! This module holds the key and the MAC, never the payload shape.
//! Layers above it, such as `tenancy::session` and `admin::session`,
//! define their own payload struct and call [`sign`]. Several layers
//! can then share one key, as long as each uses its own cookie name
//! and payload so it cannot decode another layer's cookie.
//!
//! It sits at the crate root with no feature gate, so `admin` gets the
//! same primitives when `tenancy` is off.
//!
//! [`sign`]: crate::auth::signed_cookie::sign

#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::core::Model;
#[cfg(all(
    any(feature = "admin-sso", feature = "tenancy"),
    feature = "tenancy",
    feature = "totp"
))]
use crate::crypto::aead;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::query::QuerySet;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::sql;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::sql::{ExecError, Pool};
use base64::Engine;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use chrono::DateTime;
use hmac::{Hmac, Mac};
use std::env;
use std::path::Path;
use std::sync::{Once, OnceLock};

#[cfg(any(feature = "csrf", feature = "passkey", feature = "oauth2"))]
pub use crate::crypto::sealed::{Expiring, SealError, SealedToken};
use crate::private_file::load_or_create_key_file;
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;

/// Why `RUSTANGO_SESSION_SECRET` could not be used as a signing key.
/// Production boot paths return this instead of quietly falling back
/// to a random key.
#[derive(Debug)]
#[non_exhaustive]
pub enum SessionSecretError {
    /// The env var is not set. Only the strict
    /// [`SessionSecret::require_from_env`] reports this; the other
    /// loaders generate a random key instead.
    Missing,
    /// The value is not valid base64.
    BadBase64 { cause: String },
    /// It decoded, but to fewer than 32 bytes.
    TooShort { actual: usize },
}

impl core::fmt::Display for SessionSecretError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Missing => write!(
                f,
                "RUSTANGO_SESSION_SECRET is not set \
                 (generate one with: openssl rand -base64 32)"
            ),
            Self::BadBase64 { cause } => write!(
                f,
                "RUSTANGO_SESSION_SECRET is not valid base64: {cause} \
                 (generate one with: openssl rand -base64 32)"
            ),
            Self::TooShort { actual } => write!(
                f,
                "RUSTANGO_SESSION_SECRET decoded to {actual} bytes; need at least 32 \
                 (generate one with: openssl rand -base64 32)"
            ),
        }
    }
}

impl std::error::Error for SessionSecretError {}

/// The env var that holds the base64 session signing key.
pub(crate) const SESSION_SECRET_ENV: &str = "RUSTANGO_SESSION_SECRET";

/// The dev key file for tenant sessions; API keys are MACed with it too,
/// so the CLI that mints one and the server that checks it agree.
#[cfg(feature = "tenancy")]
pub(crate) const TENANT_SESSION_KEY_PATH: &str = "./var/.rustango_tenant_session.key";

/// The dev key file for operator console sessions.
#[cfg(feature = "tenancy")]
pub(crate) const OPERATOR_SESSION_KEY_PATH: &str = "./var/.rustango_operator_session.key";

/// Server-held signing key. It wraps the bytes so they cannot be
/// printed by accident. It is `Clone` so several cookie layers can
/// share one key, each with its own cookie name and payload.
#[derive(Clone)]
pub struct SessionSecret(Vec<u8>);

impl SessionSecret {
    /// Read the secret from `RUSTANGO_SESSION_SECRET`, which must be
    /// base64 for at least 32 bytes. If the var is unset, generate a
    /// random key and warn; sessions then end on every restart.
    ///
    /// If the var is set but unusable, also print to stderr, so a
    /// mistyped secret is visible at boot and not only in the logs.
    #[must_use]
    pub fn from_env_or_random() -> Self {
        if let Ok(raw) = env::var(SESSION_SECRET_ENV) {
            // One definition of "valid secret", shared with build_jwt
            // and `check --deploy`.
            match Self::from_b64(&raw) {
                Ok(secret) => return secret,
                Err(e) => {
                    tracing::warn!(target: "rustango::session", error = %e, "RUSTANGO_SESSION_SECRET unusable — falling back to random");
                    eprintln!(
                        "\x1b[33;1mwarning:\x1b[0m {e}. Using a random key. \
                         Sessions will NOT survive a server restart.",
                    );
                }
            }
        } else {
            warn_secret_unset();
        }
        Self::random()
    }

    /// Like [`Self::from_env_or_random`], but saves a generated key to
    /// disk so dev sessions survive a restart. Order:
    ///
    /// 1. `RUSTANGO_SESSION_SECRET`.
    /// 2. `disk_path`, if it holds at least 32 bytes.
    /// 3. A new random key, written to `disk_path`.
    /// 4. If that write fails, a random key for this process only.
    ///
    /// `runserver` uses this so a rebuild does not log everyone out.
    /// In production still set `RUSTANGO_SESSION_SECRET`, so the key
    /// comes from the environment or a secret manager, not a file.
    #[must_use]
    pub fn from_env_or_disk(disk_path: &Path) -> Self {
        Self::from_raw_or_disk(env::var(SESSION_SECRET_ENV).ok().as_deref(), disk_path)
    }

    /// [`Self::from_env_or_disk`] with the env value passed in, so a test
    /// does not depend on the caller's environment.
    pub(crate) fn from_raw_or_disk(raw: Option<&str>, disk_path: &Path) -> Self {
        if let Some(raw) = raw {
            match Self::from_b64(raw) {
                Ok(secret) => return secret,
                // Set but unusable. Say so loudly: otherwise a failed
                // key rotation looks like it worked.
                Err(e) => warn_unusable_secret(&e.to_string()),
            }
        }
        match load_or_create_key_file(disk_path, "session secret", SESSION_SECRET_ENV) {
            Ok(bytes) => Self(bytes),
            Err(e) => {
                tracing::warn!(
                    target: "rustango::session", path = %disk_path.display(),
                    error = %e,
                    "could not persist session secret to disk — using ephemeral random key",
                );
                Self::random()
            }
        }
    }

    /// Strict variant of [`Self::from_env_or_random`]: returns
    /// `Err(...)` when the env var is *set but unparseable* or
    /// *too short*. Use this from production boot paths where a
    /// malformed secret should fail loudly instead of silently
    /// downgrading to a random ephemeral key.
    ///
    /// # Errors
    /// `SessionSecretError::BadBase64` when decode fails;
    /// `SessionSecretError::TooShort` when the decoded bytes are
    /// fewer than 32.
    pub fn try_from_env() -> Result<Self, SessionSecretError> {
        if let Ok(raw) = env::var(SESSION_SECRET_ENV) {
            return Self::from_b64(&raw);
        }
        warn_secret_unset();
        Ok(Self::random())
    }

    /// A fresh 32-byte key that lives only in this process.
    pub(crate) fn random() -> Self {
        let mut buf = vec![0u8; 32];
        OsRng.fill_bytes(&mut buf);
        Self(buf)
    }

    /// Strict variant for production boot. `RUSTANGO_SESSION_SECRET`
    /// must be set, valid base64, and at least 32 bytes. Unlike
    /// [`Self::try_from_env`], an unset var is
    /// [`SessionSecretError::Missing`] and not a silent random key: a
    /// per-process key breaks multi-instance deployments and hides the
    /// mistake. [`try_load_session_secret_for_tier`] uses it on prod.
    ///
    /// # Errors
    /// [`SessionSecretError::Missing`] when unset; `BadBase64` /
    /// `TooShort` per [`Self::try_from_env`].
    pub fn require_from_env() -> Result<Self, SessionSecretError> {
        match env::var(SESSION_SECRET_ENV) {
            Ok(raw) => Self::from_b64(&raw),
            Err(_) => Err(SessionSecretError::Missing),
        }
    }

    /// Decode and check a base64 secret. This is the one definition of
    /// what `RUSTANGO_SESSION_SECRET` means, and every reader in the
    /// crate calls it, so a value `check --deploy` accepts is a value
    /// the runtime accepts.
    ///
    /// The 32-byte floor is on the **decoded** bytes. Measuring the
    /// base64 text instead accepts a 32-character string that decodes
    /// to only 24 bytes.
    ///
    /// # Errors
    /// [`SessionSecretError::BadBase64`] or `TooShort` (measured on the
    /// **decoded** bytes, which is the key that actually signs).
    pub fn from_b64(raw: &str) -> Result<Self, SessionSecretError> {
        match base64::engine::general_purpose::STANDARD.decode(raw.trim()) {
            Ok(bytes) => Self::try_from(bytes),
            Err(e) => Err(SessionSecretError::BadBase64 {
                cause: e.to_string(),
            }),
        }
    }

    /// Build a key from raw bytes. Use it in tests, or when the key
    /// comes from Vault, KMS or another secret store.
    ///
    /// # Panics
    /// If `bytes` is shorter than 32. HMAC itself takes a key of any
    /// length, so nothing below this point will stop a short one. But
    /// a short key can be guessed, and guessing it forges the session
    /// cookie for the admin, the operator console and every tenant
    /// member. Refuse it here instead of signing with it.
    ///
    /// Use `SessionSecret::try_from(bytes)` if you want a `Result` instead.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        assert!(
            bytes.len() >= 32,
            "SessionSecret is too short; need >= 32 bytes (a shorter key is forgeable)"
        );
        Self(bytes)
    }

    /// Raw key material. `pub(crate)` so framework modules can sign
    /// or verify payloads, but external callers go through
    /// [`sign`] / their layer's own encode/decode helpers.
    pub(crate) fn key(&self) -> &[u8] {
        &self.0
    }
}

/// The non-panicking key check: under 32 bytes is `TooShort`.
impl TryFrom<Vec<u8>> for SessionSecret {
    type Error = SessionSecretError;

    fn try_from(bytes: Vec<u8>) -> Result<Self, SessionSecretError> {
        if bytes.len() < 32 {
            return Err(SessionSecretError::TooShort {
                actual: bytes.len(),
            });
        }
        Ok(Self(bytes))
    }
}

/// `true` for tier strings that mean "production" (case-insensitive
/// `prod` / `production`). Anything else (dev, staging, test, unset) is
/// treated as non-production.
#[must_use]
pub fn is_prod_tier(tier: &str) -> bool {
    crate::env::is_prod_tier(tier)
}

/// Load the session secret for a deployment tier.
///
/// * **prod** uses [`SessionSecret::require_from_env`] and returns its
///   error on any problem, so `main` can report it and exit rather than
///   sign cookies with a random per-process key.
/// * **anything else** uses [`SessionSecret::from_env_or_disk`], so
///   local sessions survive a restart with no env var.
///
/// `tier` is usually `RUSTANGO_ENV`, read via [`tier_from_env`].
///
/// # Errors
/// On the prod tier when `RUSTANGO_SESSION_SECRET` is missing or invalid.
pub fn try_load_session_secret_for_tier(
    tier: &str,
    disk_path: &Path,
) -> Result<SessionSecret, SessionSecretError> {
    if is_prod_tier(tier) {
        SessionSecret::require_from_env()
    } else {
        Ok(SessionSecret::from_env_or_disk(disk_path))
    }
}

/// Read the deployment tier from `RUSTANGO_ENV`, defaulting to `"dev"`
/// when unset. Normalized like `crate::config` (`PRODUCTION` reads `prod`).
#[must_use]
pub fn tier_from_env() -> String {
    crate::env::tier_from_env()
}

/// Explicit override for the console-cookie `Secure` policy, set once
/// at boot by [`set_secure_cookies`]. It beats the `RUSTANGO_ENV` default.
static SECURE_COOKIES_OVERRIDE: OnceLock<bool> = OnceLock::new();

/// Set the console-cookie `Secure` policy. The first call wins, and
/// later calls return `false`.
///
/// The `manage` runner calls this with `security.secure_cookies`,
/// which defaults to `true`. So the normal boot path is fail-closed:
/// cookies are `Secure` unless someone turns that off, as a local
/// plain-HTTP dev setup would.
pub fn set_secure_cookies(secure: bool) -> bool {
    SECURE_COOKIES_OVERRIDE.set(secure).is_ok()
}

/// Pick the `Secure` policy: the override wins, else secure unless `env`
/// (`RUSTANGO_ENV`) names a development tier. A pure helper, so tests can
/// check the order without touching globals or the environment.
fn resolve_secure_cookies(override_flag: Option<bool>, env: Option<&str>) -> bool {
    override_flag.unwrap_or_else(|| !crate::env::names_dev_tier(env))
}

/// What to log when cookies are `Secure` only because nobody chose: a login
/// over plain HTTP then does not stick, on any tier.
fn plain_http_hint(env: Option<&str>) -> String {
    let why = match env.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => format!(
            "RUSTANGO_ENV is `{}`, not a development tier",
            crate::env::canonical_tier(raw)
        ),
        None => "RUSTANGO_ENV is unset".to_owned(),
    };
    format!(
        "{why}, so login and CSRF cookies are `Secure` and a browser may drop them over plain \
         HTTP. With HTTPS all is well. For local work set RUSTANGO_ENV=dev, or call \
         rustango::auth::signed_cookie::set_secure_cookies(false) first in `main`"
    )
}

/// Whether the operator and tenant console cookies get the `Secure`
/// attribute. In order:
///
/// 1. the policy set at boot by [`set_secure_cookies`], else
/// 2. `true`, unless `RUSTANGO_ENV` is `dev` or `test`. Unset is not
///    development, so an app that skips `manage` and forgets the variable
///    still gets `Secure`. The first use then logs how to work over plain HTTP.
#[must_use]
pub fn secure_cookies() -> bool {
    static HINTED: Once = Once::new();
    let env = env::var("RUSTANGO_ENV").ok();
    let policy = SECURE_COOKIES_OVERRIDE.get().copied();
    let secure = resolve_secure_cookies(policy, env.as_deref());
    if secure && policy.is_none() {
        HINTED.call_once(|| {
            let hint = plain_http_hint(env.as_deref());
            // Prod is meant to be on HTTPS, so there it is a note.
            if env.as_deref().is_some_and(is_prod_tier) {
                tracing::info!(target: "rustango::session", "{hint}");
            } else {
                tracing::warn!(target: "rustango::session", "{hint}");
            }
        });
    }
    secure
}

/// The `Set-Cookie` header of a console cookie: `HttpOnly`, `SameSite=Lax`, no
/// `Domain`, and `Secure` as [`secure_cookies`] says. A `max_age` of zero or
/// less (seconds) deletes the cookie, with the same attributes it was set with.
#[cfg(any(feature = "admin", feature = "template_views", feature = "tenancy"))]
pub(crate) fn console_cookie(
    name: &str,
    value: &str,
    path: &str,
    max_age: i64,
) -> axum::http::HeaderValue {
    use crate::http::cookies::{Cookie, SameSite};
    let ttl = std::time::Duration::from_secs(u64::try_from(max_age).unwrap_or(0));
    let mut cookie = Cookie::new(name, value)
        .path(path)
        .http_only()
        .same_site(SameSite::Lax)
        .max_age(ttl);
    if secure_cookies() {
        cookie = cookie.secure();
    }
    cookie.header_value().expect("cookie is ascii")
}

/// The secret is unset, so sessions end on every restart.
fn warn_secret_unset() {
    tracing::warn!(
        target: "rustango::session", "RUSTANGO_SESSION_SECRET not set — generating random key (sessions \
         will not survive server restarts; set the env var for production)",
    );
}

/// Report that `RUSTANGO_SESSION_SECRET` was set but unusable.
///
/// Goes to both `tracing` (for the logs) and stderr (for whoever is
/// watching the boot). Staying quiet here makes a failed key rotation
/// look like it worked.
pub(crate) fn warn_unusable_secret(reason: &str) {
    tracing::warn!(
        target: "rustango::session", reason,
        "RUSTANGO_SESSION_SECRET is set but unusable — falling back to the persisted key",
    );
    eprintln!(
        "\x1b[33;1mwarning:\x1b[0m RUSTANGO_SESSION_SECRET is set but cannot be used: \
         {reason}. Falling back to the key on disk. Generate a valid one with: \
         openssl rand -base64 32"
    );
}

/// HMAC-SHA256(secret, msg), truncated to 32 bytes. The shared MAC
/// primitive every signed-cookie layer in the framework calls into.
#[must_use]
pub fn sign(secret: &SessionSecret, msg: &[u8]) -> [u8; 32] {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.key()).expect("HMAC accepts any key length");
    mac.update(msg);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes[..32]);
    out
}

/// [`sign`] over `tag.msg`. Each token kind has its own tag, so a token
/// signed for one purpose never verifies as another under the same key.
#[must_use]
pub fn sign_tagged(secret: &SessionSecret, tag: &[u8], msg: &[u8]) -> [u8; 32] {
    sign(secret, &[tag, b".", msg].concat())
}

/// HMAC of a user's `password_hash`, carried in a session cookie. Every
/// password write makes a new salted hash, so the old sessions stop matching.
///
/// `Default` is the empty value that older cookies decode to; it never matches.
/// Stored format: frozen: a bare string.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct PasswordFingerprint(String);

/// Domain tag, so a fingerprint is never a valid MAC of anything else.
const PASSWORD_FINGERPRINT_TAG: &[u8] = b"rustango-pwf-v1.";

impl PasswordFingerprint {
    /// Fingerprint `password_hash` under `secret`.
    #[must_use]
    pub fn of(secret: &SessionSecret, password_hash: &str) -> Self {
        let msg = [PASSWORD_FINGERPRINT_TAG, password_hash.as_bytes()].concat();
        Self(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sign(secret, &msg)))
    }

    /// `true` when this was minted from `password_hash`. Constant time.
    #[must_use]
    pub fn matches(&self, secret: &SessionSecret, password_hash: &str) -> bool {
        let current = Self::of(secret, password_hash);
        use subtle::ConstantTimeEq as _;
        self.0.as_bytes().ct_eq(current.0.as_bytes()).into()
    }
}

/// Who passed the first factor and still owes a TOTP code. Sealed under a
/// per-flow tag, so it never verifies as a session cookie.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[cfg(all(feature = "totp", any(feature = "admin-sso", feature = "tenancy")))]
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingSecondFactor {
    pub(crate) uid: i64,
    /// Bound to the password hash, so a password change in between ends it.
    pub(crate) pwf: PasswordFingerprint,
    pub(crate) exp: i64,
    /// Checked against the logout cut-off, which the password hash cannot stand
    /// in for. A cookie without it is older than every logout.
    #[serde(default)]
    pub(crate) iat: i64,
    /// The flow's encrypted rehash of the password, stored after the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) upgrade: Option<String>,
    /// The session lifetime the sign-in earned, when shorter than the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_ttl: Option<i64>,
    /// Where the sign-in lands once the code is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next: Option<String>,
}

#[cfg(all(feature = "totp", any(feature = "admin-sso", feature = "tenancy")))]
impl PendingSecondFactor {
    /// How long the code step stays open.
    pub(crate) const TTL_SECS: i64 = 300;

    pub(crate) fn new(
        secret: &SessionSecret,
        uid: i64,
        password_hash: &str,
        sessions_revoked_at: Option<DateTime<chrono::Utc>>,
    ) -> Self {
        Self {
            uid,
            pwf: PasswordFingerprint::of(secret, password_hash),
            exp: chrono::Utc::now().timestamp() + Self::TTL_SECS,
            iat: issued_at(sessions_revoked_at),
            upgrade: None,
            session_ttl: None,
            next: None,
        }
    }

    /// [`session_survives`] for the sign-in waiting here: a password change or
    /// a logout meanwhile ends it.
    pub(crate) fn survives(
        &self,
        secret: &SessionSecret,
        password_hash: &str,
        password_changed_at: Option<DateTime<chrono::Utc>>,
        sessions_revoked_at: Option<DateTime<chrono::Utc>>,
    ) -> bool {
        session_survives(
            secret,
            &self.pwf,
            self.iat,
            password_hash,
            password_changed_at,
            sessions_revoked_at,
        )
    }

    /// Carry the rehash of the password to the code step, encrypted for the
    /// flow `tag`: stored now, it would end the user's sessions without a code.
    #[cfg(feature = "tenancy")]
    pub(crate) fn carry_upgrade(&mut self, secret: &SessionSecret, tag: &[u8], new: Option<&str>) {
        self.upgrade = new.and_then(|new| {
            aead::encrypt_with(Some(&upgrade_key(secret)), new.as_bytes(), tag).ok()
        });
    }

    /// What [`Self::carry_upgrade`] put in.
    #[cfg(feature = "tenancy")]
    pub(crate) fn carried_upgrade(&self, secret: &SessionSecret, tag: &[u8]) -> Option<String> {
        let sealed = self.upgrade.as_deref()?;
        let new = aead::decrypt_with(Some(&upgrade_key(secret)), sealed, tag).ok()?;
        String::from_utf8(new).ok()
    }

    pub(crate) fn seal(&self, secret: &SessionSecret, tag: &[u8]) -> String {
        SealedToken::seal(secret.key(), tag, self)
    }

    /// The pending state behind `value`, if signed under `tag` and not expired.
    pub(crate) fn open(secret: &SessionSecret, tag: &[u8], value: &str) -> Option<Self> {
        SealedToken::open(secret.key(), tag, value).ok()
    }
}

/// Key for the carried rehash, apart from the session MAC. The label is from
/// the first flow that used it; the flow's tag tells them apart.
#[cfg(all(feature = "totp", feature = "tenancy"))]
fn upgrade_key(secret: &SessionSecret) -> String {
    let key = sign(secret, b"rustango-op-totp-rehash-v1");
    Engine::encode(&base64::engine::general_purpose::STANDARD, key)
}

#[cfg(all(feature = "totp", any(feature = "admin-sso", feature = "tenancy")))]
impl Expiring for PendingSecondFactor {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

/// Column every session principal (tenant user, operator, admin user)
/// stamps on logout; sessions issued at or before it are refused.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) const SESSIONS_REVOKED_AT: &str = "sessions_revoked_at";

/// `true` when a session minted with `pwf` at `iat` is still valid: same
/// password hash, not before `password_changed_at`, after the last logout.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[must_use]
pub(crate) fn session_survives(
    secret: &SessionSecret,
    pwf: &PasswordFingerprint,
    iat: i64,
    password_hash: &str,
    password_changed_at: Option<DateTime<chrono::Utc>>,
    sessions_revoked_at: Option<DateTime<chrono::Utc>>,
) -> bool {
    pwf.matches(secret, password_hash)
        && password_changed_at.is_none_or(|ts| iat >= ts.timestamp())
        && sessions_revoked_at.is_none_or(|ts| iat > ts.timestamp())
}

/// `iat` for a new session: strictly after the last logout, so a login in
/// the logout's own second still validates.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[must_use]
pub(crate) fn issued_at(sessions_revoked_at: Option<DateTime<chrono::Utc>>) -> i64 {
    let now = chrono::Utc::now().timestamp();
    sessions_revoked_at.map_or(now, |ts| now.max(ts.timestamp() + 1))
}

/// How long a signed-in session may go without a request.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IdleLimit {
    /// At least 1.
    secs: i64,
}

/// What an [`IdleLimit`] says about a session.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Idle {
    Fresh,
    /// Active, but its cookie needs a new last-activity time.
    Stale,
    Ended,
}

#[cfg(any(feature = "admin", feature = "tenancy"))]
impl IdleLimit {
    /// The limit `timeout` asks for; `None` and zero are no limit.
    pub(crate) fn new(timeout: Option<std::time::Duration>) -> Option<Self> {
        let timeout = timeout.filter(|t| !t.is_zero())?;
        let secs = i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX).max(1);
        Some(Self { secs })
    }

    /// The last-activity time to write in a cookie now; none without a limit.
    pub(crate) fn stamp(limit: Option<Self>) -> Option<i64> {
        limit.map(|_| chrono::Utc::now().timestamp())
    }

    /// A session last active at `seen`. A cookie that does not say is from
    /// before the limit and counts as active now. A cookie is stamped again
    /// after a tenth of the limit, so a session ends up to a tenth early and
    /// never late.
    pub(crate) fn check(self, seen: Option<i64>, now: i64) -> Idle {
        let Some(seen) = seen else {
            return Idle::Stale;
        };
        let quiet = now.saturating_sub(seen);
        if quiet >= self.secs {
            Idle::Ended
        } else if quiet > self.secs / 10 {
            Idle::Stale
        } else {
            Idle::Fresh
        }
    }

    /// Why the sign-in page is back.
    pub(crate) fn ended_message(self) -> String {
        let (n, unit) = match self.secs {
            s if s % 60 == 0 => (s / 60, "minute"),
            s => (s, "second"),
        };
        let s = if n == 1 { "" } else { "s" };
        format!("You were signed out after {n} {unit}{s} without activity. Please sign in again.")
    }
}

/// Whether `headers` already set the cookie `name`: a handler's own cookie
/// (a logout, a password change) wins over a renewal.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) fn sets_cookie(headers: &axum::http::HeaderMap, name: &str) -> bool {
    headers
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split_once('=').is_some_and(|(n, _)| n.trim() == name))
}

/// Logout cut-off: covers every session issued so far, the logged-out
/// cookie included even when a faster-clock replica minted it.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[must_use]
pub(crate) fn logout_cutoff(
    sessions_revoked_at: Option<DateTime<chrono::Utc>>,
    cookie_iat: i64,
) -> i64 {
    issued_at(sessions_revoked_at).max(cookie_iat.saturating_add(1))
}

/// [`logout_cutoff`] as the timestamp stored in `sessions_revoked_at`.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[must_use]
pub(crate) fn logout_cutoff_at(
    sessions_revoked_at: Option<DateTime<chrono::Utc>>,
    cookie_iat: i64,
) -> DateTime<chrono::Utc> {
    DateTime::from_timestamp(logout_cutoff(sessions_revoked_at, cookie_iat), 0)
        .unwrap_or_else(chrono::Utc::now)
}

/// End every session of row `id` of `T`, on every device, at [`logout_cutoff`].
/// `sessions_revoked_at` is the row's current value; the WHERE never moves it back.
/// Inside an `atomic` block the stamp runs when the block ends, rollback or not.
///
/// # Errors
/// [`crate::sql::ExecError`] from the update, when it ran at once.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) async fn revoke_sessions<T: Model + Send + 'static>(
    pool: &Pool,
    id: i64,
    sessions_revoked_at: Option<DateTime<chrono::Utc>>,
    cookie_iat: i64,
) -> Result<(), ExecError> {
    use crate::query::Q;
    use crate::sql::UpdaterPool as _;
    let cutoff = logout_cutoff_at(sessions_revoked_at, cookie_iat);
    let stamp = QuerySet::<T>::default()
        .filter("id", id)
        .where_(Q::is_null(SESSIONS_REVOKED_AT) | Q::lt(SESSIONS_REVOKED_AT, cutoff))
        .update()
        .set(SESSIONS_REVOKED_AT, cutoff);
    // A logout stands even when the request around it rolls back.
    let pool = pool.clone();
    sql::outside_atomic(async move { stamp.execute(&pool).await }).await?;
    Ok(())
}

/// Deactivate row `id` of a session principal (`AdminUser`, `Operator`, a
/// tenant user) and end its sessions, so a later reactivation revives none.
/// Writing `active = false` through the ORM directly does not stamp them.
///
/// Returns `false` when there is no such row. `T` needs the `active` and
/// `sessions_revoked_at` columns.
///
/// # Errors
/// [`crate::sql::ExecError`] from the read or the updates.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub async fn deactivate<T: Model + Send + 'static>(
    pool: &Pool,
    id: i64,
) -> Result<bool, ExecError> {
    use crate::core::{SelectQuery, SqlValue};
    use crate::sql::UpdaterPool as _;
    let fields: Vec<&'static crate::core::FieldSchema> = T::SCHEMA
        .fields
        .iter()
        .filter(|f| f.column == SESSIONS_REVOKED_AT)
        .collect();
    let select = SelectQuery::by_pk(T::SCHEMA, "id", SqlValue::I64(id));
    let Some(row) = sql::select_one_row_as_json(&select, &fields, pool).await? else {
        return Ok(false);
    };
    let prev = row
        .get(SESSIONS_REVOKED_AT)
        .and_then(serde_json::Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Utc));
    // Stamp first: a failure in between leaves an active, logged-out account.
    revoke_sessions::<T>(pool, id, prev, 0).await?;
    QuerySet::<T>::default()
        .filter("id", id)
        .update()
        .set("active", false)
        .execute(pool)
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    use chrono::{DateTime, Utc};
    use std::fs;
    #[cfg(unix)]
    use std::fs::Permissions;
    use std::sync::Arc;
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    use std::time::Duration;

    /// The pending second factor is a plain [`SealedToken`]: either side opens
    /// what the other sealed, and another flow's tag does not.
    #[cfg(all(feature = "totp", any(feature = "admin-sso", feature = "tenancy")))]
    #[test]
    fn pending_second_factor_uses_the_shared_codec() {
        let secret = SessionSecret::from_bytes(vec![4; 32]);
        let p = PendingSecondFactor::new(&secret, 9, "$argon2id$h", None);
        let sealed = p.seal(&secret, b"flow-a");
        let opened = SealedToken::<PendingSecondFactor>::open(secret.key(), b"flow-a", &sealed);
        assert_eq!(opened.map(|o| o.uid), Ok(9));
        let back = SealedToken::seal(secret.key(), b"flow-a", &p);
        assert_eq!(
            PendingSecondFactor::open(&secret, b"flow-a", &back).map(|o| o.uid),
            Some(9)
        );
        assert!(PendingSecondFactor::open(&secret, b"flow-b", &sealed).is_none());
    }

    /// A key file that exists but cannot be read is an error, never replaced.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_key_file_is_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        fs::write(&path, [9u8; 32]).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            return; // running as root: permissions cannot make it unreadable
        }
        let got = load_or_create_key_file(&path, "test key", "TEST_KEY");
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert!(got.is_err(), "{got:?}");
        assert_eq!(fs::read(&path).unwrap(), [9u8; 32]);
    }

    /// The fingerprint is domain-tagged, not a bare MAC of the hash.
    #[test]
    fn a_password_fingerprint_is_not_a_bare_mac_of_the_hash() {
        let secret = SessionSecret::from_bytes(vec![7u8; 32]);
        let bare =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sign(&secret, b"$argon2id$h"));
        assert_ne!(PasswordFingerprint::of(&secret, "$argon2id$h").0, bare);
    }

    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[test]
    fn an_idle_limit_ends_a_quiet_session() {
        assert_eq!(IdleLimit::new(None), None);
        assert_eq!(IdleLimit::new(Some(Duration::ZERO)), None);
        assert_eq!(IdleLimit::stamp(None), None);
        let limit = IdleLimit::new(Some(Duration::from_secs(600))).unwrap();
        assert!(IdleLimit::stamp(Some(limit)).is_some());
        let now = 1_000_000;
        for (quiet, idle) in [
            // A replica's faster clock wrote it.
            (-30, Idle::Fresh),
            (0, Idle::Fresh),
            (60, Idle::Fresh),
            (61, Idle::Stale),
            (599, Idle::Stale),
            (600, Idle::Ended),
            (86_400, Idle::Ended),
        ] {
            assert_eq!(limit.check(Some(now - quiet), now), idle, "{quiet} s");
        }
        assert_eq!(limit.check(None, now), Idle::Stale, "an older cookie");
        // The extremes neither overflow nor switch the limit off.
        let short = IdleLimit::new(Some(Duration::from_millis(5))).unwrap();
        assert_eq!(short.check(Some(now - 1), now), Idle::Ended);
        let long = IdleLimit::new(Some(Duration::MAX)).unwrap();
        assert_eq!(long.check(Some(1), i64::MAX), Idle::Stale);
        assert_eq!(limit.check(Some(i64::MIN), i64::MAX), Idle::Ended);
    }

    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[test]
    fn the_idle_message_names_the_limit() {
        let says = |secs| {
            IdleLimit::new(Some(Duration::from_secs(secs)))
                .unwrap()
                .ended_message()
        };
        assert!(says(60).contains("after 1 minute without"), "{}", says(60));
        assert!(says(900).contains("after 15 minutes without"));
        assert!(says(90).contains("after 90 seconds without"));
    }

    /// A logout ends sessions issued in its own second; the next login's
    /// `iat` lands after the cut-off.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[test]
    fn a_logout_cutoff_ends_older_sessions_but_not_the_next_login() {
        let secret = SessionSecret::from_bytes(vec![7u8; 32]);
        let pwf = PasswordFingerprint::of(&secret, "$h");
        let now = Utc::now().timestamp();
        let cut = DateTime::from_timestamp(now, 0);
        assert!(session_survives(&secret, &pwf, now, "$h", None, None));
        assert!(!session_survives(&secret, &pwf, now, "$h", None, cut));
        let next = issued_at(cut);
        assert!(next > now);
        assert!(session_survives(&secret, &pwf, next, "$h", None, cut));
    }

    /// The cut-off covers a cookie minted ahead of this node's clock.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[test]
    fn a_logout_cutoff_covers_a_cookie_from_a_faster_clock() {
        let ahead = Utc::now().timestamp() + 100;
        assert_eq!(logout_cutoff(None, ahead), ahead + 1);
        let later = DateTime::from_timestamp(ahead + 50, 0);
        assert_eq!(logout_cutoff(later, ahead), ahead + 51);
    }

    /// A short key is refused, not signed with. `sign` would accept
    /// it: HMAC takes any key length, so the check must be here.
    #[test]
    #[should_panic(expected = "need >= 32")]
    fn a_short_session_secret_is_refused() {
        let _ = SessionSecret::from_bytes(b"too-short".to_vec());
    }

    /// And the boundary is inclusive — exactly 32 is accepted.
    #[test]
    fn a_thirty_two_byte_secret_is_accepted() {
        let s = SessionSecret::from_bytes(vec![0u8; 32]);
        assert_eq!(s.key().len(), 32);
    }

    #[test]
    fn sign_is_deterministic_per_key() {
        let secret = SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec());
        let a = sign(&secret, b"hello");
        let b = sign(&secret, b"hello");
        assert_eq!(a, b);
    }

    #[test]
    fn sign_differs_across_keys() {
        let s1 = SessionSecret::from_bytes(vec![1u8; 32]);
        let s2 = SessionSecret::from_bytes(vec![2u8; 32]);
        assert_ne!(sign(&s1, b"x"), sign(&s2, b"x"));
    }

    #[test]
    fn from_bytes_round_trip() {
        let secret = SessionSecret::from_bytes(vec![0xab; 40]);
        assert_eq!(secret.key().len(), 40);
    }

    #[test]
    fn from_b64_accepts_valid_32_byte_key() {
        let raw = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        assert!(SessionSecret::from_b64(&raw).is_ok());
    }

    #[test]
    fn from_b64_rejects_short_key() {
        let raw = base64::engine::general_purpose::STANDARD.encode([7u8; 16]);
        assert!(matches!(
            SessionSecret::from_b64(&raw),
            Err(SessionSecretError::TooShort { actual: 16 })
        ));
    }

    #[test]
    fn from_b64_rejects_bad_base64() {
        assert!(matches!(
            SessionSecret::from_b64("!!! not base64 !!!"),
            Err(SessionSecretError::BadBase64 { .. })
        ));
    }

    #[test]
    fn is_prod_tier_matches_prod_and_production_case_insensitively() {
        assert!(is_prod_tier("prod"));
        assert!(is_prod_tier("production"));
        assert!(is_prod_tier("PROD"));
        assert!(is_prod_tier("  Production  "));
        assert!(!is_prod_tier("dev"));
        assert!(!is_prod_tier("staging"));
        assert!(!is_prod_tier(""));
    }

    #[test]
    fn resolve_secure_cookies_override_wins_else_tier() {
        assert!(resolve_secure_cookies(Some(true), Some("dev"))); // override on, even in dev
        assert!(!resolve_secure_cookies(Some(false), Some("prod"))); // override off, even in prod

        // No override: only a named development tier sends plain cookies.
        for dev in ["dev", "test", " DEV "] {
            assert!(!resolve_secure_cookies(None, Some(dev)), "{dev}");
        }
        for env in [
            None,
            Some(""),
            Some(" "),
            Some("prod"),
            Some("staging"),
            Some("qa"),
        ] {
            assert!(resolve_secure_cookies(None, env), "{env:?}");
        }
    }

    /// The hint names the fix on every tier where nobody chose.
    #[test]
    fn the_plain_http_hint_names_the_fix() {
        for (env, why) in [
            (None, "is unset"),
            (Some(""), "is unset"),
            (Some("local"), "`local`"),
            (Some("staging"), "`staging`"),
            (Some("Production"), "`prod`"),
        ] {
            let hint = plain_http_hint(env);
            assert!(
                hint.contains(why)
                    && hint.contains("RUSTANGO_ENV=dev")
                    && hint.contains("set_secure_cookies(false)"),
                "{env:?}: {hint}"
            );
        }
    }

    #[test]
    fn dev_tier_loads_without_requiring_env() {
        // The dev tier must never require RUSTANGO_SESSION_SECRET — it
        // falls back to a disk-persisted (or ephemeral) >=32-byte key.
        let dir = env::temp_dir().join(format!("rustango_sess_test_{}", std::process::id()));
        let path = dir.join("k.key");
        let s = try_load_session_secret_for_tier("dev", &path).unwrap();
        assert!(s.key().len() >= 32);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A link planted at the key path must not receive the key.
    #[cfg(unix)]
    #[test]
    fn persisting_a_secret_never_writes_through_a_planted_link() {
        assert!(env::var_os("RUSTANGO_SESSION_SECRET").is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.key");
        let victim = dir.path().join("victim");
        fs::write(&victim, b"").unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();

        let s = SessionSecret::from_env_or_disk(&path);
        assert!(fs::read(&victim).unwrap().is_empty(), "key leaked");
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(fs::read(&path).unwrap(), s.key());
        assert_eq!(mode(&path), 0o600);
    }

    /// A saved key other users can read is made owner-only on load.
    #[cfg(unix)]
    #[test]
    fn a_loose_saved_secret_is_made_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        assert!(env::var_os("RUSTANGO_SESSION_SECRET").is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.key");
        fs::write(&path, [9u8; 32]).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();

        let s = SessionSecret::from_env_or_disk(&path);
        assert_eq!(s.key(), [9u8; 32]);
        assert_eq!(mode(&path), 0o600);
    }

    /// Concurrent first boots agree on one key, in memory and on disk.
    #[test]
    fn concurrent_first_boots_share_one_key() {
        assert!(env::var_os("RUSTANGO_SESSION_SECRET").is_none());
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let path = Arc::new(dir.path().join("var").join("s.key"));
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let keys: Vec<Vec<u8>> = (0..8)
                .map(|_| {
                    let (path, barrier) = (path.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        SessionSecret::from_env_or_disk(&path).key().to_vec()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect();
            let on_disk = fs::read(&*path).unwrap();
            assert!(keys.iter().all(|k| *k == on_disk), "boots diverged");
            let left: Vec<_> = fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(left.len(), 1, "temp files left: {left:?}");
            #[cfg(unix)]
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
    }

    /// A link to a shared key is never chmod'ed through.
    #[cfg(unix)]
    #[test]
    fn a_linked_secret_is_not_chmoded() {
        use std::os::unix::fs::PermissionsExt as _;
        assert!(env::var_os("RUSTANGO_SESSION_SECRET").is_none());
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("mounted");
        fs::write(&target, [5u8; 32]).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
        let path = dir.path().join("s.key");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(SessionSecret::from_env_or_disk(&path).key(), [5u8; 32]);
        assert_eq!(mode(&target), 0o644);
    }

    /// A new key file is created owner-only, not chmod'ed after the fact.
    #[test]
    fn a_new_secret_file_holds_the_key() {
        assert!(env::var_os("RUSTANGO_SESSION_SECRET").is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("s.key");
        let s = SessionSecret::from_env_or_disk(&path);
        assert_eq!(fs::read(&path).unwrap(), s.key());
        assert!(!path.with_extension("tmp").exists());
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        // Read back on the next boot.
        assert_eq!(SessionSecret::from_env_or_disk(&path).key(), s.key());
    }
}
