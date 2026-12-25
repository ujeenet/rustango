//! Built-in HTTP endpoints for JWT auth (#81).
//!
//! The framework already ships every primitive needed to issue and
//! verify JWTs against the per-tenant `rustango_users` table —
//! [`crate::tenancy::jwt_lifecycle::JwtLifecycle`] for the token
//! lifecycle, `crate::tenancy::password::verify` for the Argon2id
//! check, [`crate::auth::User`] for the user row. But every
//! tenancy project re-implements the same `POST /api/auth/login`
//! handler, ~50 lines of boilerplate. This module is that handler,
//! plus the standard surface (refresh / logout / me).
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::tenancy::auth_routes::{Config, JwtAuth};
//!
//! let auth = JwtAuth::new(Config::default());
//! rustango::manage::Cli::new()
//!     .tenancy()
//!     .api(my_app::urls::api().merge(auth.router()))
//!     .run().await
//! ```
//!
//! Endpoints mounted (paths configurable via [`Config`]):
//!
//! | Method | Path                  | Body / Auth                  | Returns |
//! |--------|-----------------------|------------------------------|---------|
//! | POST   | `/api/auth/login`     | `{username, password}`       | `{access, refresh, user}` |
//! | POST   | `/api/auth/refresh`   | `{refresh}`                  | `{access, refresh}` |
//! | POST   | `/api/auth/logout`    | `Authorization: Bearer ...`  | `204` (revokes jti) |
//! | GET    | `/api/auth/me`        | `Authorization: Bearer ...`  | `{user_id, username, is_superuser}` |
//!
//! Uses the framework's own `RUSTANGO_SESSION_SECRET` as the HMAC key
//! by default — same key as the admin session cookie. Override via
//! [`Config::session_secret`] for projects that want a separate
//! signing key.

use std::sync::Arc;

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::core::tenant::TenantSlug;
use crate::sql::FetcherPool as _;
use crate::tenancy::extractors::{Tenant, TenantScope};
use crate::tenancy::jwt_lifecycle::{JwtLifecycle, UserTokenScope};
use crate::tenancy::TenantDb;

// ---------------------------------------------------------------- Config

/// Knobs for [`JwtAuth`]. All have sensible defaults; override
/// when integrating with non-default URL prefixes (#74), shorter
/// access TTLs, custom signing keys, etc.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
    /// URL prefix every endpoint mounts under. Default `/api/auth`.
    pub prefix: String,
    /// Access token lifetime in seconds. Default 900 (15 min).
    pub access_ttl_secs: i64,
    /// Refresh token lifetime in seconds. Default 7 days.
    pub refresh_ttl_secs: i64,
    /// Longest a login lasts across refreshes, in seconds. Default 30 days (#1854).
    pub refresh_absolute_ttl_secs: i64,
    /// A rotated refresh token sent again within about this many seconds
    /// (up to twice it) is a client retry: 401 without revoking the chain.
    /// Default 10; `0` treats every reuse as theft (#1854).
    pub refresh_reuse_grace_secs: i64,
    /// Refreshes one user may make per minute, per process; past it a 429.
    /// Default 30; `0` turns the limit off.
    pub refresh_per_minute: u32,
    /// HMAC signing key. `None` (default) reads from the
    /// `RUSTANGO_SESSION_SECRET` env var so the framework's own
    /// session secret is reused. Set explicitly for projects that
    /// want separate signing keys for cookie sessions vs API JWTs.
    pub session_secret: Option<Vec<u8>>,
    /// Revocation store. `None` (default) keeps revocations in the
    /// registry database of the request's tenant context, seen by every
    /// replica. [`InMemoryJtiStore`](crate::auth::jti_store::InMemoryJtiStore)
    /// is single-process: a logout there is unseen by other replicas.
    pub jti_store: Option<Arc<dyn crate::auth::jti_store::JtiStore>>,
    /// Extra claims baked into both tokens at login, on top of the
    /// `tenant` claim the router always sets. Every refresh runs
    /// it again on the user's current row.
    ///
    /// Returning a reserved name (`sub`, `exp`, `iat`, `jti`, `typ`, `iss`, `aud`, `kind`)
    /// fails the login with a 500 rather than silently dropping it;
    /// `tenant`, `org_id`, `pwf`, `sat` and `fam` are the router's own.
    pub extra_claims: Option<ClaimsHook>,
    /// `iss` written into every token and required on verify. Default none.
    pub issuer: Option<String>,
    /// `aud` written into every token and required on verify. Default none.
    pub audience: Option<String>,
    /// The sign-in page `POST {prefix}/sso/redeem` takes one-time codes
    /// from ([`crate::tenancy::sso_handoff`]). Default
    /// [`LoginPage::MEMBER`](crate::auth::sso::policy::LoginPage::MEMBER).
    #[cfg(feature = "sso")]
    pub sso_page: crate::auth::sso::policy::LoginPage,
}

#[cfg(feature = "sso")]
impl Config {
    /// Set [`Self::sso_page`].
    #[must_use]
    pub fn with_sso_page(mut self, page: crate::auth::sso::policy::LoginPage) -> Self {
        self.sso_page = page;
        self
    }
}

with_setters!(Config {
    with_prefix => prefix: String,
    with_access_ttl_secs => access_ttl_secs: i64,
    with_refresh_ttl_secs => refresh_ttl_secs: i64,
    with_refresh_absolute_ttl_secs => refresh_absolute_ttl_secs: i64,
    with_refresh_reuse_grace_secs => refresh_reuse_grace_secs: i64,
    with_refresh_per_minute => refresh_per_minute: u32,
    with_session_secret => session_secret: Option<Vec<u8>>,
    with_jti_store => jti_store: Option<Arc<dyn crate::auth::jti_store::JtiStore>>,
    with_extra_claims => extra_claims: Option<ClaimsHook>,
    with_issuer => issuer: Option<String>,
    with_audience => audience: Option<String>,
});

/// Builds the per-login custom claims for [`Config::extra_claims`].
pub type ClaimsHook =
    Arc<dyn Fn(&ClaimsContext<'_>) -> serde_json::Map<String, serde_json::Value> + Send + Sync>;

/// What the router knows about the user it just authenticated, handed
/// to [`Config::extra_claims`].
#[derive(Debug)]
#[non_exhaustive]
pub struct ClaimsContext<'a> {
    pub user_id: i64,
    pub username: &'a str,
    pub is_superuser: bool,
    /// Slug of the tenant the request resolved to.
    pub tenant_slug: &'a str,
}

// Hand-written: neither a `dyn JtiStore` nor a boxed closure is
// `Debug`, and `Config` is in enough public signatures to want it.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("prefix", &self.prefix)
            .field("access_ttl_secs", &self.access_ttl_secs)
            .field("refresh_ttl_secs", &self.refresh_ttl_secs)
            .field("refresh_absolute_ttl_secs", &self.refresh_absolute_ttl_secs)
            .field("refresh_reuse_grace_secs", &self.refresh_reuse_grace_secs)
            .field("refresh_per_minute", &self.refresh_per_minute)
            // Never the key itself — only whether one was set.
            .field("session_secret", &self.session_secret.is_some())
            .field("jti_store", &self.jti_store.is_some())
            .field("extra_claims", &self.extra_claims.is_some())
            .field("issuer", &self.issuer)
            .field("audience", &self.audience)
            .finish()
    }
}

/// The mount prefix when [`Config::prefix`] is left alone.
pub(crate) const DEFAULT_PREFIX: &str = "/api/auth";

impl Default for Config {
    fn default() -> Self {
        Self {
            prefix: DEFAULT_PREFIX.to_owned(),
            access_ttl_secs: 900,
            refresh_ttl_secs: 7 * 86400,
            refresh_absolute_ttl_secs: 30 * 86400,
            refresh_reuse_grace_secs: 10,
            refresh_per_minute: 30,
            session_secret: None,
            jti_store: None,
            extra_claims: None,
            issuer: None,
            audience: None,
            #[cfg(feature = "sso")]
            sso_page: crate::auth::sso::policy::LoginPage::MEMBER,
        }
    }
}

/// Minimum HMAC key length (bytes) accepted for JWT signing. 32 bytes
/// matches the SHA-256 block/output size and `SessionSecret`'s own
/// floor. Shorter keys — in particular the **empty** key produced when
/// `RUSTANGO_SESSION_SECRET` is unset and no explicit `session_secret`
/// is given — are publicly guessable and would let anyone forge tokens
/// (the 2026-06 authentication audit, finding C1).
const MIN_HMAC_KEY_LEN: usize = 32;

impl Config {
    #[cfg(test)]
    fn build_jwt(&self) -> JwtLifecycle {
        self.build_jwt_with(self.signing_key())
    }

    fn signing_key(&self) -> crate::auth::signed_cookie::SessionSecret {
        // `RUSTANGO_SESSION_SECRET` is base64, and this used to take the
        // raw string bytes (#1396). A 32-character base64 secret is 24
        // bytes of key — it cleared the 32-byte floor below while the
        // cookie layer, which decodes, rejected the same value. One
        // variable, two keys, and the assert measuring the wrong thing.
        let secret = match &self.session_secret {
            Some(explicit) => explicit.clone(),
            None => {
                let raw = std::env::var(crate::auth::signed_cookie::SESSION_SECRET_ENV)
                    .unwrap_or_default();
                crate::auth::signed_cookie::SessionSecret::from_b64(&raw)
                    .map(|s| s.key().to_vec())
                    .unwrap_or_default()
            }
        };
        // Fail closed: never sign JWTs with an empty / too-short key.
        // A misconfigured deployment must refuse to start rather than
        // silently mint forgeable access + refresh tokens.
        let long_enough = secret.len() >= MIN_HMAC_KEY_LEN;
        assert!(
            long_enough,
            "JWT signing key is shorter than {MIN_HMAC_KEY_LEN} bytes. Set \
             RUSTANGO_SESSION_SECRET to a base64-encoded 32+ byte value \
             (e.g. `openssl rand -base64 32`) or pass an explicit \
             auth_routes::Config::session_secret. Refusing to start with a \
             guessable key (would allow JWT forgery).",
        );
        crate::auth::signed_cookie::SessionSecret::from_bytes(secret)
    }

    fn build_jwt_with(&self, secret: crate::auth::signed_cookie::SessionSecret) -> JwtLifecycle {
        let jwt = JwtLifecycle::new(secret)
            .with_access_ttl(self.access_ttl_secs)
            .with_refresh_ttl(self.refresh_ttl_secs);
        let jwt = match &self.issuer {
            Some(iss) => jwt.with_issuer(iss),
            None => jwt,
        };
        let jwt = match &self.audience {
            Some(aud) => jwt.with_audience(aud),
            None => jwt,
        };
        match &self.jti_store {
            Some(store) => jwt.with_jti_store(Arc::clone(store)),
            None => jwt,
        }
    }

    /// Apply values from a loaded [`crate::config::JwtSettings`]
    /// section (#87 wiring, v0.29). Each field is `Option`-typed in
    /// TOML — missing keys fall through to the existing `Config`
    /// defaults (15 min access, 7 days refresh) so partial config
    /// stays forward-compatible.
    ///
    /// It reads `access_ttl_secs`, `refresh_ttl_secs`, `issuer` and `audience`.
    ///
    /// ```ignore
    /// let cfg = rustango::config::Settings::load_from_env()?;
    /// let auth = auth_routes::Config::default()
    ///     .with_jwt_settings(&cfg.auth.jwt);
    /// api.merge(auth_routes::JwtAuth::new(auth).router())
    /// ```
    #[cfg(feature = "config")]
    #[must_use]
    pub fn with_jwt_settings(mut self, s: &crate::config::JwtSettings) -> Self {
        // u64 → i64 saturating conversion. Realistic TTLs cap out
        // around 7 days (refresh) or 1h (access); the saturate path
        // only trips for absurd configs (years), which would be
        // wrong for a different reason — flag-not-fatal.
        if let Some(v) = s.access_ttl_secs {
            self.access_ttl_secs = i64::try_from(v).unwrap_or(i64::MAX);
        }
        if let Some(v) = s.refresh_ttl_secs {
            self.refresh_ttl_secs = i64::try_from(v).unwrap_or(i64::MAX);
        }
        // An empty value is no value: it would stamp and demand `""`.
        if let Some(v) = s
            .issuer
            .as_deref()
            .and_then(crate::auth::jwt::TokenIdentity::non_empty)
        {
            self.issuer = Some(v);
        }
        if let Some(v) = s
            .audience
            .as_deref()
            .and_then(crate::auth::jwt::TokenIdentity::non_empty)
        {
            self.audience = Some(v);
        }
        self
    }
}

// ---------------------------------------------------------------- The router

/// One configured JWT auth: the signing key, revocation store and claims
/// hook, shared by the router, [`require_bearer`] and
/// [`JwtAuth::verify_for_tenant`]. Cheap to clone.
///
/// Build **one** and share it: clones share one revocation store and
/// refresh rate limit.
///
/// ```no_run
/// use axum::{middleware, Router};
/// use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
///
/// # fn my_api() -> Router { Router::new() }
/// let auth = JwtAuth::new(Config::default().with_session_secret(Some(vec![7; 32])));
/// let api = my_api()
///     .layer(middleware::from_fn_with_state(auth.clone(), require_bearer))
///     .merge(auth.router());
/// ```
#[derive(Clone)]
pub struct JwtAuth(Arc<AuthState>);

struct AuthState {
    jwt: JwtLifecycle,
    /// Same key as `jwt`; fingerprints the password hash into `pwf`.
    pwf_secret: crate::auth::signed_cookie::SessionSecret,
    session_cap_secs: i64,
    reuse_grace_secs: i64,
    /// Per-user refresh buckets; `None` when the limit is off.
    refresh_limit: Option<crate::middleware::rate_limit::RateLimitLayer>,
    extra_claims: Option<ClaimsHook>,
    prefix: String,
    #[cfg(feature = "sso")]
    sso_page: crate::auth::sso::policy::LoginPage,
}

impl JwtAuth {
    /// Build from `cfg`. Panics on a signing key under 32 bytes, or on the
    /// prod tier with an in-memory `jti_store`, so a misconfigured
    /// deployment refuses to start.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        assert!(
            cfg.refresh_absolute_ttl_secs > 0,
            "auth_routes::Config::refresh_absolute_ttl_secs must be > 0; every refresh would fail",
        );
        assert!(
            cfg.refresh_reuse_grace_secs >= 0,
            "auth_routes::Config::refresh_reuse_grace_secs must be >= 0",
        );
        crate::auth::account_lockout::mark_login_mounted();
        let key = cfg.signing_key();
        let pwf_secret = key.clone();
        let jwt = cfg.build_jwt_with(key);
        crate::auth::jti_store::require_shared_store(jwt.jti_store(), "auth_routes::JwtAuth::new");
        Self(Arc::new(AuthState {
            jwt,
            pwf_secret,
            session_cap_secs: cfg.refresh_absolute_ttl_secs,
            reuse_grace_secs: cfg.refresh_reuse_grace_secs,
            refresh_limit: (cfg.refresh_per_minute > 0).then(|| {
                let minute = std::time::Duration::from_secs(60);
                crate::middleware::rate_limit::RateLimitLayer::global(
                    cfg.refresh_per_minute,
                    minute,
                )
            }),
            extra_claims: cfg.extra_claims,
            prefix: cfg.prefix,
            #[cfg(feature = "sso")]
            sso_page: cfg.sso_page,
        }))
    }

    /// The login / refresh / logout / me endpoints under `Config::prefix`,
    /// for the tenant of whichever context is mounted, on any backend.
    #[must_use]
    pub fn router(&self) -> Router<()> {
        self.routes::<TenantScope>()
    }

    /// [`Self::router`] for a `Tenant<DB>` other than the default, e.g.
    /// SQLite in a build that also enables `postgres` (#1778).
    #[must_use]
    pub fn router_for<DB>(&self) -> Router<()>
    where
        DB: TenantDb,
        Tenant<DB>: FromRequestParts<JwtAuth> + Send,
    {
        self.routes::<Tenant<DB>>()
    }

    fn routes<T: crate::tenancy::extractors::TenantArg<JwtAuth>>(&self) -> Router<()> {
        let p = &self.0.prefix;
        let router = Router::new()
            .route(&format!("{p}/login"), post(login::<T>))
            .route(&format!("{p}/refresh"), post(refresh::<T>))
            .route(&format!("{p}/logout"), post(logout::<T>))
            .route(&format!("{p}/me"), get(me::<T>));
        #[cfg(feature = "sso")]
        let router = router.route(&format!("{p}/sso/redeem"), post(sso_redeem::<T>));
        router
            .with_state(self.clone())
            // Tokens and the user's identity: no cache keeps them.
            .layer(axum::middleware::map_response(
                crate::http::vary::token_reply,
            ))
    }

    /// The lifecycle behind this auth, e.g. to mint a token in a test.
    #[must_use]
    pub fn lifecycle(&self) -> &JwtLifecycle {
        &self.0.jwt
    }

    /// Verify a Bearer token's signature, expiry, revocation AND tenant
    /// binding, then that its user is active and its session alive,
    /// returning `sub` — the same checks as [`require_bearer`].
    ///
    /// All tenants share one signing key, so the `tenant` claim is what
    /// stops a token minted on `acme` being replayed on `sju`. A token
    /// without that claim is refused, and so is an MCP agent token. The
    /// user row is read from `tenant`'s pool, so a logout or password
    /// change ends the token at once (#2118).
    /// Takes what it needs from `tenant` up front, so the future is `Send`
    /// for any `DB`, as in #1778.
    pub fn verify_for_tenant<DB: TenantDb>(
        &self,
        bearer: &str,
        tenant: &Tenant<DB>,
    ) -> impl std::future::Future<Output = Result<i64, &'static str>> + Send + 'static {
        self.0.jwt.bind_registry(tenant.registry());
        let (auth, bearer) = (self.clone(), bearer.to_owned());
        let (bound, pool) = (TenantSlug::of(&tenant.org), tenant.pool().clone());
        async move {
            const REFUSED: &str = "invalid or expired token";
            let bound = bound.ok_or("tenant has no id")?;
            match session_user_in(&auth, &bearer, &bound, &pool).await {
                Ok(Some(u)) if u.active => u.id.get().copied().ok_or(REFUSED),
                Ok(_) | Err(SessionLookup::Refused) => Err(REFUSED),
                Err(SessionLookup::Db(e)) => {
                    tracing::error!(target: "rustango::tenancy", error = %e, "verify_for_tenant: user lookup");
                    Err("user lookup failed")
                }
                Err(SessionLookup::Store(e)) => {
                    tracing::error!(target: "rustango::tenancy", error = %e, "verify_for_tenant: revocation lookup");
                    Err("revocation lookup failed")
                }
            }
        }
    }
}

/// Compile-time: `verify_for_tenant` is `Send` for a generic `DB` (#1778).
#[allow(dead_code)]
fn verify_for_tenant_is_send<DB: TenantDb>(auth: &JwtAuth, t: &Tenant<DB>) {
    fn send<T: Send>(_: T) {}
    send(auth.verify_for_tenant("", t));
}

/// Claims for a freshly issued login pair: the app's hook first, then
/// the router's own `tenant` and `org_id`.
///
/// The order is the point. `tenant` is what stops a token signed on
/// one subdomain being replayed on another, so a hook must not be able
/// to overwrite it — and a hook that tries is a mistake worth ignoring
/// rather than a request worth honouring (#1190).
fn login_claims(
    hook: Option<&ClaimsHook>,
    ctx: &ClaimsContext<'_>,
    tenant: &TenantSlug,
) -> serde_json::Map<String, serde_json::Value> {
    let mut custom = hook.map_or_else(serde_json::Map::new, |h| h(ctx));
    crate::tenancy::jwt_lifecycle::write_tenant_claims(&mut custom, tenant);
    custom
}

/// Router-owned claims that tie a refresh chain to one login (#1854).
/// `jwt.refresh` copies custom claims, so every rotation carries them.
pub(crate) struct RefreshSession {
    /// Fingerprint of the password hash at login.
    pwf: crate::auth::signed_cookie::PasswordFingerprint,
    /// Session start: the login's `iat`, for the absolute cap.
    sat: i64,
    /// Family id, revoked when a rotated token is replayed.
    pub(crate) fam: String,
    /// The session's own end, when the sign-in set one under the cap.
    sxp: Option<i64>,
}

/// What a bearer path checks a login session against (#2247).
pub(crate) struct SessionCheck<'a> {
    pub(crate) pwf_secret: &'a crate::auth::signed_cookie::SessionSecret,
    /// Where revoked families are recorded; `None` skips that check.
    pub(crate) families: Option<&'a dyn crate::auth::jti_store::JtiStore>,
    /// The absolute cap; `None` where the backend does not know it.
    pub(crate) cap_secs: Option<i64>,
}

impl RefreshSession {
    const PWF: &'static str = crate::tenancy::jwt_lifecycle::CLAIM_PWF;
    const SAT: &'static str = crate::tenancy::jwt_lifecycle::CLAIM_SAT;
    const FAM: &'static str = crate::tenancy::jwt_lifecycle::CLAIM_FAM;
    const SXP: &'static str = crate::tenancy::jwt_lifecycle::CLAIM_SXP;
    /// The claims the router writes over a hook's, with the tenant binding.
    const ROUTER_CLAIMS: [&'static str; 6] = [
        crate::tenancy::jwt_lifecycle::CLAIM_TENANT,
        crate::tenancy::jwt_lifecycle::CLAIM_ORG_ID,
        Self::PWF,
        Self::SAT,
        Self::FAM,
        Self::SXP,
    ];

    fn start(auth: &JwtAuth, user: &crate::auth::User) -> Self {
        Self::for_user(&auth.0.pwf_secret, user)
    }

    pub(crate) fn for_user(
        pwf_secret: &crate::auth::signed_cookie::SessionSecret,
        user: &crate::auth::User,
    ) -> Self {
        Self {
            pwf: crate::auth::signed_cookie::PasswordFingerprint::of(
                pwf_secret,
                &user.password_hash,
            ),
            // After the last logout, so a login in that second still refreshes (#2036).
            sat: crate::auth::signed_cookie::issued_at(user.sessions_revoked_at),
            fam: crate::tenancy::jwt_lifecycle::random_jti(),
            sxp: None,
        }
    }

    /// End the session `secs` after its start, through every refresh.
    #[cfg(feature = "sso")]
    fn lasting(mut self, secs: i64) -> Self {
        self.sxp = Some(self.sat.saturating_add(secs));
        self
    }

    pub(crate) fn write(&self, claims: &mut serde_json::Map<String, serde_json::Value>) {
        let pwf = serde_json::to_value(&self.pwf).unwrap_or_default();
        claims.insert(Self::PWF.to_owned(), pwf);
        claims.insert(Self::SAT.to_owned(), self.sat.into());
        claims.insert(Self::FAM.to_owned(), self.fam.clone().into());
        // A hook's `sxp` never stays: it is the router's.
        claims.remove(Self::SXP);
        if let Some(end) = self.sxp {
            claims.insert(Self::SXP.to_owned(), end.into());
        }
    }

    /// `None` for a token minted before these claims existed.
    pub(crate) fn read(claims: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        fn get<T: serde::de::DeserializeOwned>(
            claims: &serde_json::Map<String, serde_json::Value>,
            key: &str,
        ) -> Option<T> {
            serde_json::from_value(claims.get(key)?.clone()).ok()
        }
        Some(Self {
            pwf: get(claims, Self::PWF)?,
            sat: get(claims, Self::SAT)?,
            fam: get(claims, Self::FAM)?,
            sxp: get(claims, Self::SXP),
        })
    }

    /// The one session check every bearer path runs: family unrevoked,
    /// under the cap, and `user`'s row still admits it (#2119, #2247).
    pub(crate) async fn admits(
        &self,
        check: &SessionCheck<'_>,
        user: &crate::auth::User,
    ) -> Result<bool, crate::auth::jti_store::JtiStoreError> {
        let now = chrono::Utc::now().timestamp();
        let end = check
            .cap_secs
            .map_or(self.sxp, |cap| Some(self.ends_at(cap)));
        if end.is_some_and(|end| now >= end) {
            return Ok(false);
        }
        if let Some(store) = check.families {
            if crate::tenancy::jwt_lifecycle::family_revoked_in(store, &self.fam).await? {
                return Ok(false);
            }
        }
        Ok(crate::tenancy::session::session_survives(
            check.pwf_secret,
            &self.pwf,
            self.sat,
            &user.password_hash,
            user.password_changed_at,
            user.sessions_revoked_at,
        ))
    }

    /// When the family stops mattering: its own end or the absolute cap,
    /// whichever comes first.
    fn ends_at(&self, cap_secs: i64) -> i64 {
        let cap = self.sat.saturating_add(cap_secs);
        self.sxp.map_or(cap, |end| end.min(cap))
    }
}

impl JwtAuth {
    fn session_check(&self) -> SessionCheck<'_> {
        SessionCheck {
            pwf_secret: &self.0.pwf_secret,
            families: Some(self.0.jwt.jti_store()),
            cap_secs: Some(self.0.session_cap_secs),
        }
    }
}

/// The login pair for `user` on `tenant`: hook claims, then the router's own.
fn issue_login_pair(
    auth: &JwtAuth,
    user: &crate::auth::User,
    user_id: i64,
    tenant: &TenantSlug,
) -> Result<crate::tenancy::jwt_lifecycle::JwtTokenPair, crate::tenancy::jwt_lifecycle::JwtIssueError>
{
    issue_session_pair(
        auth,
        user,
        user_id,
        tenant,
        &RefreshSession::start(auth, user),
    )
}

/// The first pair of `session`, for `user` on `tenant`.
fn issue_session_pair(
    auth: &JwtAuth,
    user: &crate::auth::User,
    user_id: i64,
    tenant: &TenantSlug,
    session: &RefreshSession,
) -> Result<crate::tenancy::jwt_lifecycle::JwtTokenPair, crate::tenancy::jwt_lifecycle::JwtIssueError>
{
    let custom = session_claims(auth, user, user_id, tenant, session)?;
    Ok(auth.lifecycle().issue_pair_claims(user_id, &custom))
}

/// Claims for a pair of `session`, from `user`'s current row: login and
/// every refresh run the hook, so a demotion reaches the next refresh.
fn session_claims(
    auth: &JwtAuth,
    user: &crate::auth::User,
    user_id: i64,
    tenant: &TenantSlug,
    session: &RefreshSession,
) -> Result<crate::tenancy::jwt_lifecycle::CustomClaims, crate::tenancy::jwt_lifecycle::JwtIssueError>
{
    let mut custom = login_claims(
        auth.0.extra_claims.as_ref(),
        &ClaimsContext {
            user_id,
            username: &user.username,
            is_superuser: user.is_superuser,
            tenant_slug: &tenant.slug,
        },
        tenant,
    );
    // Any other reserved name came from the hook, `kind` included (a
    // non-user token). Before a refresh redeems the old token, not after.
    crate::tenancy::jwt_lifecycle::check_reserved(&custom, &RefreshSession::ROUTER_CLAIMS)?;
    session.write(&mut custom);
    Ok(crate::tenancy::jwt_lifecycle::CustomClaims::trusted(custom))
}

// ---------------------------------------------------------------- Handlers

#[derive(Deserialize)]
pub struct LoginInput {
    /// The `[auth] login_field` value; `email` is accepted as the key too.
    #[serde(alias = "email")]
    pub username: String,
    pub password: String,
    /// The authenticator code, for a user with two-factor sign-in on.
    #[serde(default)]
    pub totp_code: Option<String>,
}

/// Redacted: `{:?}` must not print the password.
impl std::fmt::Debug for LoginInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginInput")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("totp_code", &self.totp_code.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct UserBrief {
    pub user_id: i64,
    pub username: String,
    pub is_superuser: bool,
}

#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct LoginOutput {
    pub access: String,
    pub refresh: String,
    pub user: UserBrief,
}

fn login<T: Into<TenantScope>>(
    State(auth): State<JwtAuth>,
    t: T,
    ip: crate::auth::login_throttle::ClientIp,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    Json(body): Json<LoginInput>,
) -> impl std::future::Future<Output = Result<Json<LoginOutput>, Response>> + Send {
    login_in(auth, t.into(), ip, extensions, headers, body)
}

async fn login_in(
    auth: JwtAuth,
    t: TenantScope,
    ip: crate::auth::login_throttle::ClientIp,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    body: LoginInput,
) -> Result<Json<LoginOutput>, Response> {
    use crate::auth::login_throttle::{LoginDoor, LoginRefused};
    use crate::auth::User;
    use crate::orm::signals::auth::{
        meta_from_parts, send_user_logged_in, AuthFailureReason, UserLoggedInContext,
    };

    let tenant = bound_tenant(&auth, &t)?;
    let door = LoginDoor {
        source: "jwt",
        request: meta_from_parts(&extensions, &headers, Some("/auth/login")),
        tenant: Some(t.org.slug.clone()),
    };

    // Rate limits and the account lock, before the lookup (#1609). Same
    // scope as the tenant admin login, which shares the user table.
    let scope = crate::auth::login_throttle::LoginScope::Tenant(tenant.clone());
    let mut attempt = door.begin(&scope, &ip, &body.username).await?;
    let busy = |e: crate::tenancy::TenancyError| match e {
        crate::tenancy::TenancyError::Busy => LoginRefused::Busy.into_response(),
        e => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };

    let field = crate::tenancy::login_field();
    let found = crate::tenancy::find_login_user(t.pool(), field, &body.username)
        .await
        .map_err(read_failed)?;

    let Some(mut user) = found else {
        // H1: spend a verify's worth of work on the unknown-user path so
        // timing doesn't reveal whether the username exists.
        crate::tenancy::password::verify_dummy_async(&body.password)
            .await
            .map_err(busy)?;
        attempt.failed().await;
        door.failed(&body.username, AuthFailureReason::InvalidCredentials)
            .await;
        return Err(err(StatusCode::UNAUTHORIZED, "invalid credentials"));
    };
    let stored = crate::tenancy::login_key(field, &user);
    door.resolve(&mut attempt, &body.username, stored).await?;
    let uid = user
        .id
        .require()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // Verify before the active check so active vs inactive accounts take
    // the same time (audit H1).
    let outcome = crate::tenancy::password::verify_login_in(
        crate::tenancy::password::HashLane::Login,
        &body.password,
        &user.password_hash,
    )
    .await
    .map_err(busy)?;
    let ok = outcome.is_match();

    if !user.active {
        attempt.failed().await;
        door.failed(&body.username, AuthFailureReason::Inactive)
            .await;
        // Audit M4 — at the login endpoint, an inactive account must
        // look identical to an unknown user / wrong password (same 401
        // + message) so the API can't be used to enumerate accounts.
        // The Inactive signal above still records the real reason. The
        // `me` handler keeps its 403 (the caller already proved it holds
        // a valid token for this user, so it's not an enumeration vector).
        return Err(err(StatusCode::UNAUTHORIZED, "invalid credentials"));
    }
    // Only after a right password, so the refusal reads as a wrong one.
    // Its extra reads are not timing-hidden; the caller knew the password.
    let registry = crate::tenancy::middleware::session_keys(&extensions).map(|k| k.registry);
    let ok = ok
        && crate::tenancy::auth::password_login_allowed(t.pool(), registry.as_ref(), &user)
            .await
            .map_err(outage)?;
    if !ok {
        attempt.failed().await;
        door.failed(&body.username, AuthFailureReason::InvalidCredentials)
            .await;
        return Err(err(StatusCode::UNAUTHORIZED, "invalid credentials"));
    }

    // An enrolled user owes a code too, counted with the form's code step.
    #[cfg(feature = "totp")]
    let attempt = {
        use crate::tenancy::user_totp::{self, Owner};
        let owner = Owner::new(&tenant, uid);
        match user_totp::owed(t.pool(), owner).await {
            Ok(None) => attempt,
            Ok(Some(device)) => {
                match owed_code(t.pool(), owner, &device, attempt, body.totp_code.as_deref()).await
                {
                    Ok(attempt) => attempt,
                    Err(refused) => {
                        if matches!(refused, CodeRefusal::Invalid) {
                            door.failed(&body.username, AuthFailureReason::InvalidCredentials)
                                .await;
                        }
                        return Err(refused.into_response());
                    }
                }
            }
            Err(e) => {
                drop(attempt);
                return Err(outage(e));
            }
        }
    };
    attempt.succeeded().await;
    user.password_hash = crate::auth::passwords::store_upgrade(
        t.pool(),
        <User as crate::core::Model>::SCHEMA,
        uid,
        &user.password_hash,
        crate::auth::passwords::Upgrade::of(&outcome, &body.password),
    )
    .await;

    let user_id = uid;
    send_user_logged_in(UserLoggedInContext {
        source: "jwt",
        user_id,
        username: user.username.clone(),
        is_superuser: user.is_superuser,
        request: door.request,
        tenant: Some(t.org.slug.clone()),
    })
    .await;
    // Bake the resolved tenant's slug and org id into the token so a JWT
    // signed on `acme.<apex>` cannot be replayed on
    // `sju.<apex>` — even though both tenants share
    // RUSTANGO_SESSION_SECRET. Without this binding, `sub: 1`
    // means "the user with id=1", and id=1 likely exists on
    // every tenant. With the binding, verify checks the resolved
    // request's tenant slug against the claim.
    let pair = issue_login_pair(&auth, &user, user_id, &tenant)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(LoginOutput {
        access: pair.access,
        refresh: pair.refresh,
        user: UserBrief {
            user_id,
            username: user.username,
            is_superuser: user.is_superuser,
        },
    }))
}

/// Why a JWT sign-in's second factor did not pass.
#[cfg(feature = "totp")]
#[derive(Debug)]
enum CodeRefusal {
    /// No code was sent.
    Required,
    /// Wrong, or already used.
    Invalid,
    /// The database could not say; nothing was counted.
    Unchecked(crate::sql::ExecError),
}

#[cfg(feature = "totp")]
impl CodeRefusal {
    fn into_response(self) -> Response {
        use crate::http::api_errors::{ApiError, ErrorCode};
        let (code, text) = match self {
            Self::Required => (ErrorCode::TotpRequired, "a two-factor code is required"),
            Self::Invalid => (
                ErrorCode::TotpInvalid,
                "the two-factor code is wrong or was already used",
            ),
            Self::Unchecked(e) => return outage(e),
        };
        ApiError::from_code(code, text).into_response()
    }
}

/// `device` is owed a code: the attempt back once `code` is right. A wrong
/// one counts toward the tenant login lock the code form shares.
#[cfg(feature = "totp")]
async fn owed_code(
    pool: &crate::sql::Pool,
    owner: crate::tenancy::user_totp::Owner,
    device: &crate::admin::totp_store::Stored,
    attempt: crate::auth::login_throttle::LoginAttempt,
    code: Option<&str>,
) -> Result<crate::auth::login_throttle::LoginAttempt, CodeRefusal> {
    let code = code.unwrap_or("").trim();
    if code.is_empty() {
        attempt.prompted().await;
        return Err(CodeRefusal::Required);
    }
    let redeem = crate::tenancy::user_totp::redeem(pool, owner, device, code);
    let (attempt, right) = attempt
        .check_code(code, redeem)
        .await
        .map_err(CodeRefusal::Unchecked)?;
    if right {
        return Ok(attempt);
    }
    attempt
        .settle_code(
            Some(false),
            code,
            crate::auth::login_throttle::CodeStep::SignIn,
        )
        .await;
    Err(CodeRefusal::Invalid)
}

/// The code step of an SSO redeem: `None` when no device is owed, else the
/// attempt once `body.totp_code` passed. Reads the app code without spending it.
#[cfg(all(feature = "sso", feature = "totp"))]
async fn sso_code_step(
    parts: &Parts,
    body: &RedeemInput,
    page: crate::auth::sso::policy::LoginPage,
    t: &TenantScope,
    tenant: &TenantSlug,
    door: &crate::auth::login_throttle::LoginDoor,
) -> Result<Option<crate::auth::login_throttle::LoginAttempt>, Response> {
    use crate::tenancy::user_totp::{owed, Owner};
    let user = match crate::tenancy::sso_handoff::peek_app_code(parts, &body.code, page).await {
        Ok(user) => user,
        Err(e) => return Err(refused_code(door, e).await),
    };
    let uid = user
        .id
        .require()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let owner = Owner::new(tenant, uid);
    let device = match owed(t.pool(), owner).await {
        Ok(None) => return Ok(None),
        Ok(Some(device)) => device,
        Err(e) => return Err(outage(e)),
    };
    let ip = crate::auth::login_throttle::ClientIp::from_parts(&parts.extensions, &parts.headers);
    let scope = crate::auth::login_throttle::LoginScope::Tenant(tenant.clone());
    let login = crate::tenancy::login_key(crate::tenancy::login_field(), &user);
    let attempt = door.begin(&scope, &ip, login).await?;
    match owed_code(t.pool(), owner, &device, attempt, body.totp_code.as_deref()).await {
        Ok(attempt) => Ok(Some(attempt)),
        Err(refused) => {
            // A missing code is the question, not a failed login.
            if matches!(refused, CodeRefusal::Invalid) {
                let reason = crate::orm::signals::auth::AuthFailureReason::InvalidCredentials;
                door.failed(&user.username, reason).await;
            }
            Err(refused.into_response())
        }
    }
}

/// The answer to a one-time code that does not redeem, reported as a failed login.
#[cfg(feature = "sso")]
async fn refused_code(
    door: &crate::auth::login_throttle::LoginDoor,
    e: crate::tenancy::sso_handoff::HandoffError,
) -> Response {
    if matches!(
        e,
        crate::tenancy::sso_handoff::HandoffError::StoreUnavailable
    ) {
        return store_down();
    }
    tracing::warn!(target: "rustango::tenancy", error = %e, "SSO code refused");
    let reason = crate::orm::signals::auth::AuthFailureReason::InvalidCredentials;
    door.failed("", reason).await;
    err(StatusCode::UNAUTHORIZED, "invalid or expired code")
}

/// The body of `POST {prefix}/sso/redeem`.
#[cfg(feature = "sso")]
#[derive(Debug, Deserialize)]
#[non_exhaustive]
pub struct RedeemInput {
    /// The one-time code from the sign-in redirect's `#code=` fragment.
    pub code: String,
    /// The authenticator code, for a user with two-factor sign-in on.
    #[serde(default)]
    pub totp_code: Option<String>,
}

/// Trade a member SSO sign-in's one-time code for a login pair. The code
/// is single use and bound to this tenant, the router's page and the
/// browser that signed in (its cookie must come along).
#[cfg(feature = "sso")]
fn sso_redeem<T: Into<TenantScope>>(
    State(auth): State<JwtAuth>,
    t: T,
    parts: axum::http::request::Parts,
    Json(body): Json<RedeemInput>,
) -> impl std::future::Future<Output = Response> + Send {
    sso_redeem_in(auth, t.into(), parts, body)
}

#[cfg(feature = "sso")]
async fn sso_redeem_in(
    auth: JwtAuth,
    t: TenantScope,
    parts: axum::http::request::Parts,
    body: RedeemInput,
) -> Response {
    use crate::tenancy::sso_handoff::redeem_app_code;
    let tenant = match bound_tenant(&auth, &t) {
        Ok(tenant) => tenant,
        Err(resp) => return resp,
    };
    let door = crate::tenancy::sso::login_door(&t.org, "jwt_sso", &parts);
    // A device owed a code is asked for one, as the password login does,
    // before the app code is spent: a missing or wrong code keeps it.
    #[cfg(feature = "totp")]
    let attempt = match sso_code_step(&parts, &body, auth.0.sso_page, &t, &tenant, &door).await {
        Ok(attempt) => attempt,
        Err(resp) => return resp,
    };
    let signed = match redeem_app_code(&parts, &body.code, auth.0.sso_page).await {
        Ok(s) => s,
        Err(e) => return refused_code(&door, e).await,
    };
    #[cfg(feature = "totp")]
    if let Some(attempt) = attempt {
        attempt.succeeded().await;
    }
    let Some(user_id) = signed.user.id.get().copied() else {
        return err(StatusCode::UNAUTHORIZED, "invalid or expired code");
    };
    // The provider's limit bounds the login and every refresh of it.
    let cap = auth.0.session_cap_secs;
    let mut session = RefreshSession::start(&auth, &signed.user);
    let ttl = signed.session_ttl_within(cap);
    if ttl < cap {
        session = session.lasting(ttl);
    }
    let pair = match issue_session_pair(&auth, &signed.user, user_id, &tenant, &session) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    crate::orm::signals::auth::send_user_logged_in(
        crate::orm::signals::auth::UserLoggedInContext {
            source: "jwt_sso",
            user_id,
            username: signed.user.username.clone(),
            is_superuser: signed.user.is_superuser,
            request: door.request,
            tenant: Some(t.org.slug.clone()),
        },
    )
    .await;
    let mut resp = Json(LoginOutput {
        access: pair.access,
        refresh: pair.refresh,
        user: UserBrief {
            user_id,
            username: signed.user.username.clone(),
            is_superuser: signed.user.is_superuser,
        },
    })
    .into_response();
    for c in signed.clear_browser_cookie() {
        if let Ok(v) = axum::http::HeaderValue::from_str(&c) {
            resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
        }
    }
    resp
}

#[derive(Debug, Deserialize)]
pub struct RefreshInput {
    pub refresh: String,
}

#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct RefreshOutput {
    pub access: String,
    pub refresh: String,
}

/// Rotate a refresh token. Each is single use; replaying a rotated one
/// revokes the whole chain. A password change or the absolute cap
/// (`Config::refresh_absolute_ttl_secs`) also ends it (#1854).
fn refresh<T: Into<TenantScope>>(
    State(auth): State<JwtAuth>,
    t: T,
    Json(body): Json<RefreshInput>,
) -> impl std::future::Future<Output = Result<Json<RefreshOutput>, Response>> + Send {
    refresh_in(auth, t.into(), body)
}

async fn refresh_in(
    auth: JwtAuth,
    t: TenantScope,
    body: RefreshInput,
) -> Result<Json<RefreshOutput>, Response> {
    let refused = || err(StatusCode::UNAUTHORIZED, "invalid or expired refresh token");
    let tenant = bound_tenant(&auth, &t)?;
    let jwt = auth.lifecycle();
    // Revocation is checked by the rotation below; decoding without it
    // lets a replayed token be told apart and its family revoked (#1854).
    let claims = jwt.decode_refresh(&body.refresh).ok_or_else(refused)?;
    // Audit N3 — bind refresh to the resolved tenant. Without this, a
    // refresh token minted on tenant A could be POSTed to tenant B's
    // /refresh (they share the session secret) and rotated — burning A's
    // refresh token (a cross-tenant DoS / rotation oracle). Verify the
    // token's `tenant` and `org_id` claims match this tenant BEFORE rotating.
    if claims.user_id_in(UserTokenScope::Tenant(&tenant)).is_err() {
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "refresh token issued for a different tenant",
        ));
    }
    // Before any read or JTI write: a refresh loop must not grow the store.
    if let Some(limit) = &auth.0.refresh_limit {
        if let Err(retry) = limit
            .take(&format!("{}:{}", tenant.org_id, claims.sub))
            .await
        {
            return Err(crate::http::api_errors::ApiError::rate_limited_response(
                "too many token refreshes",
                retry,
            ));
        }
    }
    // Pre-#1854 tokens carry no session claims: fail closed.
    let session = RefreshSession::read(&claims.custom).ok_or_else(refused)?;
    // Audit P2 — re-check the account is still active (and exists) before
    // minting a fresh pair; #1854 — and that its session is still live.
    // Same uniform 401 as other refresh failures.
    let user = {
        use crate::auth::User;
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        let users: Vec<User> = User::objects()
            .where_(User::id.eq(claims.sub))
            .fetch(t.pool())
            .await
            .map_err(read_failed)?;
        let Some(user) = users.into_iter().next().filter(|u| u.active) else {
            return Err(refused());
        };
        if !session
            .admits(&auth.session_check(), &user)
            .await
            .map_err(outage)?
        {
            return Err(refused());
        }
        user
    };
    let custom = session_claims(&auth, &user, claims.sub, &tenant, &session)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let grace = auth.0.reuse_grace_secs;
    jwt.note_refresh_attempt(&claims.jti, grace).await;
    let pair = match jwt.refresh_with_claims(&body.refresh, &custom).await {
        Ok(Some(pair)) => pair,
        // The token may be good: the client retries, the chain lives.
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::auth_routes", error = %e, "refresh not recorded");
            return Err(not_recorded("refresh was not recorded; try again"));
        }
        Ok(None) => {
            // Already redeemed. A retry just after rotation only gets the 401;
            // a later reuse is a stolen token, so end the chain.
            if !jwt.recently_attempted(&claims.jti, grace).await {
                // A failure is logged there; this answer is a refusal anyway.
                let _ = jwt
                    .revoke_family(&session.fam, session.ends_at(auth.0.session_cap_secs))
                    .await;
            }
            return Err(refused());
        }
    };
    Ok(Json(RefreshOutput {
        access: pair.access,
        refresh: pair.refresh,
    }))
}

/// Revoke the session — the access token's `jti`, and the refresh
/// token's when the client sends it.
///
/// The refresh half matters more than it looks (#1402). Logging out used
/// to revoke only the bearer, so the refresh token survived with its full
/// seven-day life and could mint fresh access tokens indefinitely — on a
/// credential the endpoint never looked at. A user who clicks log out on
/// a borrowed device means *this session is over*, not "one of its two
/// tokens is".
///
/// The body is optional so an existing client that sends none keeps
/// working; it simply revokes less, exactly as before. Clients should
/// send `{"refresh": "…"}`.
#[derive(Debug, Deserialize)]
pub struct LogoutInput {
    /// The refresh token to revoke alongside the bearer. Optional for
    /// back-compat with clients written against the old endpoint.
    #[serde(default)]
    pub refresh: Option<String>,
}

/// The logout body, if any. One that cannot be read is kept, not refused:
/// the bearer's session ends first, then the client gets the refusal.
struct LogoutBody(Result<Option<LogoutInput>, Response>);

impl<S: Send + Sync> axum::extract::FromRequest<S> for LogoutBody {
    type Rejection = std::convert::Infallible;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        let (parts, body) = req.into_parts();
        let head = parts.clone();
        let whole = axum::extract::Request::from_parts(parts, body);
        let bytes = match axum::body::Bytes::from_request(whole, state).await {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Self(Err(err(e.status(), e.body_text())))),
        };
        // Many clients send a JSON content type on every call: no bytes is no body.
        if bytes.is_empty() {
            return Ok(Self(Ok(None)));
        }
        let whole = axum::extract::Request::from_parts(head, bytes.into());
        Ok(Self(
            match Option::<Json<LogoutInput>>::from_request(whole, state).await {
                Ok(input) => Ok(input.map(|Json(input)| input)),
                Err(e) => Err(err(e.status(), e.body_text())),
            },
        ))
    }
}

fn logout<T: Into<TenantScope>>(
    State(auth): State<JwtAuth>,
    t: T,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    bearer: Bearer,
    body: LogoutBody,
) -> impl std::future::Future<Output = Result<StatusCode, Response>> + Send {
    logout_in(auth, t.into(), extensions, headers, bearer, body)
}

async fn logout_in(
    auth: JwtAuth,
    t: TenantScope,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    bearer: Bearer,
    body: LogoutBody,
) -> Result<StatusCode, Response> {
    let jwt = auth.lifecycle();
    use crate::orm::signals::auth::{meta_from_parts, send_user_logged_out, UserLoggedOutContext};
    let tenant = bound_tenant(&auth, &t)?;
    let ours = |c: &crate::tenancy::jwt_lifecycle::JwtClaims| {
        c.user_id_in(UserTokenScope::Tenant(&tenant)).is_ok()
    };
    // Best-effort: decode the bearer to recover the user id for the
    // signal. We don't reject on verify-failure here — the revoke
    // call below still runs, and a stale/expired token logout is a
    // valid audit event in its own right.
    let claims = jwt.verify_access(&bearer.0).await;
    // Audit N3 — if the token IS valid but bound to a DIFFERENT tenant,
    // don't let this subdomain's endpoint revoke it. (An unverifiable /
    // expired token falls through to a best-effort revoke as before.)
    if let Some(c) = &claims {
        if !ours(c) {
            return Err(err(
                StatusCode::UNAUTHORIZED,
                "token issued for a different tenant",
            ));
        }
    }
    let user_id = claims.map(|c| c.sub);
    let meta = meta_from_parts(&extensions, &headers, Some("/auth/logout"));
    let (refresh, unread) = match body.0 {
        Ok(input) => (input.and_then(|i| i.refresh), None),
        Err(refusal) => (None, Some(refusal)),
    };

    // The family too, so every token of this login ends (#2119). Read from
    // any token signed for this tenant, expired or already rotated, so a
    // thief's rotated refresh dies with it (#2419).
    // A revocation the store did not record leaves the session live: say so.
    let refuse = |_| not_recorded("logout was not recorded; try again");
    for token in std::iter::once(bearer.0.as_str()).chain(refresh.as_deref()) {
        let Some(c) = jwt.decode_signed(token) else {
            continue;
        };
        if !ours(&c) {
            continue;
        }
        if let Some(session) = RefreshSession::read(&c.custom) {
            jwt.revoke_family(&session.fam, session.ends_at(auth.0.session_cap_secs))
                .await
                .map_err(refuse)?;
        }
    }

    jwt.try_revoke(&bearer.0).await.map_err(refuse)?;

    // The refresh token too, when we were given one. Revoking it is what
    // actually ends the session: the access token expires on its own in
    // minutes, the refresh token would have outlived the logout by days
    // and could mint replacements the whole time.
    //
    // Tenant-pinned the same way the bearer is, so one subdomain cannot
    // revoke another tenant's token by posting it here.
    if let Some(refresh) = refresh.as_deref() {
        let ok = match jwt.verify_refresh(refresh).await {
            Some(c) => ours(&c),
            // Unverifiable or expired: revoke best-effort, matching
            // how the bearer is treated above. A stale token being
            // logged out is still a valid thing to record.
            None => true,
        };
        if ok {
            jwt.try_revoke(refresh).await.map_err(refuse)?;
        }
    }

    send_user_logged_out(UserLoggedOutContext {
        source: "jwt",
        user_id,
        username: None,
        request: meta,
        tenant: Some(t.org.slug.clone()),
    })
    .await;
    // The session is over; the client still learns its body was not read.
    unread.map_or(Ok(StatusCode::NO_CONTENT), Err)
}

/// Return identity info for the user named in the access token's
/// `sub` claim. Hits the tenant DB for the authoritative
/// `is_superuser` and `active` flags — useful when the client wants
/// to render UI based on current state without re-querying every
/// app endpoint.
///
/// Validates the token's `tenant` claim against the resolved
/// request tenant so a JWT minted on one subdomain can't be replayed
/// against another, and refuses a token whose session has ended (#2086).
fn me<T: Into<TenantScope>>(
    State(auth): State<JwtAuth>,
    t: T,
    bearer: Bearer,
) -> impl std::future::Future<Output = Result<Json<UserBrief>, Response>> + Send {
    me_in(auth, t.into(), bearer)
}

async fn me_in(auth: JwtAuth, t: TenantScope, bearer: Bearer) -> Result<Json<UserBrief>, Response> {
    let user = session_user(&auth, &bearer.0, &t)
        .await?
        .ok_or_else(|| unauthorized("invalid or expired token"))?;

    if !user.active {
        return Err(err(StatusCode::FORBIDDEN, "account inactive"));
    }

    let user_id = user
        .id
        .require()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(UserBrief {
        user_id,
        username: user.username,
        is_superuser: user.is_superuser,
    }))
}

// ------------------------------------------------- Bearer → Principal layer

/// Require a valid, tenant-pinned access token, and publish who sent it.
///
/// This is the API counterpart of the session-cookie middleware: it turns
/// `Authorization: Bearer …` into an [`AuthenticatedUser`] and a [`Principal`]
/// in the request extensions, which is what every downstream consumer reads —
/// `ViewSet` permission gates, [`OwnedBy`] scoping, handlers taking the
/// `Principal` extractor.
///
/// What it checks, in order:
/// 1. signature, expiry, `typ = access`, and the JTI revocation list;
/// 2. the token's `tenant` claim against the resolved tenant — all tenants
///    share one signing key, so this is the only thing standing between a
///    token minted on `acme.` and a request to `globex.`;
/// 3. the user row, **read per request**, so deactivating an account, a
///    password change or a logout takes effect immediately rather than
///    whenever the access token happens to expire. Only tokens minted by
///    `/login` or `/refresh` pass: they carry the session it checks (#2086).
///
/// ```no_run
/// use axum::{middleware, Router};
/// use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
///
/// # fn api() -> Router { Router::new() }
/// let auth = JwtAuth::new(Config::default().with_session_secret(Some(vec![7; 32])));
/// let protected = api().layer(middleware::from_fn_with_state(auth, require_bearer));
/// ```
///
/// Mount it on the routes that need a user, not on `/auth/login` or
/// `/auth/refresh` — those are how a client gets a token in the first place.
///
/// [`AuthenticatedUser`]: crate::auth::AuthenticatedUser
/// [`Principal`]: crate::auth::Principal
/// [`OwnedBy`]: crate::api::viewset::OwnedBy
///
/// It serves the tenant of whichever context is mounted, on any backend.
pub fn require_bearer(
    State(auth): State<JwtAuth>,
    t: TenantScope,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl std::future::Future<Output = Response> + Send {
    bearer_in(auth, t, req, next)
}

/// [`require_bearer`] for a `Tenant<DB>` other than the default (#1778).
pub fn require_bearer_for<DB: TenantDb>(
    State(auth): State<JwtAuth>,
    t: Tenant<DB>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl std::future::Future<Output = Response> + Send {
    bearer_in(auth, t.into(), req, next)
}

async fn bearer_in(
    auth: JwtAuth,
    t: TenantScope,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(token) = crate::auth::bearer::token(req.headers()) else {
        return missing_bearer();
    };
    // As `require_auth`: an outer layer bound to another tenant is refused.
    if let Some(routed) = crate::core::tenant::TenantSlug::of(&t.org) {
        if let Err(resp) =
            crate::tenancy::middleware::refuse_other_binding(req.extensions(), &routed)
        {
            return resp;
        }
    }

    let user = match session_user(&auth, token, &t).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let Some(user) = user.filter(|u| u.active) else {
        // Deleted or deactivated between mint and use. Same body as a bad
        // token: whether an account exists is not a fact this endpoint owes.
        return unauthorized("invalid or expired token");
    };

    let (Ok(authed), Some(tenant)) = (
        crate::auth::AuthenticatedUser::of(&user),
        crate::core::tenant::TenantSlug::of(&t.org),
    ) else {
        return unauthorized("invalid or expired token");
    };
    let principal = crate::auth::Principal::user(authed.id())
        .superuser(authed.is_superuser())
        .tenant(tenant.clone());
    req.extensions_mut().insert(authed);
    req.extensions_mut().insert(principal);
    // As `require_auth` does: layers further in read the bound tenant from it.
    req.extensions_mut().insert(tenant);
    next.run(req).await
}

/// The user a tenant access token acts as. `Ok(None)` when the row is gone
/// or the token's session has ended: a logout or password change (#2086).
async fn session_user(
    auth: &JwtAuth,
    token: &str,
    t: &TenantScope,
) -> Result<Option<crate::auth::User>, Response> {
    // The reason is deliberately not echoed: "expired" vs "wrong tenant"
    // vs "revoked" tells a prober which of those they achieved.
    session_user_in(auth, token, &bound_tenant(auth, t)?, t.pool())
        .await
        .map_err(|e| match e {
            SessionLookup::Refused => unauthorized("invalid or expired token"),
            SessionLookup::Db(e) => read_failed(e),
            SessionLookup::Store(e) => outage(e),
        })
}

/// Why [`session_user_in`] found no user to act as.
enum SessionLookup {
    Refused,
    Db(crate::sql::ExecError),
    /// The revocation store did not answer: not a bad token.
    Store(crate::auth::jti_store::JtiStoreError),
}

async fn session_user_in(
    auth: &JwtAuth,
    token: &str,
    tenant: &TenantSlug,
    pool: &crate::sql::Pool,
) -> Result<Option<crate::auth::User>, SessionLookup> {
    let claims = auth
        .0
        .jwt
        .decode_access(token)
        .ok_or(SessionLookup::Refused)?;
    let user_id = claims
        .user_id_in(UserTokenScope::Tenant(tenant))
        .map_err(|_| SessionLookup::Refused)?;
    let session = RefreshSession::read(&claims.custom);
    // The token and its family in one registry lookup.
    if crate::tenancy::jwt_lifecycle::revoked_in(
        auth.0.jwt.jti_store(),
        Some(&claims.jti),
        session.as_ref().map(|s| s.fam.as_str()),
    )
    .await
    .map_err(SessionLookup::Store)?
    {
        return Err(SessionLookup::Refused);
    }
    // Tokens the login route did not mint carry no session: fail closed.
    let Some(session) = session else {
        return Ok(None);
    };
    let users: Vec<crate::auth::User> = crate::auth::User::objects()
        .filter("id", user_id)
        .fetch(pool)
        .await
        .map_err(SessionLookup::Db)?;
    let Some(user) = users.into_iter().next() else {
        return Ok(None);
    };
    let check = SessionCheck {
        families: None,
        ..auth.session_check()
    };
    let admitted = session
        .admits(&check, &user)
        .await
        .map_err(SessionLookup::Store)?;
    Ok(admitted.then_some(user))
}

/// The resolved tenant tokens bind to; a 500 for an org with no id.
/// Every handler starts here, so it also binds the default JTI store.
fn bound_tenant(auth: &JwtAuth, t: &TenantScope) -> Result<TenantSlug, Response> {
    auth.0.jwt.bind_registry(t.registry());
    TenantSlug::of(&t.org).ok_or_else(|| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format_args!("tenant {} has no id", t.org.slug),
        )
    })
}

/// A 401 for a token that was sent and refused.
fn unauthorized(msg: &'static str) -> Response {
    crate::auth::bearer::challenge(
        err(StatusCode::UNAUTHORIZED, msg),
        crate::auth::bearer::Sent::BadToken,
    )
}

/// A 401 for a request with no bearer token.
fn missing_bearer() -> Response {
    crate::auth::bearer::challenge(
        err(StatusCode::UNAUTHORIZED, "missing Bearer token"),
        crate::auth::bearer::Sent::Nothing,
    )
}

/// `Retry-After` on a write the JTI store did not record.
const STORE_RETRY_SECS: u64 = 5;

/// 503 with `Retry-After`: the JTI store did not record a write.
fn not_recorded(message: &'static str) -> Response {
    crate::http::api_errors::ApiError::unavailable(message, STORE_RETRY_SECS).into_response()
}

/// 503 with `Retry-After`: a lookup the sign-in needs failed; logged.
fn outage(cause: impl std::fmt::Display) -> Response {
    crate::http::api_errors::ApiError::outage("auth_routes", cause).into_response()
}

/// 503 with `Retry-After`: the store of one-time codes did not answer.
#[cfg(feature = "sso")]
fn store_down() -> Response {
    crate::http::api_errors::ApiError::unavailable("try again later", 1).into_response()
}

/// A failed read of the tenant's data: the extractors' `503` for an outage.
fn read_failed(e: crate::sql::ExecError) -> Response {
    crate::tenancy::extractors::TenantRejection::from(crate::tenancy::TenancyError::from(e))
        .into_response()
}

/// An `ApiError` body; a 5xx cause is logged, not sent.
fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    crate::http::api_errors::ApiError::logged(status, "auth_routes", msg).into_response()
}

// ---------------------------------------------------------------- Bearer

/// Extracts the raw bearer token from the `Authorization` header.
/// Rejects with 401 when missing or malformed. Distinct from
/// [`crate::tenancy::auth_backends::JwtBackend`] — that backend
/// looks the user row up against a `PgPool` (single-tenant); this
/// extractor just pulls the token string and lets handlers do the
/// per-tenant lookup themselves via [`Tenant`].
pub struct Bearer(pub String);

impl<S: Send + Sync> FromRequestParts<S> for Bearer {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        crate::auth::bearer::token(&parts.headers)
            .map(|t| Bearer(t.to_owned()))
            .ok_or_else(missing_bearer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `testkit::org()` with an id, as a registry row has.
    fn org() -> crate::core::tenant::Org {
        crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Set(1);
        })
    }

    fn tenant() -> TenantSlug {
        TenantSlug::of(&org()).unwrap()
    }

    #[test]
    fn login_input_debug_hides_the_password() {
        let i = LoginInput {
            username: "alice".into(),
            password: "hunter2-pw".into(),
            totp_code: Some("246810".into()),
        };
        let s = format!("{i:?}");
        assert!(s.contains("alice") && !s.contains("hunter2-pw"), "{s}");
        assert!(!s.contains("246810"), "{s}");
    }

    #[test]
    fn config_default_paths_match_documentation() {
        let cfg = Config::default();
        assert_eq!(cfg.prefix, "/api/auth");
        assert_eq!(cfg.access_ttl_secs, 900);
        assert_eq!(cfg.refresh_ttl_secs, 7 * 86400);
        assert!(cfg.session_secret.is_none());
    }

    /// The claims hook reaches the token, and the router's `tenant`
    /// binding survives a hook that tries to replace it (#1190).
    #[test]
    fn the_claims_hook_adds_claims_but_cannot_rewrite_tenant() {
        let ctx = ClaimsContext {
            user_id: 7,
            username: "alice",
            is_superuser: false,
            tenant_slug: "acme",
        };

        // No hook: the tenant binding alone.
        let plain = login_claims(None, &ctx, &tenant());
        assert_eq!(plain.get("tenant").and_then(|v| v.as_str()), Some("acme"));
        assert_eq!(
            plain.get("org_id").and_then(serde_json::Value::as_i64),
            Some(1)
        );
        assert_eq!(plain.len(), 2);

        // A hook adding its own claims — the case the issue was filed
        // for (`fam` is a token family, for replay detection).
        let hook: ClaimsHook = Arc::new(|c: &ClaimsContext<'_>| {
            let mut m = serde_json::Map::new();
            m.insert("fam".into(), serde_json::Value::String("f-1".into()));
            m.insert("su".into(), serde_json::Value::Bool(c.is_superuser));
            m.insert(
                "who".into(),
                serde_json::Value::String(c.username.to_owned()),
            );
            m
        });
        let out = login_claims(Some(&hook), &ctx, &tenant());
        assert_eq!(out.get("fam").and_then(|v| v.as_str()), Some("f-1"));
        assert_eq!(
            out.get("su").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert_eq!(out.get("who").and_then(|v| v.as_str()), Some("alice"));
        assert_eq!(out.get("tenant").and_then(|v| v.as_str()), Some("acme"));

        // A hook that tries to forge a different tenant loses.
        let evil: ClaimsHook = Arc::new(|_: &ClaimsContext<'_>| {
            let mut m = serde_json::Map::new();
            m.insert("tenant".into(), serde_json::Value::String("victim".into()));
            m.insert("org_id".into(), 99.into());
            m
        });
        let out = login_claims(Some(&evil), &ctx, &tenant());
        assert_eq!(
            out.get("tenant").and_then(|v| v.as_str()),
            Some("acme"),
            "the router's tenant binding must win — it is what stops \
             cross-subdomain replay"
        );
        assert_eq!(
            out.get("org_id").and_then(serde_json::Value::as_i64),
            Some(1)
        );
    }

    /// A tenant that reuses a purged tenant's slug gets a new org id. The old
    /// tenant's login pair, or one with no `org_id`, is refused on every path.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_purged_tenants_tokens_are_refused_by_its_slug_heir() {
        let (auth, pool, user) = verify_env("jwt_slug_heir").await;
        let id = *user.id.get().unwrap();
        let heir = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Set(2);
        });
        let t = Tenant::for_test_sqlite(heir.clone(), pool.as_sqlite().unwrap().clone());
        let scope = || TenantScope::for_test(heir.clone(), pool.clone());
        let unbound = {
            let mut c = session_claims(
                &auth,
                &user,
                id,
                &tenant(),
                &RefreshSession::start(&auth, &user),
            )
            .unwrap()
            .into_map();
            c.remove("org_id");
            auth.lifecycle()
                .issue_pair_claims(id, &crate::tenancy::jwt_lifecycle::CustomClaims::trusted(c))
        };
        let own = issue_login_pair(&auth, &user, id, &TenantSlug::of(&heir).unwrap()).unwrap();
        assert_eq!(auth.verify_for_tenant(&own.access, &t).await, Ok(id));
        for pair in [
            issue_login_pair(&auth, &user, id, &tenant()).unwrap(),
            unbound,
        ] {
            assert!(
                auth.verify_for_tenant(&pair.access, &t).await.is_err(),
                "bearer"
            );
            assert!(
                me_in(auth.clone(), scope(), Bearer(pair.access.clone()))
                    .await
                    .is_err(),
                "me"
            );
            let body = RefreshInput {
                refresh: pair.refresh.clone(),
            };
            assert!(
                refresh_in(auth.clone(), scope(), body).await.is_err(),
                "refresh"
            );
            // Logout on the heir must not revoke the old tenant's tokens.
            let out = LogoutInput {
                refresh: Some(pair.refresh.clone()),
            };
            let _ = logout_in(
                auth.clone(),
                scope(),
                axum::http::Extensions::new(),
                axum::http::HeaderMap::new(),
                Bearer(pair.access.clone()),
                LogoutBody(Ok(Some(out))),
            )
            .await;
            assert!(
                auth.lifecycle().verify_access(&pair.access).await.is_some(),
                "logout"
            );
        }
    }

    /// A JTI store that records nothing: every write fails.
    #[cfg(feature = "sqlite")]
    struct FailingStore;

    #[cfg(feature = "sqlite")]
    impl crate::auth::jti_store::JtiStore for FailingStore {
        fn is_used<'a>(
            &'a self,
            _: &'a str,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async { Ok(false) })
        }
        fn mark_used<'a>(
            &'a self,
            _: &'a str,
            _: i64,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async { Err(crate::auth::jti_store::JtiStoreError::new("write failed")) })
        }
    }

    /// On the prod tier an in-memory revocation store does not build.
    #[test]
    fn an_in_memory_jti_store_does_not_build_on_prod() {
        let mut env = crate::error::test_env::lock();
        let build = || {
            std::panic::catch_unwind(|| {
                JwtAuth::new(Config {
                    session_secret: Some(vec![7; 32]),
                    jti_store: Some(Arc::new(crate::auth::jti_store::InMemoryJtiStore::new())),
                    ..Config::default()
                })
            })
        };
        env.set("RUSTANGO_ENV", "prod");
        let err = build().err().expect("refused on prod");
        let msg = err.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("JWT revocation store"), "{msg}");
        env.set("RUSTANGO_ENV", "dev");
        assert!(build().is_ok());
    }

    /// A logout the JTI store did not record answers 503, not 204: the
    /// token stays valid, so the client must not think it logged out.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_logout_the_store_did_not_record_fails() {
        let (_, pool, user) = verify_env("jwt_logout_store_fails").await;
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            jti_store: Some(Arc::new(FailingStore)),
            ..Config::default()
        });
        let id = *user.id.get().unwrap();
        let pair = issue_login_pair(&auth, &user, id, &tenant()).unwrap();
        assert_eq!(
            auth.lifecycle().try_revoke(&pair.access).await,
            Err(crate::tenancy::jwt_lifecycle::RevokeFailed)
        );
        assert!(!auth.lifecycle().revoke(&pair.access).await);
        let out = LogoutInput {
            refresh: Some(pair.refresh.clone()),
        };
        let resp = logout_in(
            auth.clone(),
            TenantScope::for_test(org(), pool.clone()),
            axum::http::Extensions::new(),
            axum::http::HeaderMap::new(),
            Bearer(pair.access.clone()),
            LogoutBody(Ok(Some(out))),
        )
        .await;
        let Err(resp) = resp else {
            panic!("logout answered success");
        };
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[axum::http::header::RETRY_AFTER], "5");
    }

    /// Reads work, writes fail; a family revocation is recorded so a test sees it.
    #[cfg(feature = "sqlite")]
    struct WritesFailStore(std::sync::Mutex<Vec<String>>);

    #[cfg(feature = "sqlite")]
    impl crate::auth::jti_store::JtiStore for WritesFailStore {
        fn is_used<'a>(
            &'a self,
            _: &'a str,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async { Ok(false) })
        }
        fn mark_used<'a>(
            &'a self,
            key: &'a str,
            _: i64,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async move {
                if key.starts_with("fam:") {
                    self.0.lock().unwrap().push(key.to_owned());
                    return Ok(true);
                }
                Err(crate::auth::jti_store::JtiStoreError::new("write failed"))
            })
        }
    }

    /// A refresh the store could not record is a 503, and its family lives.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_refresh_the_store_could_not_record_answers_503() {
        let store = Arc::new(WritesFailStore(Default::default()));
        let (auth, pool, user) = refresh_env_cfg(Config {
            jti_store: Some(store.clone()),
            ..Config::default()
        })
        .await;
        let body = RefreshInput {
            refresh: login(&auth, &user),
        };
        let resp = refresh_in(auth, TenantScope::for_test(org(), pool), body).await;
        let Err(resp) = resp else {
            panic!("refresh answered success");
        };
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().contains_key(axum::http::header::RETRY_AFTER));
        assert!(store.0.lock().unwrap().is_empty(), "the family was revoked");
    }

    /// With the revocation store down a good token is a 503, not a 401: a
    /// client drops its token on a 401. It is still refused.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_good_token_answers_503_while_the_revocation_store_is_down() {
        let (up, pool, user) = refresh_env_cfg(Config::default()).await;
        let id = *user.id.get().unwrap();
        let pair = issue_login_pair(&up, &user, id, &tenant()).unwrap();
        let down = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            jti_store: Some(Arc::new(crate::auth::jti_store::DownStore)),
            ..Config::default()
        });
        let t = || TenantScope::for_test(org(), pool.clone());
        let Err(resp) = session_user(&down, &pair.access, &t()).await else {
            panic!("let through without a revocation check");
        };
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().contains_key(axum::http::header::RETRY_AFTER));
        let body = RefreshInput {
            refresh: pair.refresh.clone(),
        };
        let Err(resp) = refresh_in(down.clone(), t(), body).await else {
            panic!("refreshed without a revocation check");
        };
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        // A forged token stays a 401.
        let Err(resp) = session_user(&down, "a.b.c", &t()).await else {
            panic!("a forged token was let through");
        };
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // The same token works with the store back.
        assert!(matches!(
            session_user(&up, &pair.access, &t()).await,
            Ok(Some(_))
        ));
    }

    /// Like Redis `SET NX EX`: a TTL of zero or less is refused, nothing stored.
    #[cfg(feature = "sqlite")]
    struct TtlStore(std::sync::Mutex<std::collections::HashSet<String>>);

    #[cfg(feature = "sqlite")]
    impl crate::auth::jti_store::JtiStore for TtlStore {
        fn is_used<'a>(
            &'a self,
            k: &'a str,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async move { Ok(self.0.lock().unwrap().contains(k)) })
        }
        fn mark_used<'a>(
            &'a self,
            k: &'a str,
            exp: i64,
        ) -> crate::auth::jti_store::JtiFuture<
            'a,
            Result<bool, crate::auth::jti_store::JtiStoreError>,
        > {
            Box::pin(async move {
                if exp <= chrono::Utc::now().timestamp() {
                    return Err(crate::auth::jti_store::JtiStoreError::new(
                        "TTL must be positive",
                    ));
                }
                Ok(self.0.lock().unwrap().insert(k.to_owned()))
            })
        }
    }

    /// Logging out with an expired token succeeds on a TTL store: a dead
    /// token needs no entry, so the refused zero TTL is not a failure.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn logout_with_an_expired_token_succeeds_on_a_ttl_store() {
        let (_, pool, user) = verify_env("jwt_logout_ttl_store").await;
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            jti_store: Some(Arc::new(TtlStore(Default::default()))),
            access_ttl_secs: 1,
            ..Config::default()
        });
        let id = *user.id.get().unwrap();
        let pair = issue_login_pair(&auth, &user, id, &tenant()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert_eq!(auth.lifecycle().try_revoke(&pair.access).await, Ok(true));
        let resp = logout_in(
            auth.clone(),
            TenantScope::for_test(org(), pool.clone()),
            axum::http::Extensions::new(),
            axum::http::HeaderMap::new(),
            Bearer(pair.access.clone()),
            LogoutBody(Ok(None)),
        )
        .await;
        assert!(resp.is_ok(), "logout with an expired token failed");
    }

    /// A custom store reaches the lifecycle the router hands its
    /// handlers, rather than being dropped on the floor (#1190).
    #[tokio::test]
    async fn a_custom_jti_store_is_installed() {
        use crate::auth::jti_store::{JtiFuture, JtiStore, JtiStoreError};

        #[derive(Default)]
        struct MarkerStore(std::sync::atomic::AtomicUsize);
        impl JtiStore for MarkerStore {
            fn is_used<'a>(&'a self, _jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { Ok(false) })
            }
            fn mark_used<'a>(
                &'a self,
                _jti: &'a str,
                _exp_unix: i64,
            ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { Ok(true) })
            }
        }

        let store = Arc::new(MarkerStore::default());
        let cfg = Config {
            session_secret: Some(b"a-test-signing-key-of-32-bytes!!".to_vec()),
            jti_store: Some(store.clone()),
            ..Config::default()
        };
        let jwt = cfg.build_jwt();
        let pair = jwt.issue_pair(crate::core::UserId::new(1));

        // Revoking goes through the store we installed. Against the
        // default in-memory store this counter stays at 0.
        jwt.revoke(&pair.access).await;
        assert!(
            store.0.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the configured JtiStore must be the one the lifecycle uses"
        );
    }

    /// A `Tenant` for `testkit::org()` over `pool`, for `verify_for_tenant`.
    #[cfg(feature = "sqlite")]
    async fn sqlite_tenant(pool: &crate::sql::Pool) -> Tenant<sqlx::Sqlite> {
        Tenant::for_test_sqlite(org(), pool.as_sqlite().unwrap().clone())
    }

    /// A shared in-memory SQLite, so the held `Tenant` conn and the pool agree.
    #[cfg(feature = "sqlite")]
    async fn verify_env(name: &str) -> (JwtAuth, crate::sql::Pool, crate::auth::User) {
        let url = format!("sqlite:file:{name}?mode=memory&cache=shared");
        let pool = crate::sql::Pool::connect(&url).await.unwrap();
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<crate::tenancy::UsedJti>(&pool)
            .await
            .unwrap();
        let mut user = crate::testkit::user();
        user.insert(&pool).await.unwrap();
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            ..Config::default()
        });
        (auth, pool, user)
    }

    #[cfg(feature = "sqlite")]
    fn login_access(auth: &JwtAuth, user: &crate::auth::User) -> String {
        let id = user.id.get().copied().unwrap();
        issue_login_pair(auth, user, id, &tenant()).unwrap().access
    }

    /// Two configs stay two. Under the old `OnceLock` the first one's key
    /// signed for both, so B accepted A's token (#1190).
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn each_jwt_auth_keeps_its_own_key() {
        let (a, pool, user) = verify_env("jwt_own_key_1190").await;
        let b = JwtAuth::new(Config {
            session_secret: Some(b"key-b-key-b-key-b-key-b-key-b-32".to_vec()),
            ..Config::default()
        });
        let t = sqlite_tenant(&pool).await;
        let token = login_access(&a, &user);

        assert_eq!(
            a.verify_for_tenant(&token, &t).await,
            Ok(*user.id.get().unwrap())
        );
        assert!(b.verify_for_tenant(&token, &t).await.is_err());
    }

    /// The tenant's database is down: a `503`, as the extractors answer.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_token_read_during_an_outage_is_a_503() {
        let (auth, pool, user) = verify_env("jwt_outage").await;
        let token = login_access(&auth, &user);
        let scope = TenantScope::from(sqlite_tenant(&pool).await);
        // The user's row cannot be read; the revocation store still can.
        crate::sql::raw_execute_pool("DROP TABLE rustango_users", Vec::new(), &pool)
            .await
            .unwrap();
        let res = session_user(&auth, &token, &scope).await.unwrap_err();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// #1848 — an MCP agent token from the same lifecycle is not a user bearer.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_agent_token_is_not_a_user_bearer() {
        let (auth, pool, user) = verify_env("jwt_agent_1848").await;
        let t = sqlite_tenant(&pool).await;
        let mut custom = serde_json::Map::new();
        custom.insert("tenant".into(), org().slug.into());
        custom.insert("kind".into(), "agent".into());
        let id = *user.id.get().unwrap();
        let token = auth.lifecycle().issue_access_claims(
            id,
            &crate::tenancy::jwt_lifecycle::CustomClaims::trusted(custom),
        );

        assert!(auth.verify_for_tenant(&token, &t).await.is_err());
    }

    /// #2118 — a logout or a password change ends a token for `verify_for_tenant` too.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn verify_for_tenant_refuses_an_ended_session() {
        let (auth, pool, mut user) = verify_env("jwt_verify_2118").await;
        let t = sqlite_tenant(&pool).await;
        let id = *user.id.get().unwrap();

        let token = login_access(&auth, &user);
        assert_eq!(auth.verify_for_tenant(&token, &t).await, Ok(id));
        user.password_hash = "$argon2id$changed".into();
        user.save(&pool).await.unwrap();
        assert!(
            auth.verify_for_tenant(&token, &t).await.is_err(),
            "password change"
        );

        let token = login_access(&auth, &user);
        assert_eq!(auth.verify_for_tenant(&token, &t).await, Ok(id));
        crate::auth::signed_cookie::revoke_sessions::<crate::auth::User>(&pool, id, None, 0)
            .await
            .unwrap();
        assert!(auth.verify_for_tenant(&token, &t).await.is_err(), "logout");
    }

    /// #2118 review — a deactivated user's token is refused.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn verify_for_tenant_refuses_an_inactive_user() {
        let (auth, pool, mut user) = verify_env("jwt_verify_inactive_2118").await;
        let t = sqlite_tenant(&pool).await;
        let token = login_access(&auth, &user);
        assert!(auth.verify_for_tenant(&token, &t).await.is_ok());
        user.active = false;
        user.save(&pool).await.unwrap();
        assert_eq!(
            auth.verify_for_tenant(&token, &t).await,
            Err("invalid or expired token")
        );
    }

    /// A tenant pool with one user, and a `JwtAuth` capped at `cap` seconds.
    #[cfg(feature = "sqlite")]
    async fn refresh_env(cap: i64) -> (JwtAuth, crate::sql::Pool, crate::auth::User) {
        refresh_env_with(cap, 0).await
    }

    #[cfg(feature = "sqlite")]
    async fn refresh_env_with(
        cap: i64,
        grace: i64,
    ) -> (JwtAuth, crate::sql::Pool, crate::auth::User) {
        refresh_env_cfg(Config {
            refresh_absolute_ttl_secs: cap,
            refresh_reuse_grace_secs: grace,
            ..Config::default()
        })
        .await
    }

    /// [`refresh_env`] with `cfg`; the signing key is set here.
    #[cfg(feature = "sqlite")]
    async fn refresh_env_cfg(cfg: Config) -> (JwtAuth, crate::sql::Pool, crate::auth::User) {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<crate::tenancy::UsedJti>(&pool)
            .await
            .unwrap();
        let mut user = crate::auth::User {
            password_hash: "$argon2id$old".into(),
            ..crate::testkit::user()
        };
        user.insert(&pool).await.unwrap();
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            ..cfg
        });
        (auth, pool, user)
    }

    /// Refreshes past the per-user limit get a 429; with no limit all pass.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn refreshes_past_the_limit_are_throttled() {
        for (limit, passed) in [(3, 3), (0, 5)] {
            let (auth, pool, user) = refresh_env_cfg(Config {
                refresh_per_minute: limit,
                ..Config::default()
            })
            .await;
            let mut token = login(&auth, &user);
            for i in 0..5 {
                let scope = TenantScope::for_test(org(), pool.clone());
                let body = RefreshInput {
                    refresh: token.clone(),
                };
                match refresh_in(auth.clone(), scope, body).await {
                    Ok(Json(pair)) => {
                        assert!(i < passed, "refresh {i} passed the limit {limit}");
                        token = pair.refresh;
                    }
                    Err(r) => {
                        assert!(i >= passed, "refresh {i} refused under the limit {limit}");
                        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
                        assert!(r.headers().contains_key(axum::http::header::RETRY_AFTER));
                    }
                }
            }
        }
    }

    #[cfg(feature = "sqlite")]
    async fn rotate(auth: &JwtAuth, pool: &crate::sql::Pool, refresh: &str) -> Option<String> {
        let scope = TenantScope::for_test(org(), pool.clone());
        let body = RefreshInput {
            refresh: refresh.to_owned(),
        };
        refresh_in(auth.clone(), scope, body)
            .await
            .ok()
            .map(|Json(p)| p.refresh)
    }

    #[cfg(feature = "sqlite")]
    fn login(auth: &JwtAuth, user: &crate::auth::User) -> String {
        let id = user.id.get().copied().unwrap();
        issue_login_pair(auth, user, id, &tenant()).unwrap().refresh
    }

    /// #1854 — a password change ends the refresh chain.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_password_change_ends_the_refresh_chain() {
        let (auth, pool, mut user) = refresh_env(3600).await;
        let first = login(&auth, &user);
        let second = rotate(&auth, &pool, &first).await.expect("rotates before");

        user.password_hash = "$argon2id$new".into();
        user.save(&pool).await.unwrap();

        assert_eq!(rotate(&auth, &pool, &second).await, None);
    }

    /// A login refresh token with no `iat`, as before 0.95, is refused: log in again.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_refresh_token_without_iat_is_refused() {
        let (auth, pool, user) = refresh_env(3600).await;
        let key = [7u8; 32];
        let mut claims = crate::auth::jwt::verify(&login(&auth, &user), &key)
            .unwrap()
            .into_map();
        let resign = |claims: &serde_json::Map<String, serde_json::Value>| {
            let claims = crate::auth::jwt::Claims::from_map(claims.clone());
            crate::auth::jwt::encode(&claims, &key).unwrap()
        };
        assert!(rotate(&auth, &pool, &resign(&claims)).await.is_some());
        claims.insert("jti".into(), "pre-iat".into());
        claims.remove("iat");
        assert_eq!(rotate(&auth, &pool, &resign(&claims)).await, None);
    }

    /// #2036 — a logout's cut-off ends refresh chains started before it.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_logout_ends_the_refresh_chain() {
        let (auth, pool, mut user) = refresh_env(3600).await;
        let first = login(&auth, &user);
        let second = rotate(&auth, &pool, &first).await.expect("rotates before");

        let id = user.id.get().copied().unwrap();
        crate::auth::signed_cookie::revoke_sessions::<crate::auth::User>(&pool, id, None, 0)
            .await
            .unwrap();
        assert_eq!(rotate(&auth, &pool, &second).await, None, "chain ended");

        // A login right after the logout, even in its second, refreshes.
        user = crate::auth::User::objects()
            .filter("id", id)
            .fetch(&pool)
            .await
            .unwrap()
            .remove(0);
        let fresh = login(&auth, &user);
        assert!(rotate(&auth, &pool, &fresh).await.is_some());
    }

    /// #1854 — the cap counts from login, not from the last rotation.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_absolute_cap_survives_rotation() {
        let (auth, pool, user) = refresh_env(2).await;
        let first = login(&auth, &user);
        let second = rotate(&auth, &pool, &first)
            .await
            .expect("rotates inside the cap");

        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert_eq!(rotate(&auth, &pool, &second).await, None);
    }

    /// #1854 — replaying a rotated token revokes the chain it belongs to.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn replaying_a_rotated_token_revokes_the_family() {
        let (auth, pool, user) = refresh_env(3600).await;
        let first = login(&auth, &user);
        let second = rotate(&auth, &pool, &first).await.expect("rotates");

        assert_eq!(rotate(&auth, &pool, &first).await, None, "replay refused");
        assert_eq!(rotate(&auth, &pool, &second).await, None, "chain revoked");

        let other = login(&auth, &user);
        assert!(
            rotate(&auth, &pool, &other).await.is_some(),
            "other logins live"
        );
    }

    /// Review of #1854 — a retry of a just-rotated token keeps the chain alive.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_retry_inside_the_grace_window_keeps_the_family() {
        let (auth, pool, user) = refresh_env_with(3600, 10).await;
        let first = login(&auth, &user);
        let second = rotate(&auth, &pool, &first).await.expect("rotates");

        assert_eq!(rotate(&auth, &pool, &first).await, None, "retry still 401s");
        assert!(rotate(&auth, &pool, &second).await.is_some(), "chain alive");
    }

    /// Past the window a reuse is theft again.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_replay_after_the_grace_window_revokes_the_family() {
        let (auth, pool, user) = refresh_env_with(3600, 1).await;
        let first = login(&auth, &user);
        let second = rotate(&auth, &pool, &first).await.expect("rotates");

        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert_eq!(rotate(&auth, &pool, &first).await, None);
        assert_eq!(rotate(&auth, &pool, &second).await, None, "chain revoked");
    }

    /// Two concurrent refreshes of one token: one wins, the chain survives.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn concurrent_refreshes_keep_the_family() {
        let (auth, pool, user) = refresh_env_with(3600, 10).await;
        let first = login(&auth, &user);
        let (a, b) = tokio::join!(rotate(&auth, &pool, &first), rotate(&auth, &pool, &first));
        let winner = a.or(b).expect("one wins");
        assert!(rotate(&auth, &pool, &winner).await.is_some(), "chain alive");
    }

    /// #2247 — `JwtBackend` ends a login token with its session, like `require_bearer`.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn jwt_backend_refuses_an_ended_login_session() {
        use crate::tenancy::auth_backends::{AuthBackend as _, AuthError, JwtBackend};
        let store: Arc<dyn crate::auth::jti_store::JtiStore> =
            Arc::new(crate::auth::jti_store::InMemoryJtiStore::new());
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<crate::tenancy::UsedJti>(&pool)
            .await
            .unwrap();
        let mut user = crate::testkit::user();
        user.insert(&pool).await.unwrap();
        let id = *user.id.get().unwrap();
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            jti_store: Some(store.clone()),
            refresh_reuse_grace_secs: 0,
            ..Config::default()
        });
        let backend = JwtBackend::new(crate::auth::signed_cookie::SessionSecret::from_bytes(
            vec![7; 32],
        ))
        .with_jti_store(store);
        let check = |token: String| {
            let (backend, pool) = (&backend, &pool);
            async move {
                let (mut parts, ()) = axum::http::Request::builder()
                    .header("authorization", format!("Bearer {token}"))
                    .body(())
                    .unwrap()
                    .into_parts();
                parts.extensions.insert(tenant());
                backend
                    .authenticate(&parts, pool)
                    .await
                    .map(|u| u.map(|u| u.id().get()))
            }
        };
        let pair = |user: &crate::auth::User| issue_login_pair(&auth, user, id, &tenant()).unwrap();

        let p = pair(&user);
        assert_eq!(check(p.access.clone()).await.ok(), Some(Some(id)));
        rotate(&auth, &pool, &p.refresh).await.expect("rotates");
        assert_eq!(rotate(&auth, &pool, &p.refresh).await, None, "replay");
        assert!(
            matches!(check(p.access).await, Err(AuthError::InvalidToken)),
            "family"
        );

        let access = pair(&user).access;
        user.password_hash = "$argon2id$changed".into();
        user.save(&pool).await.unwrap();
        assert!(
            matches!(check(access).await, Err(AuthError::InvalidToken)),
            "password"
        );

        let access = pair(&user).access;
        assert_eq!(check(access.clone()).await.ok(), Some(Some(id)));
        crate::auth::signed_cookie::revoke_sessions::<crate::auth::User>(&pool, id, None, 0)
            .await
            .unwrap();
        assert!(
            matches!(check(access).await, Err(AuthError::InvalidToken)),
            "logout-all"
        );
    }

    /// A hook's `kind` claim would make every token refused, so login fails.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_kind_claim_from_the_hook_fails_the_login() {
        let hook: ClaimsHook = Arc::new(|_: &ClaimsContext<'_>| {
            let mut m = serde_json::Map::new();
            m.insert("kind".into(), "agent".into());
            m
        });
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            extra_claims: Some(hook),
            ..Config::default()
        });
        let user = crate::auth::User {
            id: crate::sql::Auto::Set(1),
            ..crate::testkit::user()
        };
        assert!(issue_login_pair(&auth, &user, 1, &tenant()).is_err());
    }

    /// A refresh re-runs the hook on the current row, so a demoted
    /// user's new pair drops the old role.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_refresh_reruns_the_claims_hook() {
        let hook: ClaimsHook = Arc::new(|c: &ClaimsContext<'_>| {
            let mut m = serde_json::Map::new();
            let role = if c.is_superuser { "admin" } else { "member" };
            m.insert("role".into(), role.into());
            m
        });
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<crate::tenancy::UsedJti>(&pool)
            .await
            .unwrap();
        let mut user = crate::auth::User {
            is_superuser: true,
            ..crate::testkit::user()
        };
        user.insert(&pool).await.unwrap();
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            extra_claims: Some(hook),
            ..Config::default()
        });
        let first = login(&auth, &user);

        user.is_superuser = false;
        user.save(&pool).await.unwrap();
        let scope = TenantScope::for_test(org(), pool.clone());
        let Json(pair) = refresh_in(auth.clone(), scope, RefreshInput { refresh: first })
            .await
            .expect("rotates");

        let jwt = auth.lifecycle();
        let access = jwt.verify_access(&pair.access).await.unwrap();
        for claims in [access, jwt.decode_refresh(&pair.refresh).unwrap()] {
            assert_eq!(claims.custom_value("role"), Some(&"member".into()));
            assert!(
                RefreshSession::read(&claims.custom).is_some(),
                "session kept"
            );
        }
        assert!(rotate(&auth, &pool, &pair.refresh).await.is_some());
    }

    /// A hook that turns to a reserved claim fails the refresh
    /// before it redeems the token, so a retry is no reuse.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_reserved_claim_on_refresh_keeps_the_token() {
        let hook: ClaimsHook = Arc::new(|c: &ClaimsContext<'_>| {
            let mut m = serde_json::Map::new();
            if !c.is_superuser {
                m.insert("sub".into(), "spoof".into());
            }
            m
        });
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<crate::tenancy::UsedJti>(&pool)
            .await
            .unwrap();
        let mut user = crate::auth::User {
            is_superuser: true,
            ..crate::testkit::user()
        };
        user.insert(&pool).await.unwrap();
        let auth = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            extra_claims: Some(hook),
            ..Config::default()
        });
        let first = login(&auth, &user);
        let scope = || TenantScope::for_test(org(), pool.clone());

        user.is_superuser = false;
        user.save(&pool).await.unwrap();
        let input = RefreshInput {
            refresh: first.clone(),
        };
        assert!(refresh_in(auth.clone(), scope(), input).await.is_err());

        user.is_superuser = true;
        user.save(&pool).await.unwrap();
        let input = RefreshInput { refresh: first };
        assert!(
            refresh_in(auth.clone(), scope(), input).await.is_ok(),
            "the failed refresh burnt the token"
        );
    }

    #[test]
    #[should_panic(expected = "refresh_absolute_ttl_secs must be > 0")]
    fn a_zero_session_cap_is_refused() {
        let _ = JwtAuth::new(Config {
            session_secret: Some(vec![7; 32]),
            refresh_absolute_ttl_secs: 0,
            ..Config::default()
        });
    }

    #[test]
    #[should_panic(expected = "JWT signing key")]
    fn build_jwt_panics_on_empty_secret() {
        // Audit C1: an empty key is publicly guessable and would let
        // anyone forge tokens. build_jwt must fail closed. Use an
        // explicit empty session_secret (not the env var) so the test
        // is deterministic regardless of the ambient environment.
        let cfg = Config {
            session_secret: Some(Vec::new()),
            ..Default::default()
        };
        let _ = cfg.build_jwt();
    }

    #[test]
    #[should_panic(expected = "JWT signing key")]
    fn build_jwt_panics_on_short_secret() {
        // A sub-32-byte key is rejected too — not just the empty case.
        let cfg = Config {
            session_secret: Some(b"too-short-key".to_vec()),
            ..Default::default()
        };
        let _ = cfg.build_jwt();
    }

    #[tokio::test]
    async fn config_uses_explicit_secret_when_set() {
        let cfg = Config {
            session_secret: Some(b"super-secret-key-for-tests-32b!!".to_vec()),
            jti_store: Some(Arc::new(crate::auth::jti_store::InMemoryJtiStore::new())),
            ..Default::default()
        };
        assert!(cfg.session_secret.as_ref().unwrap().len() >= 32);
        let jwt = cfg.build_jwt();
        let token = jwt.issue_pair(crate::core::UserId::new(42));
        let claims = jwt
            .verify_access(&token.access)
            .await
            .expect("access valid");
        assert_eq!(claims.sub, 42);
    }

    #[test]
    fn router_mounts_all_four_endpoints() {
        // Pass a valid 32-byte secret — build_jwt now fails closed on a
        // short/empty key, so the smoke test must supply a real one.
        let cfg = Config {
            session_secret: Some(b"router-smoke-test-secret-32-byte".to_vec()),
            ..Default::default()
        };
        let r = JwtAuth::new(cfg).router();
        // Smoke: building the router doesn't panic. The actual route
        // registration is exercised via integration tests that send
        // requests against the constructed router.
        let _ = r;
    }

    /// `Config::with_jwt_settings` honors TOML access/refresh TTLs
    /// when set; falls through to the Config default when None (#87).
    #[cfg(feature = "config")]
    #[test]
    fn with_jwt_settings_overrides_ttls() {
        let mut s = crate::config::JwtSettings::default();
        s.access_ttl_secs = Some(60); // 1 min
        s.refresh_ttl_secs = Some(3600); // 1h
        let cfg = Config::default().with_jwt_settings(&s);
        assert_eq!(cfg.access_ttl_secs, 60);
        assert_eq!(cfg.refresh_ttl_secs, 3600);
    }

    /// Missing TOML keys preserve the Config defaults — partial
    /// config files don't reset unspecified fields.
    #[cfg(feature = "config")]
    #[test]
    fn with_jwt_settings_unset_preserves_defaults() {
        let s = crate::config::JwtSettings::default(); // both fields None
        let cfg = Config::default().with_jwt_settings(&s);
        assert_eq!(cfg.access_ttl_secs, 900); // 15 min
        assert_eq!(cfg.refresh_ttl_secs, 7 * 86400); // 7 days
    }

    /// `[auth.jwt] issuer` / `audience` reach the lifecycle: tokens carry them
    /// and a token with other ones is refused.
    #[cfg(feature = "config")]
    #[test]
    fn with_jwt_settings_sets_issuer_and_audience() {
        let mut s = crate::config::JwtSettings::default();
        s.issuer = Some("acme".into());
        s.audience = Some("api".into());
        let key = Some(b"router-smoke-test-secret-32-byte".to_vec());
        let cfg = Config::default().with_jwt_settings(&s);
        let cfg = Config {
            session_secret: key.clone(),
            ..cfg
        };
        assert_eq!(cfg.issuer.as_deref(), Some("acme"));
        let jwt = cfg.build_jwt();
        let claims = crate::auth::jwt::decode_unverified(
            &jwt.issue_pair(crate::core::UserId::new(1)).access,
        )
        .unwrap();
        assert_eq!(claims.get::<String>("iss").as_deref(), Some("acme"));
        assert_eq!(claims.get::<String>("aud").as_deref(), Some("api"));
        // A lifecycle of the same key without them issues tokens this one refuses.
        let other = Config {
            session_secret: key,
            ..Default::default()
        }
        .build_jwt();
        assert!(jwt
            .decode_signed(&other.issue_pair(crate::core::UserId::new(1)).access)
            .is_none());
        assert!(jwt
            .decode_signed(&jwt.issue_pair(crate::core::UserId::new(1)).access)
            .is_some());
        // An empty setting is none.
        s.issuer = Some(String::new());
        assert_eq!(Config::default().with_jwt_settings(&s).issuer, None);
    }
}
