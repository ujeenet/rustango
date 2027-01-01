//! Pluggable authentication backends.
//!
//! Register one or more backends with the server builder or tenant admin;
//! requests are authenticated by trying each backend in registration order.
//! First `Ok(Some(user))` wins; all `Ok(None)` → anonymous.
//!
//! # Built-in backends
//!
//! | Backend | How it reads the identity |
//! |---|---|
//! | [`ModelBackend`] | `Authorization: Basic <b64(user:pass)>` — or form fields `username` / `password` |
//! | [`ApiKeyBackend`] | `Authorization: Bearer <key>` against `rustango_api_keys` |
//! | [`JwtBackend`] | `Authorization: Bearer <jwt>` — HMAC-SHA256 signed, user id in `sub` |
//!
//! # Custom backend
//!
//! ```ignore
//! use rustango::auth::AuthenticatedUser;
//! use rustango::tenancy::auth_backends::{AuthBackend, AuthError};
//! use async_trait::async_trait;
//!
//! pub struct MyBackend;
//!
//! #[async_trait]
//! impl AuthBackend for MyBackend {
//!     async fn authenticate(
//!         &self,
//!         parts: &axum::http::request::Parts,
//!         pool: &rustango::sql::Pool,
//!     ) -> Result<Option<AuthenticatedUser>, AuthError> {
//!         // read a custom header, verify, then
//!         // Some(AuthenticatedUser::new(user_id, username).superuser(flag))
//!         Ok(None)
//!     }
//! }
//! ```

use super::auth_routes::RefreshSession;
use super::jwt_lifecycle::{Holder, UserTokenScope};
use crate::auth::jwt::TokenIdentity;
use crate::auth::signed_cookie::SessionSecret;
use crate::core::tenant::TenantSlug;
use crate::core::UserId;
use crate::hex;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::request::Parts;

use crate::sql::{sqlx, UnsavedRow};
use crate::sql::{Auto, ExecError, Pool};

use super::auth::{parse_basic_auth, User};
use super::password::HashLane;
use super::{jwt_lifecycle, password, session, TenancyError};
use crate::auth::login_throttle::{ClientIp, LoginRefused, LoginScope};

use crate::auth::{login_throttle, signed_cookie, AuthenticatedUser};

// ------------------------------------------------------------------ AuthError

/// Error returned by a backend that hard-fails (as opposed to `Ok(None)`
/// which means "I can't handle this request, try the next backend").
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthError {
    #[error("{}", crate::sql::driver_message(.0))]
    Database(sqlx::Error),
    #[error(transparent)]
    Exec(#[from] ExecError),
    #[error("token is malformed or expired")]
    InvalidToken,
    #[error("account is inactive")]
    Inactive,
    /// The revocation store did not answer, so the token is refused for now.
    /// Answer 503: a 401 makes a client drop a good token.
    #[error(transparent)]
    Revocations(#[from] crate::auth::jti_store::JtiStoreError),
    /// Locked out or password hashing busy; answer with its response.
    #[error("login refused: {0:?}")]
    Refused(LoginRefused),
}
crate::sql::from_driver!(AuthError, Database);
crate::sql::retry_error!(AuthError, [Exec], driver Database);

impl From<UnsavedRow> for AuthError {
    fn from(e: UnsavedRow) -> Self {
        Self::Exec(e.into())
    }
}

impl AuthError {
    /// A hashing error: busy is [`LoginRefused::Busy`], anything else an
    /// invalid credential.
    ///
    /// [`LoginRefused::Busy`]: crate::auth::login_throttle::LoginRefused::Busy
    fn from_hash(e: TenancyError) -> Self {
        match e {
            TenancyError::Busy => Self::Refused(LoginRefused::Busy),
            _ => Self::InvalidToken,
        }
    }
}

fn client_ip(parts: &Parts) -> ClientIp {
    parts
        .extensions
        .get::<ClientIp>()
        .cloned()
        .unwrap_or_else(|| ClientIp::from_parts(&parts.extensions, &parts.headers))
}

fn request_tenant(parts: &Parts) -> Result<&TenantSlug, AuthError> {
    match parts.extensions.get::<TenantSlug>() {
        Some(t) => Ok(t),
        None => {
            tracing::error!(
                target: "rustango::tenancy::auth_backends", "auth backend ran without a TenantSlug; use require_auth / optional_auth"
            );
            Err(AuthError::InvalidToken)
        }
    }
}

/// How long a verified Basic credential skips argon2.
const BASIC_CACHE_TTL: Duration = Duration::from_secs(30);
/// Entries one tenant's Basic cache holds before it evicts; a busy tenant
/// only evicts its own entries.
const BASIC_CACHE_CAP: usize = 256;

type CacheKey = [u8; 32];

/// Verified Basic credentials, bucketed per tenant slug.
struct BasicCache {
    ttl: Duration,
    cap: usize,
    tenants: HashMap<String, HashMap<CacheKey, (i64, Instant)>>,
}

impl BasicCache {
    fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            ttl,
            cap,
            tenants: HashMap::new(),
        }
    }

    fn hit(&self, slug: &str, key: &CacheKey, user_id: i64, now: Instant) -> bool {
        self.tenants
            .get(slug)
            .and_then(|m| m.get(key))
            .is_some_and(|(id, at)| *id == user_id && now.saturating_duration_since(*at) < self.ttl)
    }

    fn put(&mut self, slug: &str, key: CacheKey, user_id: i64, now: Instant) {
        let ttl = self.ttl;
        // Expired buckets of other tenants go too, so idle slugs don't pile up.
        self.tenants.retain(|s, m| {
            s == slug
                || m.values()
                    .any(|(_, at)| now.saturating_duration_since(*at) < ttl)
        });
        let map = self.tenants.entry(slug.to_owned()).or_default();
        if map.len() >= self.cap && !map.contains_key(&key) {
            map.retain(|_, (_, at)| now.saturating_duration_since(*at) < ttl);
            if map.len() >= self.cap {
                let oldest = map.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| *k);
                if let Some(oldest) = oldest {
                    map.remove(&oldest);
                }
            }
        }
        map.insert(key, (user_id, now));
    }
}

fn basic_cache() -> &'static Mutex<BasicCache> {
    static CACHE: OnceLock<Mutex<BasicCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BasicCache::new(BASIC_CACHE_TTL, BASIC_CACHE_CAP)))
}

/// SHA-256 over the tenant, the credential and the stored hash. A password
/// change rewrites the hash, so it misses; `active` is read per request.
fn basic_cache_key(slug: &str, username: &str, password: &str, stored_hash: &str) -> CacheKey {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    for part in [slug, username, password, stored_hash] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().into()
}

fn basic_cache_hit(slug: &str, key: &CacheKey, user_id: i64) -> bool {
    basic_cache()
        .lock()
        .is_ok_and(|c| c.hit(slug, key, user_id, Instant::now()))
}

fn basic_cache_put(slug: &str, key: CacheKey, user_id: i64) {
    if let Ok(mut cache) = basic_cache().lock() {
        cache.put(slug, key, user_id, Instant::now());
    }
}

// ------------------------------------------------------------------ Trait

/// An authentication backend. Implement this to add custom auth strategies.
///
/// Each backend is called in registration order. Return:
/// - `Ok(Some(user))` — authentication succeeded.
/// - `Ok(None)` — this backend doesn't handle the request; try the next one.
/// - `Err(_)` — hard failure (wrong password, expired token, DB error).
///
/// Keeps `#[async_trait]` because it is used as `dyn`: backend chains hold [`BoxedBackend`] (`Arc<dyn AuthBackend>`).
#[async_trait]
pub trait AuthBackend: Send + Sync {
    async fn authenticate(
        &self,
        parts: &Parts,
        pool: &Pool,
    ) -> Result<Option<AuthenticatedUser>, AuthError>;
}

/// Heap-allocated dyn backend.
pub type BoxedBackend = Arc<dyn AuthBackend>;

// ------------------------------------------------------------------ ModelBackend

/// What a right password opens over Basic: the tenant's SSO rules, and no
/// second factor, which a Basic header cannot carry. An unreadable rule or
/// device is an error, never a counted miss.
async fn basic_allowed(
    pool: &Pool,
    registry: Option<&Pool>,
    #[cfg_attr(not(feature = "totp"), allow(unused_variables))] tenant: &TenantSlug,
    user: &User,
) -> Result<bool, ExecError> {
    if !super::auth::password_login_allowed(pool, registry, user).await? {
        return Ok(false);
    }
    #[cfg(feature = "totp")]
    {
        use super::user_totp::{owed, Owner};
        let Ok(uid) = user.id.require() else {
            return Ok(false);
        };
        Ok(owed(pool, Owner::new(tenant, uid)).await?.is_none())
    }
    #[cfg(not(feature = "totp"))]
    Ok(true)
}

/// Username + password backend. Reads `Authorization: Basic <b64>` and
/// verifies against `rustango_users` with argon2id.
///
/// This is the default backend.
pub struct ModelBackend;

#[async_trait]
impl AuthBackend for ModelBackend {
    async fn authenticate(
        &self,
        parts: &Parts,
        pool: &Pool,
    ) -> Result<Option<AuthenticatedUser>, AuthError> {
        let auth_header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());

        // `username` is the `[auth] login_field` value.
        let (username, password) = match parse_basic_auth(auth_header) {
            Some(pair) => pair,
            None => return Ok(None),
        };

        // Own lock scope, apart from the login forms; only failures count.
        // Sent on every request: admitted before the lookup, so a locked or
        // spent caller is refused first and a burst holds slots, not checks.
        let tenant = request_tenant(parts)?;
        let slug = tenant.slug.as_str();
        let scope = LoginScope::TenantBasic(tenant.clone());
        let refused = AuthError::Refused;
        let mut attempt = login_throttle::shared()
            .begin_per_request(&scope, &client_ip(parts), &username)
            .await
            .map_err(refused)?;
        let field = super::login_field();
        let user = super::find_login_user(pool, field, &username).await?;

        // A credential verified moments ago against this same stored hash
        // skips argon2: it is not a guess.
        let cache_key = user
            .as_ref()
            .map(|u| basic_cache_key(slug, &username, &password, &u.password_hash));
        let cached = |u: &User| {
            let uid = u.id.require().ok()?;
            let key = cache_key.as_ref()?;
            (u.active && uid != 0 && basic_cache_hit(slug, key, uid))
                .then(|| AuthenticatedUser::of(u).ok())
                .flatten()
        };
        // The SSO gate lives outside the cached hash, so a hit asks it again.
        let registry = super::middleware::session_keys(&parts.extensions).map(|k| k.registry);
        if let Some((u, hit)) = user.as_ref().and_then(|u| Some((u, cached(u)?))) {
            // The stored identifier's lock too, when the submitted one differs.
            attempt
                .resolve(super::login_key(field, u))
                .await
                .map_err(refused)?;
            let allowed = basic_allowed(pool, registry.as_ref(), &tenant, u).await?;
            attempt.settle(allowed).await;
            return Ok(allowed.then_some(hit));
        }

        // A check at hash cost is reserved like a login.
        attempt.reserve().await.map_err(refused)?;
        let Some(user) = user else {
            // Audit H1/N4 — spend a verify's worth of work on the
            // unknown-user path so timing doesn't reveal whether the
            // username exists.
            password::verify_dummy_async_in(HashLane::Credential, &password)
                .await
                .map_err(AuthError::from_hash)?;
            attempt.settle(false).await;
            return Ok(None);
        };
        attempt
            .resolve(super::login_key(field, &user))
            .await
            .map_err(AuthError::Refused)?;
        // A parallel request may have verified it while this one waited.
        if let Some(hit) = cached(&user) {
            let allowed = basic_allowed(pool, registry.as_ref(), &tenant, &user).await?;
            attempt.settle(allowed).await;
            return Ok(allowed.then_some(hit));
        }

        // Verify before the active check so active vs inactive accounts
        // take the same time (audit H1/N4).
        let stored = &user.password_hash;
        let ok =
            password::check_login_in::<User>(HashLane::Credential, &password, stored, &user.id)
                .await
                .map_err(AuthError::from_hash)?
                .is_match();
        // Only after a right password, so the refusal reads as a wrong one.
        // Its extra reads are not timing-hidden; the caller knew the password.
        let ok = ok && basic_allowed(pool, registry.as_ref(), &tenant, &user).await?;
        if !user.active || !ok {
            attempt.settle(false).await;
            // Audit N4 — an inactive account must look identical to a
            // wrong password at this (username-keyed, pre-credential)
            // boundary: same `Ok(None)`, not a distinguishable
            // `Err(Inactive)`, so the backend can't be used to enumerate
            // accounts. (Inactive is still enforced after a *valid* API
            // key / JWT below, where the caller already proved ownership.)
            return Ok(None);
        }

        attempt.settle(true).await;
        let authed = AuthenticatedUser::of(&user)?;
        let id = authed.id().get();
        if let (Some(key), true) = (cache_key, id != 0) {
            basic_cache_put(slug, key, id);
        }
        Ok(Some(authed))
    }
}

// ------------------------------------------------------------------ ApiKey model + backend

/// An API key for a tenant user. Keys are stored hashed; the full
/// token is only returned at creation time.
///
/// Query with the ORM:
/// ```ignore
/// let keys = ApiKey::objects()
///     .where_(ApiKey::user_id.eq(alice_id))
///     .fetch(&pool)
///     .await?;
/// ```
#[derive(crate::Model, Clone)]
#[rustango(
    table = "rustango_api_keys",
    app = "tenancy",
    access = "admin_only",
    admin(
        list_display = "user_id, key_prefix, label, expires_at, created_at",
        ordering = "-created_at",
        readonly_fields = "key_prefix, key_hash, created_at",
    )
)]
pub struct ApiKey {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// `rustango_users.id`
    #[rustango(fk = "rustango_users", on = "id", on_delete = "cascade")]
    #[rustango(
        help_text = "The user the key signs in as. Security: requests with the key get this user's permissions."
    )]
    #[rustango(verbose_name = "User")]
    pub user_id: i64,
    /// 8-char hex prefix — public, used to look up the row. Stored in
    /// plaintext by design (it's the lookup index). Audit L4: this is an
    /// accepted, minor exposure — a DB leak reveals which prefixes exist
    /// but NOT the secret (only its keyed MAC is in `key_hash`), so a
    /// stolen prefix can't authenticate on its own.
    ///
    /// Indexed: every Bearer request looks the row up by this column,
    /// so without one it is a sequential scan on the hit path — 5.9 ms
    /// at 100k keys against 0.025 ms indexed, growing with every key
    /// ever issued.
    #[rustango(max_length = 8, index)]
    #[rustango(
        help_text = "First 8 hex characters of the key, used to find it. Public by design: it does not reveal the secret."
    )]
    #[rustango(verbose_name = "Key prefix")]
    pub key_prefix: String,
    /// `hmac-sha256v2$<hex>` under a sub-key of the server secret;
    /// `hmac-sha256$` (the secret itself) still verifies; argon2id rows are
    /// rewritten on first use.
    /// Never returned to callers.
    #[rustango(secret, max_length = 255)]
    #[rustango(
        help_text = "One-way hash of the secret part; the key itself is shown once at creation and never stored."
    )]
    #[rustango(verbose_name = "Key hash")]
    pub key_hash: String,
    /// Human-readable label (e.g. "CI pipeline key").
    #[rustango(max_length = 100)]
    #[rustango(help_text = "What the key is for, e.g. `CI pipeline`.")]
    #[rustango(verbose_name = "Label")]
    pub label: String,
    /// Optional expiry. `None` = never expires.
    #[rustango(help_text = "After this time the key is refused. Empty means it never expires.")]
    #[rustango(verbose_name = "Expires at")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Set on INSERT via `DEFAULT NOW()`.
    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the row was created. Set by the database.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: Auto<DateTime<Utc>>,
}

redacted_debug!(ApiKey { id, user_id, key_prefix, label, expires_at, created_at; key_hash });

// A key is minted by `create-api-key`, which shows the secret once; an admin
// form could only store a row nobody can use.
#[cfg(feature = "admin")]
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_api_keys",
    "add",
    |_, _| false
);
// The owner decides who the credential signs in as.
#[cfg(feature = "admin")]
crate::register_admin_superuser_fields!(ApiKey, Add, [user_id]);
#[cfg(feature = "admin")]
crate::register_admin_superuser_fields!(ApiKey, Change, [user_id]);

/// Create the API keys table if missing, on every backend.
///
/// Renders the DDL from `ApiKey::SCHEMA` for the pool's dialect and runs
/// each statement separately (sqlx's simple-prepare rejects
/// multi-statement strings).
///
/// # Errors
/// Driver / SQL failures from `CREATE TABLE IF NOT EXISTS`.
pub async fn ensure_api_keys_table(pool: &Pool) -> Result<(), ExecError> {
    // Drift-free: emit `rustango_api_keys` from `ApiKey::SCHEMA`
    // via the migration render path instead of hand-written per-dialect
    // DDL. Idempotent (swallows "already exists").
    use crate::core::Model as _;
    let snapshot = crate::migrate::SchemaSnapshot::from_models(&[ApiKey::SCHEMA]);
    crate::migrate::apply_idempotent(pool, &snapshot).await?;
    Ok(())
}

/// `Authorization: Bearer <key>` backend. Keys are stored hashed;
/// the bearer token format is `<8-char prefix>.<secret>`.
///
/// Generate a key with `cargo run -- create-api-key <slug> <username>`.
pub struct ApiKeyBackend;

#[async_trait]
impl AuthBackend for ApiKeyBackend {
    async fn authenticate(
        &self,
        parts: &Parts,
        pool: &Pool,
    ) -> Result<Option<AuthenticatedUser>, AuthError> {
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;

        let bearer = extract_bearer(parts)?;
        let Some(token) = bearer else {
            return Ok(None);
        };

        // Format: "<prefix>.<secret>"
        let (prefix, secret) = match token.split_once('.') {
            Some(p) => p,
            None => return Ok(None), // Not an API key format
        };

        if prefix.len() != 8 {
            return Ok(None);
        }

        // Two indexed ORM round-trips: the key by prefix, then its user.
        // Failures per IP and per tenant; no lock, the prefix is no account.
        // Sent on every request: admitted before the lookup, only a miss counts.
        let scope = LoginScope::TenantApiKey(request_tenant(parts)?.clone());
        let mut attempt = login_throttle::shared()
            .begin_per_request(&scope, &client_ip(parts), "")
            .await
            .map_err(AuthError::Refused)?;
        let server_key = api_key_secret().map_err(AuthError::from_hash)?;
        let mac = api_key_mac(server_key, secret);
        let keys = ApiKey::objects()
            .where_(ApiKey::key_prefix.eq(prefix.to_owned()))
            .fetch(pool)
            .await?;
        // The prefix is random, not unique: try every row.
        let (mut macs, mut raw_macs, mut legacy) = (Vec::new(), Vec::new(), Vec::new());
        for k in keys {
            match StoredKeyHash::of(&k.key_hash) {
                StoredKeyHash::Mac => macs.push(k),
                StoredKeyHash::RawSecretMac => raw_macs.push(k),
                StoredKeyHash::Argon2 => legacy.push(k),
            }
        }
        let raw_hit = || {
            let raw = raw_secret_api_key_mac(server_key, secret);
            raw_macs.into_iter().find(|k| mac_eq(&k.key_hash, &raw))
        };
        let key = match macs.into_iter().find(|k| mac_eq(&k.key_hash, &mac)) {
            Some(k) => Some(k),
            // Keyed by the secret itself; left as is so a rollback still verifies.
            None => match raw_hit() {
                Some(k) => Some(k),
                None if legacy.is_empty() => None,
                // Older argon2 rows: verify once, then store the MAC.
                // A guess at hash cost is reserved like a login.
                None => {
                    attempt.reserve().await.map_err(AuthError::Refused)?;
                    let key = password::first_verified(legacy, secret, |k| &k.key_hash)
                        .await
                        .map_err(AuthError::from_hash)?;
                    if let Some(k) = &key {
                        upgrade_api_key(pool, k, &mac).await;
                    }
                    key
                }
            },
        };
        attempt.settle(key.is_some()).await;
        let Some(key) = key else {
            return Ok(None);
        };

        // Verify before judging expiry, so an expired prefix costs the
        // same as an unknown one.
        if key.expires_at.is_some_and(|exp| Utc::now() > exp) {
            return Err(AuthError::InvalidToken);
        }

        let users = User::objects()
            .where_(User::id.eq(key.user_id))
            .fetch(pool)
            .await?;
        let Some(user) = users.into_iter().next() else {
            return Ok(None);
        };
        if !user.active {
            return Err(AuthError::Inactive);
        }

        let authed = AuthenticatedUser::of(&user)?;
        Ok(Some(match key.id.get() {
            Some(id) => authed.via_api_key(crate::auth::ApiKeyId::row(*id)),
            None => authed,
        }))
    }
}

/// `key_hash` prefix of a key MACed with the derived sub-key.
const API_KEY_MAC_SCHEME: &str = "hmac-sha256v2$";
/// Prefix of a key MACed with the server secret itself (0.60.x, 0.61.0-1).
const API_KEY_RAW_MAC_SCHEME: &str = "hmac-sha256$";
/// Domain tag, so a key MAC is never a valid MAC of anything else.
const API_KEY_MAC_TAG: &[u8] = b"rustango-apikey-v1.";
/// KDF label: the API-key sub-key is HMAC(server secret, label).
const API_KEY_KDF_LABEL: &[u8] = b"rustango-apikey-mac-key-v2";

/// How a stored `key_hash` is checked.
enum StoredKeyHash {
    Mac,
    RawSecretMac,
    Argon2,
}

impl StoredKeyHash {
    fn of(key_hash: &str) -> Self {
        if key_hash.starts_with(API_KEY_MAC_SCHEME) {
            Self::Mac
        } else if key_hash.starts_with(API_KEY_RAW_MAC_SCHEME) {
            Self::RawSecretMac
        } else {
            Self::Argon2
        }
    }
}

static API_KEY_SECRET: OnceLock<SessionSecret> = OnceLock::new();

/// Set the key that MACs API keys. The first call wins; returns `false` after.
/// Unset, it is `RUSTANGO_SESSION_SECRET`, or in dev the tenant session key file.
/// Changing this key (or rotating that secret) invalidates every API key.
pub fn set_api_key_secret(secret: SessionSecret) -> bool {
    API_KEY_SECRET.set(secret).is_ok()
}

/// The CLI that mints a key and the server that checks it must agree, so
/// this reads the env or the dev key file, never a per-process random key.
fn api_key_secret() -> Result<&'static SessionSecret, TenancyError> {
    if let Some(s) = API_KEY_SECRET.get() {
        return Ok(s);
    }
    let secret = session::tenant_secret_from_env().inspect_err(|e| {
        tracing::error!(target: "rustango::tenancy::auth_backends", error = %e, "API keys need RUSTANGO_SESSION_SECRET on the prod tier");
    })?;
    Ok(API_KEY_SECRET.get_or_init(|| secret))
}

/// The CLI's key: a set one, else the server's, loaded only, never written.
pub(crate) fn existing_api_key_secret(
) -> Result<(&'static SessionSecret, Option<super::session::KeySource>), TenancyError> {
    if let Some(s) = API_KEY_SECRET.get() {
        return Ok((s, None));
    }
    let (secret, source) = session::existing_tenant_secret(super::session::DevKeyFile::LoadOnly)?;
    Ok((API_KEY_SECRET.get_or_init(|| secret), Some(source)))
}

/// `hmac-sha256v2$<hex>` of the secret half under a sub-key derived from
/// `key`, so the server secret never keys this MAC; the prefix is only the lookup.
fn api_key_mac(key: &SessionSecret, secret: &str) -> String {
    let sub = signed_cookie::sign(key, API_KEY_KDF_LABEL).to_vec();
    tagged_mac(API_KEY_MAC_SCHEME, &SessionSecret::from_bytes(sub), secret)
}

/// The 0.60.x MAC, keyed by the server secret itself; verified, never minted.
fn raw_secret_api_key_mac(key: &SessionSecret, secret: &str) -> String {
    tagged_mac(API_KEY_RAW_MAC_SCHEME, key, secret)
}

fn tagged_mac(scheme: &str, key: &SessionSecret, secret: &str) -> String {
    let msg = [API_KEY_MAC_TAG, secret.as_bytes()].concat();
    format!(
        "{scheme}{}",
        hex::hex_encode(&signed_cookie::sign(key, &msg))
    )
}

fn mac_eq(stored: &str, mac: &str) -> bool {
    crate::crypto::internal::constant_time_compare(stored.as_bytes(), mac.as_bytes())
}

/// Swap a verified argon2 hash for the MAC. A failure only costs one more
/// argon2 next time, so it is logged, not raised.
async fn upgrade_api_key(pool: &Pool, key: &ApiKey, mac: &str) {
    use crate::core::Column as _;
    use crate::sql::UpdaterPool as _;
    let Some(id) = key.id.get().copied() else {
        return;
    };
    if let Err(e) = ApiKey::objects()
        .where_(ApiKey::id.eq(id))
        .update()
        .set("key_hash", mac.to_owned())
        .execute(pool)
        .await
    {
        tracing::warn!(target: "rustango::tenancy::auth_backends", error = %e, key_id = id, "could not upgrade an argon2 API key");
    }
}

/// Create an API key for `user_id`. Returns the full token (`prefix.secret`)
/// — this is the only time the plaintext is available.
///
/// # Errors
/// Driver errors.
pub async fn create_api_key(
    user_id: crate::auth::permissions::UserId,
    label: &str,
    expires_at: Option<DateTime<Utc>>,
    pool: &Pool,
) -> Result<String, crate::tenancy::error::TenancyError> {
    create_api_key_signed(api_key_secret()?, user_id, label, expires_at, pool).await
}

/// [`create_api_key`] with the MAC key given, so the CLI can pass a loaded one.
pub(crate) async fn create_api_key_signed(
    mac_key: &SessionSecret,
    user_id: crate::auth::permissions::UserId,
    label: &str,
    expires_at: Option<DateTime<Utc>>,
    pool: &Pool,
) -> Result<String, crate::tenancy::error::TenancyError> {
    use rand::rngs::OsRng;
    use rand::RngCore;

    // API key prefix + secret source from the OS CSPRNG. The
    // 16-byte secret is the actual bearer credential; a predictable
    // RNG here would compromise every key issued by the affected
    // process.
    let mut prefix_bytes = [0u8; 4];
    OsRng.fill_bytes(&mut prefix_bytes);
    let prefix = hex::hex_encode(&prefix_bytes);
    let mut secret_bytes = [0u8; 16];
    OsRng.fill_bytes(&mut secret_bytes);
    let secret = hex::hex_encode(&secret_bytes);

    let hash = api_key_mac(mac_key, &secret);

    let mut key = ApiKey {
        id: Auto::default(),
        user_id: user_id.get(),
        key_prefix: prefix.clone(),
        key_hash: hash,
        label: label.to_owned(),
        expires_at,
        created_at: Auto::default(),
    };
    key.save(pool).await?;

    Ok(format!("{prefix}.{secret}"))
}

// ------------------------------------------------------------------ JwtBackend

/// HMAC-SHA256 signed JWT backend. The JWT payload is
/// `{"sub": <user_id>, "exp": <unix_seconds>, "iat": <unix_seconds>}`. Uses the same
/// [`SessionSecret`] as the admin session cookie.
///
/// [`SessionSecret`]: super::operator_console::SessionSecret
///
/// [`JwtBackend::new`] works on every backend; `from_session_secret`
/// needs the `postgres` feature.
pub struct JwtBackend {
    /// Signs tokens and the login-session `pwf` claim.
    secret: SessionSecret,
    /// Token lifetime in seconds for tokens issued via [`JwtBackend::issue`].
    pub ttl_secs: i64,
    /// Revocation list consulted on every authentication: the request's
    /// registry by default, as [`JwtLifecycle`]'s, or [`JwtBackend::with_jti_store`].
    revocations: super::jwt_lifecycle::Revocations,
    identity: TokenIdentity,
}

impl JwtBackend {
    /// Build a backend on a validated key: `SessionSecret::try_from(bytes)`
    /// refuses one under 32 bytes, which would let anyone forge tokens.
    #[must_use]
    pub fn new(secret: SessionSecret) -> Self {
        Self {
            secret,
            ttl_secs: 3600,
            revocations: super::jwt_lifecycle::Revocations::registry(Holder::Backend),
            identity: TokenIdentity::default(),
        }
    }

    /// Put `iss` in every token and refuse a token without it.
    #[must_use]
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.identity.set_issuer(issuer);
        self
    }

    /// Put `aud` in every token and refuse a token not for it.
    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.identity.set_audience(audience);
        self
    }

    /// Swap the revocation store.
    ///
    /// The default is the registry of the tenant context `require_auth`
    /// serves the request under, the store a default
    /// [`JwtLifecycle`](crate::tenancy::jwt_lifecycle::JwtLifecycle) uses;
    /// outside one every token with a `jti` is refused. Pass the **same**
    /// store the issuing lifecycle holds: two stores mean logout writes to
    /// one and verification reads the other.
    #[must_use]
    pub fn with_jti_store(mut self, store: Arc<dyn crate::auth::jti_store::JtiStore>) -> Self {
        self.revocations = super::jwt_lifecycle::Revocations::given(store, Holder::Backend);
        self
    }

    /// Build from the operator-console session secret (convenient for
    /// projects that don't want a separate signing key).
    #[cfg(feature = "postgres")]
    #[must_use]
    pub fn from_session_secret(s: &super::operator_console::SessionSecret) -> Self {
        Self::new(s.clone())
    }

    /// Issue a signed JWT for `user_id` valid for `self.ttl_secs`, with no
    /// tenant binding: it authenticates only where no tenant is resolved.
    /// Logout-all and a password change end it. It does not know the user's
    /// logout stamp, so one minted in the second after a logout-all is
    /// refused: right after a logout-all, use [`Self::issue_for_user`].
    #[must_use]
    pub fn issue(&self, user_id: UserId) -> String {
        self.sign_payload(&self.claims(user_id, None))
    }

    /// [`Self::issue`] bound to `tenant`'s slug and org id, for `require_auth` routes.
    /// Right after a logout-all, use [`Self::issue_for_tenant_user`].
    #[must_use]
    pub fn issue_for_tenant(&self, user_id: UserId, tenant: &TenantSlug) -> String {
        self.sign_payload(&self.claims(user_id, Some(tenant)))
    }

    /// [`Self::issue`] for `user`, also ended when its password hash changes.
    /// Valid even when minted in the same second as a logout-all.
    #[must_use]
    ///
    /// # Errors
    /// [`UnsavedRow`](crate::sql::UnsavedRow) for a user never saved.
    pub fn issue_for_user(&self, user: &User) -> Result<String, UnsavedRow> {
        Ok(self.sign_payload(&self.user_claims(user, None)?))
    }

    /// [`Self::issue_for_tenant`] for `user`, also ended when its password hash changes.
    pub fn issue_for_tenant_user(
        &self,
        user: &User,
        tenant: &TenantSlug,
    ) -> Result<String, UnsavedRow> {
        Ok(self.sign_payload(&self.user_claims(user, Some(tenant))?))
    }

    fn claims(&self, user_id: UserId, tenant: Option<&TenantSlug>) -> Value {
        let now = Utc::now().timestamp();
        let mut payload = serde_json::json!({"sub": user_id.get(), "exp": self.exp(), "iat": now});
        payload["jti"] = jwt_lifecycle::random_jti().into();
        if let (Some(t), Some(claims)) = (tenant, payload.as_object_mut()) {
            jwt_lifecycle::write_tenant_claims(claims, t);
        }
        payload
    }

    fn user_claims(&self, user: &User, tenant: Option<&TenantSlug>) -> Result<Value, UnsavedRow> {
        let mut payload = self.claims(user.user_id()?, tenant);
        // Past the logout stamp, like the session claims below.
        payload["iat"] = signed_cookie::issued_at(user.sessions_revoked_at).into();
        if let Some(claims) = payload.as_object_mut() {
            RefreshSession::for_user(&self.secret, user).write(claims);
        }
        Ok(payload)
    }

    fn exp(&self) -> i64 {
        Utc::now().timestamp() + self.ttl_secs
    }

    fn sign_payload(&self, payload: &Value) -> String {
        let mut map = payload.as_object().cloned().unwrap_or_default();
        self.identity.stamp(&mut map);
        let claims = crate::auth::jwt::Claims::from_map(map);
        // The one HS256 codec; `SessionSecret` holds >= 32 bytes.
        crate::auth::jwt::encode(&claims, self.secret.key()).expect("JwtBackend key is >= 32 bytes")
    }

    /// Verify and return `(sub, jti, iat, login session)`: a three-segment HS256
    /// token from [`crate::auth::jwt`], the shape `JwtLifecycle` and [`Self::issue`] mint.
    ///
    /// **Refresh tokens are refused.** They carry `typ: "refresh"` and are
    /// wire-identical to access tokens, so without this check one
    /// authenticates as a bearer credential with the refresh token's much
    /// longer life — seven days by default.
    ///
    /// The tenant binding and `kind` go through [`UserTokenScope`].
    ///
    /// [`UserTokenScope`]: super::jwt_lifecycle::UserTokenScope
    fn verify_claims(&self, token: &str, scope: UserTokenScope<'_>) -> Option<VerifiedClaims> {
        let payload = Value::Object(
            self.identity
                .verify(token, self.secret.key())
                .ok()?
                .into_map(),
        );
        let exp = payload.get("exp")?.as_i64()?;
        if crate::core::clock::unix_now_for_expiry() >= exp {
            return None; // expired
        }
        // Absent `typ` is a `JwtBackend::issue` token, which is an access
        // credential by construction. Present-and-not-"access" is refused.
        if let Some(typ) = payload.get("typ").and_then(Value::as_str) {
            if typ != super::jwt_lifecycle::TokenType::Access.as_str() {
                return None;
            }
        }
        let claims = payload.as_object()?;
        scope.admits(claims).ok()?;
        let sub = UserId::new(payload.get("sub")?.as_i64()?);
        let jti = payload
            .get("jti")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(VerifiedClaims {
            sub,
            jti,
            // No `iat`, no tie to a session: logout-all could not end it.
            iat: payload.get("iat")?.as_i64()?,
            session: RefreshSession::read(claims),
        })
    }
}

/// What [`JwtBackend::verify_claims`] read from a valid token.
struct VerifiedClaims {
    sub: UserId,
    jti: Option<String>,
    iat: i64,
    /// The login-session claims, when the token carries them.
    session: Option<RefreshSession>,
}

#[async_trait]
impl AuthBackend for JwtBackend {
    async fn authenticate(
        &self,
        parts: &Parts,
        pool: &Pool,
    ) -> Result<Option<AuthenticatedUser>, AuthError> {
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;

        let bearer = extract_bearer(parts)?;
        let Some(token) = bearer else {
            return Ok(None);
        };

        // A JWT is two dots (`header.payload.sig`). An API key is one dot
        // (`prefix.secret`) with an 8-char hex prefix and is left to its
        // backend; any other one-dot token, such as the old two-part JWT
        // shape, fails verification and is refused.
        let dots = token.chars().filter(|&c| c == '.').count();
        if dots != 1 && dots != 2 {
            return Ok(None);
        }
        if dots == 1 && token.split_once('.').map(|(p, _)| p.len()) == Some(8) {
            return Ok(None);
        }

        // All tenants share one key, so a resolved tenant must match the
        // token's `tenant` and `org_id` claims.
        let scope = match parts.extensions.get::<TenantSlug>() {
            Some(t) => UserTokenScope::Tenant(t),
            None => UserTokenScope::Unscoped,
        };
        let Some(VerifiedClaims {
            sub: user_id,
            jti,
            iat,
            session,
        }) = self.verify_claims(token, scope)
        else {
            return Err(AuthError::InvalidToken);
        };

        // Revocation: the default store binds to this request's registry.
        // Cost: one indexed EXISTS on the registry for the `jti` and session family.
        if let Some(mounted) = super::extractors::MountedTenantContext::of(&parts.extensions) {
            self.revocations
                .bind_registry(&mounted.session_keys().registry);
        }
        if jwt_lifecycle::revoked_in(
            self.revocations.store(),
            jti.as_deref(),
            session.as_ref().map(|s| s.fam.as_str()),
        )
        .await?
        {
            return Err(AuthError::InvalidToken);
        }

        let users = User::objects()
            .where_(User::id.eq(user_id.get()))
            .fetch(pool)
            .await?;

        let Some(user) = users.into_iter().next() else {
            return Ok(None);
        };

        if !user.active {
            return Err(AuthError::Inactive);
        }

        // A login token ends with its session, as on `require_bearer`.
        // Without session claims, `iat` still meets logout-all and password changes.
        let admitted = match session {
            Some(session) => {
                let check = super::auth_routes::SessionCheck {
                    pwf_secret: &self.secret,
                    // Checked with the `jti` above.
                    families: None,
                    cap_secs: None,
                };
                session.admits(&check, &user).await?
            }
            None => {
                user.password_changed_at
                    .is_none_or(|ts| iat >= ts.timestamp())
                    && user
                        .sessions_revoked_at
                        .is_none_or(|ts| iat > ts.timestamp())
            }
        };
        if !admitted {
            return Err(AuthError::InvalidToken);
        }

        Ok(Some(AuthenticatedUser::of(&user)?))
    }
}

// ------------------------------------------------------------------ helpers

fn extract_bearer(parts: &Parts) -> Result<Option<&str>, AuthError> {
    Ok(crate::auth::bearer::token(&parts.headers))
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::super::jwt_lifecycle::JwtLifecycle;
    use super::*;
    use crate::auth::jti_store::{InMemoryJtiStore, JtiFuture, JtiStoreError};
    use crate::auth::login_throttle::counting::CountingWrites;
    use crate::auth::login_throttle::{LoginLimits, LoginThrottle};
    use crate::auth::{account_lockout, User};
    use crate::testkit;
    use crate::testkit::secrets;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use serde_json::{json, Map};
    use std::net::SocketAddr;
    use std::sync::atomic;
    use std::sync::atomic::AtomicUsize;

    /// The MAC depends on the server key and the secret.
    #[test]
    fn api_key_mac_binds_key_and_secret() {
        let (a, b) = (
            SessionSecret::from_bytes(vec![1; 32]),
            SessionSecret::from_bytes(vec![2; 32]),
        );
        let mac = api_key_mac(&a, "s3cret");
        assert!(mac.starts_with(API_KEY_MAC_SCHEME) && mac.len() < 255);
        assert!(mac_eq(&mac, &api_key_mac(&a, "s3cret")));
        assert_ne!(mac, api_key_mac(&b, "s3cret"));
        assert_ne!(mac, api_key_mac(&a, "s3creu"));
        // Keyed by the derived sub-key, not the secret itself.
        let raw = raw_secret_api_key_mac(&a, "s3cret");
        assert_ne!(
            &raw[API_KEY_RAW_MAC_SCHEME.len()..],
            &mac[API_KEY_MAC_SCHEME.len()..]
        );
    }

    /// A default backend checks the request's registry for revocations: a
    /// revoked token is refused, and one with a `jti` outside a tenant request.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_default_backend_sees_revocations_in_the_registry() {
        use crate::tenancy::extractors::TenantContext;
        use crate::tenancy::{session::SessionSecret, ChainResolver, TenantPools};
        let key = vec![7u8; 32];
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        testkit::create_tables_for::<User>(&pool).await.unwrap();
        testkit::create_tables_for::<crate::tenancy::UsedJti>(&pool)
            .await
            .unwrap();
        let mut user = testkit::user();
        user.insert(&pool).await.unwrap();
        let id = user.user_id().unwrap();
        let ctx = Arc::new(TenantContext::new(
            Arc::new(TenantPools::new(pool.as_sqlite().unwrap().clone())),
            ChainResolver::new(),
            SessionSecret::from_bytes(vec![1; 32]),
            SessionSecret::from_bytes(vec![2; 32]),
        ));
        let backend = JwtBackend::new(SessionSecret::from_bytes(key.clone()));
        let check = |token: String| {
            let (backend, pool, ctx) = (&backend, &pool, ctx.clone());
            async move {
                let (mut parts, ()) = Request::builder()
                    .header("authorization", format!("Bearer {token}"))
                    .body(())
                    .unwrap()
                    .into_parts();
                parts.extensions.insert(ctx);
                backend
                    .authenticate(&parts, pool)
                    .await
                    .map(|u| u.map(|u| u.id()))
            }
        };
        assert_eq!(check(backend.issue(id)).await.ok(), Some(Some(id)));

        let lifecycle = JwtLifecycle::new(SessionSecret::from_bytes(key));
        lifecycle.bind_registry(&pool);
        let access = lifecycle.issue_pair(id).access;
        assert_eq!(check(access.clone()).await.ok(), Some(Some(id)));
        assert!(lifecycle.revoke(&access).await);
        assert!(
            matches!(check(access).await, Err(AuthError::InvalidToken)),
            "revoked"
        );
        let unbound = JwtBackend::new(SessionSecret::from_bytes(vec![7u8; 32]));
        let token = unbound.issue(id);
        let (parts, ()) = Request::builder()
            .header("authorization", format!("Bearer {token}"))
            .body(())
            .unwrap()
            .into_parts();
        assert!(
            matches!(
                unbound.authenticate(&parts, &pool).await,
                Err(AuthError::Revocations(_))
            ),
            "no registry bound: refused"
        );
    }

    /// The Basic cache key changes with the stored hash and the
    /// tenant, so a password change or another tenant never hits.
    #[test]
    fn basic_cache_key_binds_hash_and_tenant() {
        let (pw, pw2) = (secrets::password("user"), secrets::password("other"));
        let k = basic_cache_key("t", "alice", &pw, "$argon2id$a");
        assert_eq!(k, basic_cache_key("t", "alice", &pw, "$argon2id$a"));
        assert_ne!(k, basic_cache_key("t", "alice", &pw, "$argon2id$b"));
        assert_ne!(k, basic_cache_key("u", "alice", &pw, "$argon2id$a"));
        assert_ne!(k, basic_cache_key("t", "alice", &pw2, "$argon2id$a"));
        assert_ne!(
            basic_cache_key("t", "ab", "c", "h"),
            basic_cache_key("t", "a", "bc", "h")
        );
    }

    #[test]
    fn basic_cache_hit_needs_the_same_user() {
        let key = basic_cache_key("t-hit", "bob", &secrets::password("user"), "h");
        assert!(!basic_cache_hit("t-hit", &key, 7));
        basic_cache_put("t-hit", key, 7);
        assert!(basic_cache_hit("t-hit", &key, 7));
        assert!(!basic_cache_hit("t-hit", &key, 8));
    }

    fn key_n(n: u32) -> CacheKey {
        let mut k = [0u8; 32];
        k[..4].copy_from_slice(&n.to_le_bytes());
        k
    }

    #[test]
    fn basic_cache_entry_expires_after_ttl() {
        let ttl = Duration::from_secs(30);
        let mut cache = BasicCache::new(ttl, 4);
        let t0 = Instant::now();
        cache.put("a", key_n(1), 1, t0);
        assert!(cache.hit("a", &key_n(1), 1, t0 + ttl - Duration::from_millis(1)));
        assert!(!cache.hit("a", &key_n(1), 1, t0 + ttl));
    }

    #[test]
    fn basic_cache_full_tenant_evicts_its_oldest_entry() {
        let mut cache = BasicCache::new(Duration::from_secs(30), 2);
        let t0 = Instant::now();
        let s = Duration::from_secs(1);
        cache.put("a", key_n(1), 1, t0);
        cache.put("a", key_n(2), 2, t0 + s);
        cache.put("a", key_n(3), 3, t0 + 2 * s);
        let now = t0 + 3 * s;
        assert!(!cache.hit("a", &key_n(1), 1, now));
        assert!(cache.hit("a", &key_n(2), 2, now));
        assert!(cache.hit("a", &key_n(3), 3, now));
    }

    #[test]
    fn basic_cache_busy_tenant_never_evicts_another() {
        let mut cache = BasicCache::new(Duration::from_secs(30), 2);
        let t0 = Instant::now();
        cache.put("quiet", key_n(0), 9, t0);
        for n in 1..50 {
            cache.put(
                "busy",
                key_n(n),
                i64::from(n),
                t0 + Duration::from_millis(u64::from(n)),
            );
        }
        let now = t0 + Duration::from_secs(1);
        assert!(cache.hit("quiet", &key_n(0), 9, now));
        assert!(
            !cache.hit("busy", &key_n(0), 9, now),
            "buckets are per tenant"
        );
        assert_eq!(cache.tenants["busy"].len(), 2);
    }

    #[test]
    fn basic_cache_drops_expired_tenant_buckets() {
        let ttl = Duration::from_secs(30);
        let mut cache = BasicCache::new(ttl, 2);
        let t0 = Instant::now();
        cache.put("old", key_n(1), 1, t0);
        cache.put("new", key_n(2), 2, t0 + ttl);
        assert!(!cache.tenants.contains_key("old"));
    }

    /// A locked Basic account is refused
    /// before the user lookup: here there is no user table to look in.
    #[tokio::test]
    async fn a_locked_basic_account_is_refused_before_the_lookup() {
        use base64::Engine as _;
        let scope = LoginScope::TenantBasic(TenantSlug::new(1, "t-prelock"));
        for _ in 0..account_lockout::DEFAULT_MAX_ATTEMPTS {
            let a = login_throttle::shared()
                .begin(&scope, &ClientIp::default(), "locked-user")
                .await
                .unwrap();
            a.failed().await;
        }
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let creds = base64::engine::general_purpose::STANDARD.encode("locked-user:pw");
        let (parts, ()) = Request::builder()
            .header("authorization", format!("Basic {creds}"))
            .extension(TenantSlug::new(1, "t-prelock"))
            .body(())
            .unwrap()
            .into_parts();
        let r = ModelBackend.authenticate(&parts, &pool).await;
        assert!(
            matches!(r, Err(AuthError::Refused(LoginRefused::Throttled { .. }))),
            "{r:?}"
        );
    }

    /// Parallel wrong keys through a slow shared cache spend the per-IP
    /// limit, and once it is spent the right key is refused.
    #[tokio::test]
    async fn a_parallel_burst_of_api_key_guesses_is_bounded_by_the_ip_limit() {
        let slow = Arc::new(CountingWrites::with_read_delay(Duration::from_millis(100)));
        // A window that cannot roll over mid-burst: the per-IP windows line
        // up with the clock, and the slow cache stretches the burst.
        let limits = LoginLimits {
            ip_limit: 3,
            ip_window: Duration::from_secs(10 * 365 * 24 * 3600),
            ..Default::default()
        };
        let installed = login_throttle::configure_shared(LoginThrottle::with_cache(limits, slow));
        // nextest runs each test in its own process; another gate won here.
        if !installed {
            return;
        }
        set_api_key_secret(SessionSecret::from_bytes(vec![7; 32]));
        let (pool, user) = jwt_user("api_key_burst_gate").await;
        testkit::create_tables_for::<ApiKey>(&pool).await.unwrap();
        let token = create_api_key(user.user_id().unwrap(), "t", None, &pool)
            .await
            .unwrap();
        let (prefix, _) = token.split_once('.').unwrap();
        let call = |token: String| {
            let pool = pool.clone();
            tokio::spawn(async move {
                let (parts, ()) = Request::builder()
                    .header("authorization", format!("Bearer {token}"))
                    .extension(ConnectInfo(SocketAddr::from(([10, 64, 0, 2], 1))))
                    .extension(TenantSlug::new(1, "t-burst-key"))
                    .body(())
                    .unwrap()
                    .into_parts();
                ApiKeyBackend.authenticate(&parts, &pool).await
            })
        };
        let guesses: Vec<_> = (0..30)
            .map(|i| call(format!("{prefix}.guess{i}")))
            .collect();
        // The right one arrives while the wrong ones are in flight.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let right = call(token.clone());
        let mut misses = 0;
        for g in guesses {
            match g.await.unwrap() {
                Ok(None) => misses += 1,
                Err(AuthError::Refused(_)) => {}
                other => panic!("a wrong key got {:?}", other.map(|u| u.map(|u| u.id()))),
            }
        }
        assert!(misses <= 3, "{misses} wrong keys were checked");
        // In flight, the right one may pass before the limit is spent.
        match right.await.unwrap() {
            Ok(Some(_)) | Err(AuthError::Refused(_)) => {}
            other => panic!("the right key got {:?}", other.map(|u| u.map(|u| u.id()))),
        }
        // Spend what is left, even past a window edge.
        let mut more = 0;
        while matches!(call(format!("{prefix}.late")).await.unwrap(), Ok(None)) {
            more += 1;
            assert!(more <= 3, "{more} more wrong keys were checked");
        }
        assert!(
            matches!(
                call(token.clone()).await.unwrap(),
                Err(AuthError::Refused(_))
            ),
            "the right key passed a spent per-IP limit"
        );
    }

    /// Parallel Basic guesses through a slow shared cache, from a client
    /// that signed in moments ago: the account lock still bounds the burst,
    /// and once it locks the right password is refused, verified cache or not.
    #[tokio::test]
    async fn a_parallel_burst_of_basic_user_guesses_is_bounded_by_the_lock() {
        use base64::Engine as _;
        let slow = Arc::new(CountingWrites::with_read_delay(Duration::from_millis(100)));
        let installed = login_throttle::configure_shared(LoginThrottle::with_cache(
            LoginLimits::default(),
            slow,
        ));
        // nextest runs each test in its own process; another gate won here.
        if !installed {
            return;
        }
        let (pool, mut user) = jwt_user("basic_burst_gate").await;
        user.password_hash = password::hash(&secrets::password("basic")).unwrap();
        user.save(&pool).await.unwrap();
        let call = |pass: String| {
            let pool = pool.clone();
            tokio::spawn(async move {
                let creds =
                    base64::engine::general_purpose::STANDARD.encode(format!("alice:{pass}"));
                let (parts, ()) = Request::builder()
                    .header("authorization", format!("Basic {creds}"))
                    .extension(ConnectInfo(SocketAddr::from(([10, 66, 0, 1], 1))))
                    .extension(TenantSlug::new(1, "t-burst-basic"))
                    .body(())
                    .unwrap()
                    .into_parts();
                ModelBackend.authenticate(&parts, &pool).await
            })
        };
        // Known client, and the credential sits in the verified cache.
        assert!(matches!(
            call(secrets::password("basic")).await.unwrap(),
            Ok(Some(_))
        ));
        let guesses: Vec<_> = (0..99).map(|i| call(format!("guess{i}"))).collect();
        // The right one arrives while the wrong ones are in flight.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let right = call(secrets::password("basic"));
        let mut misses = 0;
        for g in guesses {
            match g.await.unwrap() {
                Ok(None) => misses += 1,
                Err(AuthError::Refused(_)) => {}
                other => panic!(
                    "a wrong password got {:?}",
                    other.map(|u| u.map(|u| u.id()))
                ),
            }
        }
        let max = account_lockout::DEFAULT_MAX_ATTEMPTS as usize;
        assert!(misses <= max, "{misses} wrong passwords were checked");
        // In flight, the right one may pass before the lock; it clears nothing.
        match right.await.unwrap() {
            Ok(Some(_)) | Err(AuthError::Refused(_)) => {}
            other => panic!(
                "the right password got {:?}",
                other.map(|u| u.map(|u| u.id()))
            ),
        }
        let mut more = 0;
        while matches!(call("late".into()).await.unwrap(), Ok(None)) {
            more += 1;
            assert!(misses + more <= max, "the failures were cleared");
        }
        assert!(
            matches!(
                call(secrets::password("basic")).await.unwrap(),
                Err(AuthError::Refused(_))
            ),
            "the right password passed a locked account"
        );
    }

    /// A right API key is sent on every request: its slot is given back,
    /// so it leaves the per-IP limit as it was; a wrong one is counted.
    #[tokio::test]
    async fn right_api_keys_leave_the_limit_as_it_was() {
        let limits = LoginLimits {
            ip_limit: 3,
            ..Default::default()
        };
        let cache: crate::cache::BoxedCache = Arc::new(crate::cache::InMemoryCache::new());
        let installed = login_throttle::configure_shared(LoginThrottle::with_cache(limits, cache));
        // nextest runs each test in its own process; another gate won here.
        if !installed {
            return;
        }
        set_api_key_secret(SessionSecret::from_bytes(vec![7; 32]));
        let (pool, user) = jwt_user("api_key_quiet_gate").await;
        testkit::create_tables_for::<ApiKey>(&pool).await.unwrap();
        let token = create_api_key(user.user_id().unwrap(), "t", None, &pool)
            .await
            .unwrap();
        let call = |token: String| {
            let pool = pool.clone();
            async move {
                let (parts, ()) = Request::builder()
                    .header("authorization", format!("Bearer {token}"))
                    .extension(ConnectInfo(SocketAddr::from(([10, 64, 0, 1], 1))))
                    .extension(TenantSlug::new(1, "t-quiet-key"))
                    .body(())
                    .unwrap()
                    .into_parts();
                ApiKeyBackend.authenticate(&parts, &pool).await
            }
        };
        for _ in 0..10 {
            assert!(matches!(call(token.clone()).await, Ok(Some(_))));
        }
        let (prefix, _) = token.split_once('.').unwrap();
        for _ in 0..3 {
            assert!(matches!(call(format!("{prefix}.wrong")).await, Ok(None)));
        }
        assert!(
            matches!(call(token.clone()).await, Err(AuthError::Refused(_))),
            "wrong keys were not counted"
        );
    }

    /// A user row in a fresh shared in-memory `SQLite`.
    async fn jwt_user(name: &str) -> (Pool, User) {
        let pool = Pool::connect(&format!("sqlite:file:{name}?mode=memory&cache=shared"))
            .await
            .unwrap();
        testkit::create_tables_for::<User>(&pool).await.unwrap();
        let mut user = testkit::user();
        user.insert(&pool).await.unwrap();
        (pool, user)
    }

    async fn bearer(
        backend: &JwtBackend,
        token: &str,
        tenant: Option<&str>,
        pool: &Pool,
    ) -> Result<Option<AuthenticatedUser>, AuthError> {
        let mut req = Request::builder().header("authorization", format!("Bearer {token}"));
        if let Some(slug) = tenant {
            req = req.extension(TenantSlug::new(1, slug));
        }
        let (parts, ()) = req.body(()).unwrap().into_parts();
        backend.authenticate(&parts, pool).await
    }

    /// A backend with its own store, as no tenant context binds one here.
    fn test_backend() -> JwtBackend {
        JwtBackend::new(SessionSecret::from_bytes(vec![7u8; 32]))
            .with_jti_store(Arc::new(InMemoryJtiStore::new()))
    }

    /// Counts lookups, so a test can see how many round trips a request costs.
    #[derive(Default)]
    struct CountingStore {
        inner: InMemoryJtiStore,
        is_used: AtomicUsize,
        any_used: AtomicUsize,
    }

    impl crate::auth::jti_store::JtiStore for CountingStore {
        fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
            self.is_used.fetch_add(1, atomic::Ordering::Relaxed);
            self.inner.is_used(jti)
        }
        fn mark_used<'a>(
            &'a self,
            jti: &'a str,
            exp: i64,
        ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
            self.inner.mark_used(jti, exp)
        }
        fn any_used<'a>(
            &'a self,
            jtis: &'a [&'a str],
        ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
            self.any_used.fetch_add(1, atomic::Ordering::Relaxed);
            self.inner.any_used(jtis)
        }
    }

    /// A session token's `jti` and family cost one store lookup, and a
    /// revoked family still refuses it.
    #[tokio::test]
    async fn a_session_token_costs_one_revocation_lookup() {
        use std::sync::atomic::Ordering;
        let (pool, user) = jwt_user("jwt_one_revocation_lookup").await;
        let store = Arc::new(CountingStore::default());
        let backend =
            JwtBackend::new(SessionSecret::from_bytes(vec![7u8; 32])).with_jti_store(store.clone());
        let lifecycle = JwtLifecycle::new(SessionSecret::from_bytes(vec![7u8; 32]))
            .with_jti_store(store.clone());
        let session = RefreshSession::for_user(&backend.secret, &user);
        let mut claims = Map::new();
        session.write(&mut claims);
        let access = lifecycle.issue_access_claims(
            *user.id.get().unwrap(),
            &super::super::jwt_lifecycle::CustomClaims::trusted(claims),
        );
        assert!(bearer(&backend, &access, None, &pool)
            .await
            .unwrap()
            .is_some());
        assert_eq!(store.is_used.load(Ordering::Relaxed), 0);
        assert_eq!(store.any_used.load(Ordering::Relaxed), 1);
        lifecycle
            .revoke_family(&session.fam, Utc::now().timestamp() + 60)
            .await
            .unwrap();
        let r = bearer(&backend, &access, None, &pool).await;
        assert!(matches!(r, Err(AuthError::InvalidToken)), "{r:?}");
    }

    /// The tenant `bearer` binds a slug to: org 1.
    fn acme() -> TenantSlug {
        TenantSlug::new(1, "acme")
    }

    /// A revocation store that is down is not a bad token.
    #[tokio::test]
    async fn a_down_revocation_store_is_not_an_invalid_token() {
        let (pool, user) = jwt_user("jwt_store_down").await;
        let token = test_backend().issue(user.user_id().unwrap());
        let down = test_backend().with_jti_store(Arc::new(crate::auth::jti_store::DownStore));
        let r = bearer(&down, &token, None, &pool).await;
        assert!(matches!(r, Err(AuthError::Revocations(_))), "{r:?}");
        use axum::response::IntoResponse as _;
        let resp = crate::RustangoError::from(r.unwrap_err()).into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }

    /// An unsaved user gets no token: its `sub` would be 0, and a
    /// permission check would match whichever row holds id 0.
    #[test]
    fn an_unsaved_user_is_refused_a_token_not_given_sub_zero() {
        let backend = test_backend();
        let user = testkit::user();
        assert!(user.id.is_unset());
        assert!(backend.issue_for_user(&user).is_err());
        assert!(backend.issue_for_tenant_user(&user, &acme()).is_err());
    }

    /// A tenant that reuses a purged tenant's slug has a new org id: the old
    /// tenant's token, or one with no `org_id`, is refused there.
    #[tokio::test]
    async fn a_token_of_a_purged_tenant_is_refused_by_its_slug_heir() {
        let (pool, user) = jwt_user("jwt_slug_heir").await;
        let id = user.user_id().unwrap();
        let backend = test_backend();
        let heir = TenantSlug::new(2, "acme");
        let auth = |token: String| {
            let (backend, pool, heir) = (&backend, &pool, heir.clone());
            async move {
                let (mut parts, ()) = Request::builder()
                    .header("authorization", format!("Bearer {token}"))
                    .body(())
                    .unwrap()
                    .into_parts();
                parts.extensions.insert(heir);
                backend.authenticate(&parts, pool).await
            }
        };
        assert!(matches!(
            auth(backend.issue_for_tenant(id, &heir)).await,
            Ok(Some(_))
        ));
        for token in [
            backend.issue_for_tenant(id, &acme()),
            backend.issue_for_tenant_user(&user, &acme()).unwrap(),
            backend.sign_payload(&json!({
                "sub": id.get(), "exp": backend.exp(), "iat": Utc::now().timestamp(),
                "tenant": "acme",
            })),
        ] {
            let r = auth(token).await;
            assert!(matches!(r, Err(AuthError::InvalidToken)), "{r:?}");
        }
    }

    /// `with_issuer` / `with_audience` stamp the token and the backend refuses other ones.
    #[test]
    fn the_backend_requires_its_issuer_and_audience() {
        let id = UserId::new(5);
        let scope = || UserTokenScope::Unscoped;
        let strict = || test_backend().with_issuer("acme").with_audience("api");
        let token = strict().issue(id);
        assert!(strict().verify_claims(&token, scope()).is_some());
        assert!(strict()
            .with_audience("x")
            .verify_claims(&token, scope())
            .is_none());
        assert!(strict()
            .with_issuer("x")
            .verify_claims(&token, scope())
            .is_none());
        assert!(test_backend().issue(id) != token);
        assert!(strict()
            .verify_claims(&test_backend().issue(id), scope())
            .is_none());
    }

    /// An empty issuer or audience is no value: tokens stay plain.
    #[test]
    fn an_empty_issuer_or_audience_is_unset() {
        let id = UserId::new(5);
        let scope = || UserTokenScope::Unscoped;
        let blank = test_backend().with_issuer("").with_audience("");
        assert!(test_backend()
            .verify_claims(&blank.issue(id), scope())
            .is_some());
        assert!(blank
            .verify_claims(&test_backend().issue(id), scope())
            .is_some());
    }

    /// An agent token is no user credential, even when its agent id is a user's.
    #[tokio::test]
    async fn an_agent_token_is_refused_on_a_user_bearer_route() {
        let (pool, user) = jwt_user("jwt_agent_token_refused").await;
        let backend = test_backend();
        let mut claims = json!({
            "sub": user.user_id().unwrap().get(), "exp": backend.exp(),
            "iat": Utc::now().timestamp(), "typ": "access",
            "kind": jwt_lifecycle::KIND_AGENT,
        });
        let map = claims.as_object_mut().unwrap();
        jwt_lifecycle::write_tenant_claims(map, &acme());
        let r = bearer(
            &backend,
            &backend.sign_payload(&claims),
            Some("acme"),
            &pool,
        )
        .await;
        assert!(matches!(r, Err(AuthError::InvalidToken)), "{r:?}");
    }

    /// `issue` / `issue_for_tenant` tokens end on logout-all and on a password change.
    #[tokio::test]
    async fn issued_tokens_end_with_the_session() {
        let (pool, mut user) = jwt_user("jwt_issue_ends_with_session").await;
        let id = user.user_id().unwrap();
        let backend = test_backend();
        let plain = backend.issue(id);
        let bound = backend.issue_for_tenant(id, &acme());
        assert!(bearer(&backend, &plain, None, &pool)
            .await
            .unwrap()
            .is_some());
        assert!(bearer(&backend, &bound, Some("acme"), &pool)
            .await
            .unwrap()
            .is_some());
        let later = Utc::now() + chrono::Duration::seconds(5);
        for stamp in ["sessions_revoked_at", "password_changed_at"] {
            user.sessions_revoked_at = (stamp == "sessions_revoked_at").then_some(later);
            user.password_changed_at = (stamp == "password_changed_at").then_some(later);
            user.save(&pool).await.unwrap();
            let r = bearer(&backend, &plain, None, &pool).await;
            assert!(matches!(r, Err(AuthError::InvalidToken)), "{stamp}: {r:?}");
            let r = bearer(&backend, &bound, Some("acme"), &pool).await;
            assert!(matches!(r, Err(AuthError::InvalidToken)), "{stamp}: {r:?}");
        }
    }

    /// A user token minted in the second a logout-all stamped is accepted.
    #[tokio::test]
    async fn a_user_token_right_after_logout_all_is_accepted() {
        let (pool, mut user) = jwt_user("jwt_after_logout_all").await;
        let cutoff = signed_cookie::logout_cutoff_at(None, Utc::now().timestamp());
        user.sessions_revoked_at = Some(cutoff);
        user.save(&pool).await.unwrap();
        let backend = test_backend();
        for (token, tenant) in [
            (backend.issue_for_user(&user).unwrap(), None),
            (
                backend.issue_for_tenant_user(&user, &acme()).unwrap(),
                Some("acme"),
            ),
        ] {
            let r = bearer(&backend, &token, tenant, &pool).await;
            assert!(matches!(r, Ok(Some(_))), "{tenant:?}: {r:?}");
        }
    }

    /// A user-bound token also ends when the password hash changes.
    #[tokio::test]
    async fn user_bound_tokens_end_with_the_password_hash() {
        let (pool, mut user) = jwt_user("jwt_user_bound_pwf").await;
        let backend = test_backend();
        let token = backend.issue_for_tenant_user(&user, &acme()).unwrap();
        assert!(bearer(&backend, &token, Some("acme"), &pool)
            .await
            .unwrap()
            .is_some());
        user.password_hash = "$argon2id$v=19$m=19456,t=2,p=1$new$hash".into();
        user.save(&pool).await.unwrap();
        let r = bearer(&backend, &token, Some("acme"), &pool).await;
        assert!(matches!(r, Err(AuthError::InvalidToken)), "{r:?}");
    }

    /// A token with no `iat` cannot be tied to a session, so it is refused.
    #[tokio::test]
    async fn a_token_without_iat_is_refused() {
        let (pool, user) = jwt_user("jwt_token_without_iat").await;
        let backend = test_backend();
        let legacy = backend.sign_payload(&json!({
            "sub": *user.id.get().unwrap(),
            "exp": backend.exp(),
        }));
        let r = bearer(&backend, &legacy, None, &pool).await;
        assert!(matches!(r, Err(AuthError::InvalidToken)), "{r:?}");
    }

    /// A lifecycle access token ends on logout-all and on a password change.
    #[tokio::test]
    async fn a_lifecycle_token_ends_with_the_session() {
        let (pool, mut user) = jwt_user("jwt_lifecycle_ends_with_session").await;
        let store = Arc::new(InMemoryJtiStore::new());
        let backend =
            JwtBackend::new(SessionSecret::from_bytes(vec![7u8; 32])).with_jti_store(store.clone());
        let lifecycle =
            JwtLifecycle::new(SessionSecret::from_bytes(vec![7u8; 32])).with_jti_store(store);
        let access = lifecycle.issue_pair(user.user_id().unwrap()).access;
        assert!(matches!(
            bearer(&backend, &access, None, &pool).await,
            Ok(Some(_))
        ));
        let later = Utc::now() + chrono::Duration::seconds(5);
        for stamp in ["sessions_revoked_at", "password_changed_at"] {
            user.sessions_revoked_at = (stamp == "sessions_revoked_at").then_some(later);
            user.password_changed_at = (stamp == "password_changed_at").then_some(later);
            user.save(&pool).await.unwrap();
            let r = bearer(&backend, &access, None, &pool).await;
            assert!(matches!(r, Err(AuthError::InvalidToken)), "{stamp}: {r:?}");
        }
    }

    /// A refreshed lifecycle pair keeps its login's `iat`, so logout-all ends the chain.
    #[tokio::test]
    async fn a_refreshed_lifecycle_pair_ends_with_the_session() {
        let (pool, mut user) = jwt_user("jwt_lifecycle_refresh_ends").await;
        let key = || SessionSecret::from_bytes(vec![7u8; 32]);
        let store = Arc::new(InMemoryJtiStore::new());
        let backend = JwtBackend::new(key()).with_jti_store(store.clone());
        let lifecycle = JwtLifecycle::new(key()).with_jti_store(store);
        let uid = user.user_id().unwrap();
        let (first, second) = (lifecycle.issue_pair(uid), lifecycle.issue_pair(uid));
        user.sessions_revoked_at = Some(Utc::now());
        user.save(&pool).await.unwrap();
        // Refreshed in a later second than the logout-all stamp.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let refreshed = lifecycle.refresh(&first.refresh).await.expect("refresh");
        let replaced = lifecycle
            .refresh_with(&second.refresh, Map::new())
            .await
            .unwrap()
            .expect("refresh_with");
        for (name, pair) in [("refresh", refreshed), ("refresh_with", replaced)] {
            let r = bearer(&backend, &pair.access, None, &pool).await;
            assert!(matches!(r, Err(AuthError::InvalidToken)), "{name}: {r:?}");
        }
    }

    /// A lifecycle pair for `user` minted in the second a logout-all stamped is accepted.
    #[tokio::test]
    async fn a_lifecycle_pair_right_after_logout_all_is_accepted() {
        let (pool, mut user) = jwt_user("jwt_lifecycle_after_logout_all").await;
        let cutoff = signed_cookie::logout_cutoff_at(None, Utc::now().timestamp());
        user.sessions_revoked_at = Some(cutoff);
        user.save(&pool).await.unwrap();
        let key = || SessionSecret::from_bytes(vec![7u8; 32]);
        let store = Arc::new(InMemoryJtiStore::new());
        let backend = JwtBackend::new(key()).with_jti_store(store.clone());
        let lifecycle = JwtLifecycle::new(key()).with_jti_store(store);
        let none = Map::new;
        for (pair, tenant) in [
            (lifecycle.issue_pair_for_user(&user, none()).unwrap(), None),
            (
                lifecycle
                    .issue_pair_for_tenant_user(&user, &acme(), none())
                    .unwrap(),
                Some("acme"),
            ),
        ] {
            let r = bearer(&backend, &pair.access, tenant, &pool).await;
            assert!(matches!(r, Ok(Some(_))), "{tenant:?}: {r:?}");
        }
    }

    /// Every token the backend issues can be revoked.
    #[test]
    fn issued_tokens_carry_a_jti() {
        let backend = test_backend();
        let payload = crate::auth::jwt::verify(&backend.issue(UserId::new(42)), &[7u8; 32])
            .unwrap()
            .into_map();
        assert!(payload.contains_key("jti"), "{payload:?}");
    }
}
