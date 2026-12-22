//! Token-bucket rate limiting middleware for axum routers.
//!
//! Configurable per-IP, per-user, per-API-key or custom-key limits with burst allowance. Returns
//! `429 Too Many Requests` when the bucket is exhausted.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};
//! use std::time::Duration;
//!
//! let app = Router::new()
//!     .route("/api/login", post(login))
//!     .rate_limit(RateLimitLayer::per_ip(5, Duration::from_secs(60))); // 5 req/min
//! ```
//!
//! ## Strategy
//!
//! - **Token bucket**: each key (IP or user id) gets `capacity` tokens.
//! - On each request, one token is removed. If empty, return 429.
//! - Tokens refill at `capacity / refill_period` per second.
//! - Buckets live in an in-process map, so each process limits on its
//!   own, unless the app installed a shared cache
//!   (`cache::configure_shared` or `[cache] backend = "redis"`): then the
//!   limiter counts there, in fixed windows of `refill_period`, so every
//!   replica shares one limit. Limiters with the same key, capacity and
//!   period share one counter there.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Response};
use axum::middleware::Next;
use axum::Router;

/// Ceiling on how many buckets the map may hold.
///
/// 100k entries costs a few megabytes. That is more clients than a
/// real deployment sees inside one `refill_period`, but low enough
/// that a flood of forged header values cannot exhaust memory.
const MAX_BUCKETS: usize = 100_000;

/// One-way hash of a bucket discriminator: a 64-bit SHA-256 prefix in hex.
/// Stable per client, short, and a secret header value never shows in a key.
pub(crate) fn hash_discriminator(value: &str) -> String {
    use sha2::{Digest, Sha256};
    crate::hex::hex_encode(&Sha256::digest(value.as_bytes())[..8])
}

/// Warn once per process that the limiter cannot tell clients apart
/// and is using one shared bucket. That turns the limiter into a
/// site-wide throttle. Logged once so a hot path cannot flood logs.
pub(crate) fn warn_missing_discriminator(what: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            target: "rustango::rate_limit",
            discriminator = %what,
            "rate limiter could not derive a per-client key; ALL such requests \
             share ONE bucket, so one client throttles everyone. For IP keying, \
             serve with `into_make_service_with_connect_info::<SocketAddr>()`; \
             for header keying, ensure the header is present.",
        );
    }
}

/// The client IP the limiters key on: the forwarded address if it
/// came through a **trusted** proxy, otherwise the connecting socket.
///
/// This uses [`TrustedRealIp`], never [`RealIp`]. A `RealIp` is only a
/// claim by whoever sent the header. Keying on it would let any client
/// pick its own bucket and skip the limit entirely. Only
/// [`RealIpLayer::trust_proxies`] produces the trusted form: the
/// rightmost hop outside the named proxies. It is only as sound as
/// that list and the header strategy your proxy actually writes.
///
/// All header parsing lives in `RealIpLayer`. The limiters never read
/// `X-Forwarded-For` themselves. IPv6 is keyed by its /64, as in
/// [`ip_bucket`].
///
/// [`TrustedRealIp`]: crate::middleware::real_ip::TrustedRealIp
/// [`RealIp`]: crate::middleware::real_ip::RealIp
/// [`RealIpLayer::trust_proxies`]: crate::middleware::real_ip::RealIpLayer::trust_proxies
pub(crate) fn client_ip_key(parts: &Parts) -> String {
    crate::middleware::real_ip::client_ip(&parts.extensions, &parts.headers).map_or_else(
        || {
            warn_missing_discriminator("IP (ConnectInfo missing)");
            "<no-ip>".to_owned()
        },
        ip_bucket,
    )
}

/// The bucket key for one address: IPv4 as is, IPv6 by its /64, since
/// one IPv6 client usually holds the whole /64.
pub(crate) fn ip_bucket(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                let net = std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0);
                format!("{net}/64")
            }
        },
    }
}

/// Strategy for picking the bucket key per request.
///
/// With `tenancy`, every key but `Ip`, `Global` and `Tenant` counts per
/// tenant: the one the credential is bound to, else the request's.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum KeyBy {
    /// Use the connecting client's IP address (`ConnectInfo<SocketAddr>`).
    ///
    /// Serve with
    /// `into_make_service_with_connect_info::<SocketAddr>()`. Without
    /// it, every request shares one bucket, so a single client can
    /// throttle the whole site. The limiter warns once if that happens.
    Ip,
    /// Use the value of a request header, such as `"x-api-key"`.
    ///
    /// The cache-backed limiter hashes the value first, so a shared
    /// cache never holds a raw credential. Requests without the header
    /// share one bucket and log a warning, as with `Ip`.
    Header(&'static str),
    /// One bucket for everything, across every tenant. Coarse, but fine
    /// for "max N requests/sec on this endpoint".
    Global,
    /// One bucket per tenant, from `core::tenant::RequestTenant`. Global requests,
    /// requests no tenant matched and requests whose resolution failed each
    /// share one fixed bucket. With no tenant context mounted it warns once
    /// and counts every request in the failed-resolution bucket. Without
    /// `tenancy` it is [`Self::Global`].
    Tenant,
    /// One bucket per authenticated user (and tenant), from the
    /// `Principal` an auth layer left in the request extensions (feature
    /// `tenancy`), else the login of a `SessionLayer` session (feature
    /// `sessions`). Mount the limiter *inside* that layer, or it sees no
    /// user. Every other request falls back to [`Self::Ip`]; without those
    /// two features that is all of them.
    User,
    /// One bucket per API key, by the key's id, never its secret: the row
    /// id of a `require_auth` API key, or the `keyId` of a verified HMAC
    /// request. Mount inside the auth layer. A request without a key falls
    /// back to [`Self::Ip`].
    ApiKey,
    /// [`Self::User`] per route: one bucket per user and matched route
    /// pattern, so `/items/1` and `/items/2` count together. Same fallback.
    UserRoute,
    /// A bucket named by your closure; see [`KeyBy::custom`].
    Custom(CustomKey),
}

impl KeyBy {
    /// Key by `key_fn`, which returns `None` to fall back to [`Self::Ip`].
    /// `name` tells limiters apart in a shared cache: give each distinct
    /// closure its own. The returned value is hashed, so it may be a secret.
    #[must_use]
    pub fn custom(
        name: &'static str,
        key_fn: impl Fn(&Parts) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self::Custom(CustomKey {
            name,
            f: Arc::new(key_fn),
        })
    }

    /// The part of a shared-cache key that names this strategy.
    #[cfg(all(feature = "admin", feature = "cache"))]
    fn cache_name(&self) -> String {
        match self {
            Self::Ip => "ip".to_owned(),
            Self::Header(h) => format!("header={h}"),
            Self::Global => "global".to_owned(),
            Self::Tenant => "tenant".to_owned(),
            Self::User => "user".to_owned(),
            Self::ApiKey => "api_key".to_owned(),
            Self::UserRoute => "user_route".to_owned(),
            Self::Custom(c) => format!("custom={}", c.name),
        }
    }
}

/// A [`KeyBy::custom`] closure with its name.
#[derive(Clone)]
pub struct CustomKey {
    name: &'static str,
    f: Arc<dyn Fn(&Parts) -> Option<String> + Send + Sync>,
}

impl std::fmt::Debug for CustomKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Custom").field(&self.name).finish()
    }
}

/// Where a request counts. Both limiters key on this one type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Bucket {
    /// Platform-wide: an IP, the `Global` bucket, a fixed [`KeyBy::Tenant`]
    /// bucket, or a key with no tenant to belong to.
    Shared(String),
    /// A key in one tenant; empty for the tenant's [`KeyBy::Tenant`] bucket.
    #[cfg(feature = "tenancy")]
    Tenant(crate::core::tenant::TenantSlug, String),
}

impl Bucket {
    /// The in-process limiter's name for it.
    pub(crate) fn local_key(&self) -> String {
        match self {
            Self::Shared(key) => key.clone(),
            // No shared key starts with `#org:`.
            #[cfg(feature = "tenancy")]
            Self::Tenant(t, key) => format!("{}|{key}", t.namespace()),
        }
    }
}

/// The bucket of `parts` under `key_by`. Both limiters call this one
/// function. A user, key, header or custom key counts in its tenant.
pub(crate) async fn bucket_of(key_by: &KeyBy, parts: &mut Parts) -> Bucket {
    let key = match key_by {
        KeyBy::Ip => return Bucket::Shared(client_ip_key(parts)),
        KeyBy::Global => return Bucket::Shared("<global>".to_owned()),
        KeyBy::Tenant => return tenant_bucket(parts).await,
        // Hashed: a raw value can be hundreds of KB per bucket, or a secret.
        KeyBy::Header(name) => parts
            .headers
            .get(*name)
            .and_then(|v| v.to_str().ok())
            .map(hash_discriminator)
            .unwrap_or_else(|| {
                warn_missing_discriminator(name);
                "<no-header>".to_owned()
            }),
        KeyBy::User => match user_key(parts) {
            Some(k) => k,
            None => return Bucket::Shared(client_ip_key(parts)),
        },
        KeyBy::ApiKey => match api_key_key(parts) {
            Some(k) => k,
            None => return Bucket::Shared(client_ip_key(parts)),
        },
        KeyBy::UserRoute => match user_key(parts) {
            Some(user) => format!("{user}|{}", route_of(parts)),
            None => return Bucket::Shared(client_ip_key(parts)),
        },
        KeyBy::Custom(c) => match (c.f)(parts) {
            Some(v) => format!("custom:{}", hash_discriminator(&v)),
            None => return Bucket::Shared(client_ip_key(parts)),
        },
    };
    in_callers_tenant(parts, key).await
}

/// `key` in the caller's tenant: the one its credential is bound to, else
/// the request's. Ids and header values repeat across tenants.
#[cfg(feature = "tenancy")]
async fn in_callers_tenant(parts: &mut Parts, key: String) -> Bucket {
    use crate::core::tenant::RequestTenant;
    if let Some(t) =
        crate::auth::Principal::from_parts(parts).and_then(|p| p.tenant_slug().cloned())
    {
        return Bucket::Tenant(t, key);
    }
    match RequestTenant::resolve(parts).await {
        RequestTenant::Tenant(t) => Bucket::Tenant(t, key),
        // No tenant by design: no tenancy mounted, or a global route.
        RequestTenant::Global => Bucket::Shared(key),
        // Tenancy mounted, no tenant: never a bare key another tenant shares.
        _ => Bucket::Shared(format!("<unknown-tenant>|{key}")),
    }
}

#[cfg(not(feature = "tenancy"))]
#[allow(clippy::unused_async)]
async fn in_callers_tenant(_: &mut Parts, key: String) -> Bucket {
    Bucket::Shared(key)
}

/// The signed-in user: the `Principal` of an auth layer (`tenancy`), else the
/// owner a `SessionLayer` session was logged in as (`sessions`).
#[cfg_attr(
    not(any(feature = "tenancy", feature = "sessions")),
    allow(unused_variables)
)]
pub(crate) fn user_key(parts: &Parts) -> Option<String> {
    #[cfg(feature = "tenancy")]
    if let Some(p) = crate::auth::Principal::from_parts(parts) {
        return Some(format!("user:{}", p.user_id()));
    }
    #[cfg(feature = "sessions")]
    if let Some(owner) = parts
        .extensions
        .get::<crate::auth::session_store::CurrentSession>()
        .and_then(crate::auth::session_store::CurrentSession::user)
    {
        // Hashed: an app picks this text, and it may be an email address.
        return Some(format!("session:{}", hash_discriminator(owner.as_str())));
    }
    None
}

#[cfg(any(feature = "tenancy", feature = "hmac-auth"))]
fn api_key_key(parts: &Parts) -> Option<String> {
    let id = parts.extensions.get::<crate::auth::ApiKeyId>()?;
    Some(format!("api_key:{}", id.as_str()))
}

#[cfg(not(any(feature = "tenancy", feature = "hmac-auth")))]
fn api_key_key(_: &Parts) -> Option<String> {
    None
}

/// The matched route pattern; one fixed name for a request no route matched,
/// so a scan of random paths cannot make buckets.
fn route_of(parts: &Parts) -> String {
    parts
        .extensions
        .get::<axum::extract::MatchedPath>()
        .map_or_else(|| "<unmatched>".to_owned(), |m| m.as_str().to_owned())
}

/// The 429 a limiter is about to send, for [`RateLimitLayer::on_limited`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct RateLimited {
    /// Seconds until a request can pass, as in `Retry-After`.
    pub retry_after: u64,
    /// The limiter's capacity.
    pub limit: u32,
}

/// The hook that shapes a `429` body.
pub(crate) type OnLimited =
    Arc<dyn Fn(&RateLimited, &Request<Body>) -> Response<Body> + Send + Sync>;

/// The `429` for `req`: the app's hook body, or the framework error shape.
/// `Retry-After` and the `x-ratelimit-*` headers are set either way.
pub(crate) fn limited_response(
    hook: Option<&OnLimited>,
    req: &Request<Body>,
    retry_after: u64,
    limit: u32,
) -> Response<Body> {
    let mut resp = match hook {
        Some(f) => f(&RateLimited { retry_after, limit }, req),
        None => crate::http::api_errors::ApiError::rate_limited_response(
            "rate limit exceeded",
            retry_after,
        ),
    };
    let h = resp.headers_mut();
    if !h.contains_key(axum::http::header::RETRY_AFTER) {
        h.insert(axum::http::header::RETRY_AFTER, retry_after.into());
    }
    h.insert("x-ratelimit-limit", limit.into());
    h.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
    resp
}

/// `req` with its bucket under `key_by`.
pub(crate) async fn key_of(key_by: &KeyBy, req: Request<Body>) -> (Request<Body>, Bucket) {
    let (mut parts, body) = req.into_parts();
    let bucket = bucket_of(key_by, &mut parts).await;
    (Request::from_parts(parts, body), bucket)
}

/// The [`KeyBy::Tenant`] bucket of a request.
#[cfg_attr(not(feature = "tenancy"), allow(clippy::unused_async))]
async fn tenant_bucket(parts: &mut Parts) -> Bucket {
    #[cfg(feature = "tenancy")]
    {
        use crate::core::tenant::RequestTenant;
        // Nothing to tell tenants apart by: never the `Global` bucket by mistake.
        if RequestTenant::unmounted(&parts.extensions) {
            warn_unmounted_tenant_key();
            return Bucket::Shared("<unknown-tenant>".to_owned());
        }
        let name = match RequestTenant::resolve(parts).await {
            RequestTenant::Tenant(t) => return Bucket::Tenant(t, String::new()),
            RequestTenant::Global => "<global>",
            RequestTenant::Unmatched => "<no-tenant>",
            _ => "<unknown-tenant>",
        };
        Bucket::Shared(name.to_owned())
    }
    #[cfg(not(feature = "tenancy"))]
    {
        let _ = parts;
        Bucket::Shared("<global>".to_owned())
    }
}

/// Log once per process: a misplaced `KeyBy::Tenant` limiter counts everyone together.
#[cfg(feature = "tenancy")]
fn warn_unmounted_tenant_key() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            target: "rustango::rate_limit",
            "KeyBy::Tenant with no tenant context on the request; every request shares one \
             bucket. Mount the limiter inside the tenancy layer"
        );
    });
}

/// Rate-limit configuration.
#[derive(Clone)]
pub struct RateLimitLayer {
    /// Maximum number of tokens in the bucket. Burst size.
    capacity: u32,
    /// How long the bucket takes to refill from empty to full.
    refill_period: Duration,
    /// Bucket key strategy.
    key_by: KeyBy,
    /// Ceiling on distinct buckets — see [`MAX_BUCKETS`] and
    /// [`RateLimitLayer::max_buckets`].
    max_buckets: usize,
    /// Shared bucket store across all requests.
    store: Arc<tokio::sync::Mutex<HashMap<String, Tokens>>>,
    /// The app's shared cache, picked at the first request; `None` counts in `store`.
    #[cfg(all(feature = "admin", feature = "cache"))]
    shared:
        Arc<std::sync::OnceLock<Option<crate::middleware::rate_limit_cache::CacheRateLimitLayer>>>,
    #[cfg(all(feature = "admin", feature = "cache"))]
    on_store_error: crate::cache::OnStoreError,
    on_limited: Option<OnLimited>,
}

#[derive(Clone, Copy, Debug)]
struct Tokens {
    tokens: f64,
    last_refill: Instant,
}

impl RateLimitLayer {
    /// New per-IP rate limit: `capacity` requests every `refill_period`.
    #[must_use]
    pub fn per_ip(capacity: u32, refill_period: Duration) -> Self {
        Self::new(capacity, refill_period, KeyBy::Ip)
    }

    /// New per-header rate limit (e.g. per API key).
    #[must_use]
    pub fn per_header(header: &'static str, capacity: u32, refill_period: Duration) -> Self {
        Self::new(capacity, refill_period, KeyBy::Header(header))
    }

    /// New single-bucket global rate limit.
    #[must_use]
    pub fn global(capacity: u32, refill_period: Duration) -> Self {
        Self::new(capacity, refill_period, KeyBy::Global)
    }

    fn new(capacity: u32, refill_period: Duration, key_by: KeyBy) -> Self {
        Self {
            capacity,
            refill_period,
            key_by,
            max_buckets: MAX_BUCKETS,
            store: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            #[cfg(all(feature = "admin", feature = "cache"))]
            shared: Arc::default(),
            #[cfg(all(feature = "admin", feature = "cache"))]
            on_store_error: crate::cache::OnStoreError::Allow,
            on_limited: None,
        }
    }

    /// New per-user rate limit; see [`KeyBy::User`].
    #[must_use]
    pub fn per_user(capacity: u32, refill_period: Duration) -> Self {
        Self::new(capacity, refill_period, KeyBy::User)
    }

    /// New per-API-key rate limit; see [`KeyBy::ApiKey`].
    #[must_use]
    pub fn per_api_key(capacity: u32, refill_period: Duration) -> Self {
        Self::new(capacity, refill_period, KeyBy::ApiKey)
    }

    /// New rate limit with any [`KeyBy`], such as [`KeyBy::custom`].
    #[must_use]
    pub fn keyed(key_by: KeyBy, capacity: u32, refill_period: Duration) -> Self {
        Self::new(capacity, refill_period, key_by)
    }

    /// Shape the `429` body: `hook` gets the limit and the request and
    /// returns the response. `Retry-After` and `x-ratelimit-*` are added if
    /// the hook left them out. Without a hook the body is the framework
    /// error shape.
    #[must_use]
    pub fn on_limited(
        mut self,
        hook: impl Fn(&RateLimited, &Request<Body>) -> Response<Body> + Send + Sync + 'static,
    ) -> Self {
        self.on_limited = Some(Arc::new(hook));
        self
    }

    /// What an error of the app's shared cache does:
    /// [`OnStoreError::Allow`](crate::cache::OnStoreError::Allow) (the
    /// default) counts the request in process;
    /// [`OnStoreError::Deny`](crate::cache::OnStoreError::Deny) answers `429`.
    #[cfg(all(feature = "admin", feature = "cache"))]
    #[must_use]
    pub fn on_store_error(mut self, policy: crate::cache::OnStoreError) -> Self {
        self.on_store_error = policy;
        self
    }

    /// The limiter on the app's shared cache, if one is installed.
    #[cfg(all(feature = "admin", feature = "cache"))]
    fn shared_limiter(&self) -> Option<&crate::middleware::rate_limit_cache::CacheRateLimitLayer> {
        self.shared
            .get_or_init(|| {
                let key_by = self.key_by.cache_name();
                // Same on every replica, distinct per limit.
                let prefix = format!(
                    "auto:{key_by}:{}:{}",
                    self.capacity,
                    self.refill_period.as_millis()
                );
                crate::cache::shared_store().map(|cache| {
                    crate::middleware::rate_limit_cache::CacheRateLimitLayer::new(
                        cache,
                        self.capacity,
                        self.refill_period,
                    )
                    .key_by(self.key_by.clone())
                    .key_prefix(prefix)
                    .on_store_error(self.on_store_error)
                    .on_limited_hook(self.on_limited.clone())
                })
            })
            .as_ref()
    }

    /// Override the distinct-bucket ceiling (default `MAX_BUCKETS`).
    ///
    /// Raise it if you really serve more than 100k distinct clients
    /// inside one `refill_period` and have the memory. Lower it on a
    /// small instance. `0` becomes 1: a limiter with no buckets cannot
    /// limit. Tests also use a small ceiling to reach the eviction path.
    #[must_use]
    pub fn max_buckets(mut self, n: usize) -> Self {
        self.max_buckets = n.max(1);
        self
    }

    fn rate_per_sec(&self) -> f64 {
        if self.refill_period.is_zero() {
            return f64::MAX;
        }
        self.capacity as f64 / self.refill_period.as_secs_f64()
    }

    /// Bound the bucket map before inserting a new key. With
    /// `KeyBy::Header` the key is an attacker-chosen header value, so
    /// an unbounded map is a way to kill the process.
    ///
    /// **The sweep drops only buckets that are full.** A full bucket
    /// and a missing bucket behave the same: a new key starts at
    /// `tokens = capacity`, and a bucket left alone for
    /// `refill_period` has refilled to exactly that. So dropping it
    /// cannot give anyone one extra request. Dropping a partly spent
    /// bucket would, and that is a rate-limit bypass.
    ///
    /// If more than seven eighths of the cap are still partly spent, the
    /// **fullest** go down to that mark, as they are the cheapest to lose.
    ///
    /// **Both passes rank on projected tokens, never on age.** Ranking
    /// by age is backwards: `last_refill` moves on every take, so the
    /// least recently used bucket is the one that spent its budget and
    /// went quiet. That is exactly the bucket an attacker wants
    /// evicted, because evicting it returns a full allowance.
    fn make_room(&self, store: &mut HashMap<String, Tokens>, now: Instant) {
        if store.len() < self.max_buckets {
            return;
        }
        let cap = self.capacity as f64;
        let rate = self.rate_per_sec();
        // What this bucket would hold if it were touched right now.
        let projected = |b: &Tokens| {
            let elapsed = now.duration_since(b.last_refill).as_secs_f64();
            (b.tokens + elapsed * rate).min(cap)
        };

        // A bucket at capacity allows the same as a missing one.
        store.retain(|_, b| projected(b) < cap);

        // Down to seven eighths, so the next eighth of new keys skip
        // this scan instead of each paying for it.
        let low_water = self.max_buckets - (self.max_buckets / 8).max(1);
        let excess = store.len().saturating_sub(low_water);
        if excess == 0 {
            return;
        }
        let mut by_fullness: Vec<(f64, String)> = store
            .iter()
            .map(|(k, b)| (projected(b), k.clone()))
            .collect();
        by_fullness.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        for (_, k) in by_fullness.into_iter().take(excess) {
            store.remove(&k);
        }
    }

    /// Take one token. Returns `Ok((remaining, retry_after_secs))` on success,
    /// `Err(retry_after_secs)` when the bucket is empty.
    pub(crate) async fn take(&self, key: &str) -> Result<(u32, u64), u64> {
        let now = Instant::now();
        let cap = self.capacity as f64;
        let rate = self.rate_per_sec();
        let mut store = self.store.lock().await;
        // Only a new key grows the map, so sweep on the miss path and
        // keep the hot path a plain lookup.
        if !store.contains_key(key) {
            self.make_room(&mut store, now);
        }
        let bucket = store.entry(key.to_owned()).or_insert(Tokens {
            tokens: cap,
            last_refill: now,
        });

        // Refill since last access
        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * rate).min(cap);
        bucket.last_refill = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok((bucket.tokens.floor() as u32, 0))
        } else {
            Err(self.retry_after(bucket.tokens))
        }
    }

    /// [`Self::take`] without spending: `Err(retry_after_secs)` when
    /// the bucket is empty. Never adds a bucket.
    #[cfg(feature = "admin")] // only `login_throttle` calls it
    pub(crate) async fn peek(&self, key: &str) -> Result<(), u64> {
        let store = self.store.lock().await;
        let Some(b) = store.get(key) else {
            return Ok(());
        };
        let elapsed = Instant::now().duration_since(b.last_refill).as_secs_f64();
        let tokens = (b.tokens + elapsed * self.rate_per_sec()).min(f64::from(self.capacity));
        if tokens >= 1.0 {
            Ok(())
        } else {
            Err(self.retry_after(tokens))
        }
    }

    /// Return one token spent by [`Self::take`].
    #[cfg(feature = "admin")]
    pub(crate) async fn give_back(&self, key: &str) {
        if let Some(b) = self.store.lock().await.get_mut(key) {
            b.tokens = (b.tokens + 1.0).min(f64::from(self.capacity));
        }
    }

    /// Seconds until a bucket holding `tokens` has one to spend.
    fn retry_after(&self, tokens: f64) -> u64 {
        let rate = self.rate_per_sec();
        let retry = if rate > 0.0 {
            ((1.0 - tokens) / rate).ceil() as u64
        } else {
            // Capacity 0 never refills; one period is a sane header, not u64::MAX (#2299).
            self.refill_period.as_secs()
        };
        retry.max(1)
    }
}

/// Extension trait — apply a rate-limit layer to a router.
pub trait RateLimitRouterExt {
    /// Apply this rate-limit configuration to all routes in this router.
    #[must_use]
    fn rate_limit(self, layer: RateLimitLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> RateLimitRouterExt for Router<S> {
    fn rate_limit(self, layer: RateLimitLayer) -> Self {
        #[cfg(all(feature = "admin", feature = "cache"))]
        crate::cache::note_on_shared(crate::cache::SecurityStore::RateLimit);
        #[cfg(all(feature = "cache", not(feature = "admin")))]
        crate::cache::note_weak_store(
            crate::cache::SecurityStore::RateLimit,
            crate::cache::Weakness::ProcessLocal,
        );
        let cfg = Arc::new(layer);
        self.layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let cfg = cfg.clone();
                async move { handle(cfg, req, next).await }
            },
        ))
    }
}

async fn handle(cfg: Arc<RateLimitLayer>, req: Request<Body>, next: Next) -> Response<Body> {
    #[cfg(all(feature = "admin", feature = "cache"))]
    if let Some(shared) = cfg.shared_limiter() {
        return crate::middleware::rate_limit_cache::serve(shared, Some(&cfg), req, next).await;
    }
    let (req, bucket) = key_of(&cfg.key_by, req).await;
    match cfg.take(&bucket.local_key()).await {
        Ok((remaining, _)) => {
            let mut response = next.run(req).await;
            let _ = response.headers_mut().insert(
                "x-ratelimit-limit",
                HeaderValue::from_str(&cfg.capacity.to_string()).unwrap(),
            );
            let _ = response.headers_mut().insert(
                "x-ratelimit-remaining",
                HeaderValue::from_str(&remaining.to_string()).unwrap(),
            );
            response
        }
        Err(retry_secs) => {
            limited_response(cfg.on_limited.as_ref(), &req, retry_secs, cfg.capacity)
        }
    }
}

#[cfg(test)]
mod tests {
    /// No tenant context: never the platform-wide `Global` bucket.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn key_by_tenant_without_a_context_is_the_unknown_bucket() {
        let req = Request::builder().body(Body::empty()).unwrap();
        assert_eq!(local_key(&KeyBy::Tenant, req), "<unknown-tenant>");
    }

    use super::*;
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    /// The in-process key of `req`; no tenant context, so nothing awaits.
    fn local_key(key_by: &KeyBy, req: Request<Body>) -> String {
        use futures_util::FutureExt as _;
        let (_, bucket) = key_of(key_by, req).now_or_never().expect("no lookup");
        bucket.local_key()
    }

    #[tokio::test]
    async fn first_n_requests_succeed_under_capacity() {
        let l = RateLimitLayer::global(3, Duration::from_secs(60));
        for _ in 0..3 {
            assert!(l.take("k").await.is_ok());
        }
    }

    #[tokio::test]
    async fn n_plus_one_request_is_rejected() {
        let l = RateLimitLayer::global(2, Duration::from_secs(60));
        assert!(l.take("k").await.is_ok());
        assert!(l.take("k").await.is_ok());
        let result = l.take("k").await;
        assert!(result.is_err());
        let retry_after = result.unwrap_err();
        assert!(retry_after >= 1);
    }

    /// #2299 — a zero-capacity limiter must not send `Retry-After: u64::MAX`.
    #[tokio::test]
    async fn zero_capacity_retry_after_is_one_period() {
        let l = RateLimitLayer::global(0, Duration::from_secs(60));
        assert_eq!(l.take("k").await.unwrap_err(), 60);
    }

    #[tokio::test]
    async fn separate_keys_have_independent_buckets() {
        let l = RateLimitLayer::global(1, Duration::from_secs(60));
        assert!(l.take("alice").await.is_ok());
        assert!(l.take("alice").await.is_err());
        // Different key — fresh bucket
        assert!(l.take("bob").await.is_ok());
    }

    #[test]
    fn ipv6_buckets_by_64_and_ipv4_by_address() {
        let b = |s: &str| ip_bucket(s.parse().unwrap());
        assert_eq!(b("2001:db8:1:2:aaaa::1"), b("2001:db8:1:2:ffff::9"));
        assert_ne!(b("2001:db8:1:2::1"), b("2001:db8:1:3::1"));
        assert_ne!(b("10.0.0.1"), b("10.0.0.2"));
        assert_eq!(b("::ffff:10.0.0.1"), b("10.0.0.1"));
    }

    /// One IPv6 client rotating through its /64 stays in one bucket (#1748).
    #[test]
    fn per_ip_keys_ipv6_by_its_64() {
        let l = RateLimitLayer::per_ip(1, Duration::from_secs(60));
        let key = |addr: &str| {
            let mut req = axum::http::Request::builder().body(Body::empty()).unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(addr.parse::<SocketAddr>().unwrap()));
            local_key(&l.key_by, req)
        };
        assert_eq!(
            key("[2001:db8:1:2::1]:4000"),
            key("[2001:db8:1:2::ffff]:4000")
        );
        assert_ne!(key("[2001:db8:1:2::1]:4000"), key("[2001:db8:1:3::1]:4000"));
    }

    /// At the cap with one bucket maturing per new key, the full scan runs
    /// once per eighth of the cap, not on every new key.
    #[tokio::test]
    async fn a_sweep_at_the_cap_makes_room_for_an_eighth() {
        const CAP: usize = 64;
        let l = RateLimitLayer::per_header("x-key", 2, Duration::from_secs(3600)).max_buckets(CAP);
        for i in 0..CAP {
            assert!(l.take(&format!("old{i}")).await.is_ok());
        }
        let mut scans = 0;
        for i in 0..CAP {
            {
                let mut store = l.store.lock().await;
                // One bucket refills to full, as steady traffic would.
                if let Some(b) = store.values_mut().find(|b| b.tokens < 2.0) {
                    b.tokens = 2.0;
                }
                if store.len() >= CAP {
                    scans += 1;
                }
            }
            assert!(l.take(&format!("new{i}")).await.is_ok());
        }
        assert!(scans <= CAP / 8 + 1, "{scans} scans for {CAP} new keys");
        assert!(l.store.lock().await.len() <= CAP);
    }

    /// A header value is stored as a short hash, so a huge or secret value costs 16 bytes.
    #[test]
    fn header_keys_are_hashed() {
        let l = RateLimitLayer::per_header("x-key", 2, Duration::from_secs(60));
        let key = |v: &str| {
            let req = Request::builder()
                .header("x-key", v)
                .body(Body::empty())
                .unwrap();
            local_key(&l.key_by, req)
        };
        let long = "s".repeat(64 * 1024);
        assert_eq!(key(&long).len(), 16);
        assert_eq!(key(&long), key(&long));
        assert_ne!(key(&long), key("other"));
        assert!(!key("secret-api-key").contains("secret"));
    }

    /// Per-user, per-key, per-route and custom keys, and the 429 hook.
    mod keys {
        use super::*;
        use tower::ServiceExt as _;

        /// A stand-in for an auth layer: `x-user` and `x-key` name who the
        /// request "proved"; `x-ip` is the connecting address.
        async fn fake_auth(mut req: Request<Body>, next: Next) -> Response<Body> {
            let headers = req.headers().clone();
            let get = |h: &str| {
                headers
                    .get(h)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            #[cfg(feature = "tenancy")]
            if let Some(id) = get("x-user") {
                let uid = crate::core::UserId::new(id.parse().unwrap());
                let mut p = crate::auth::Principal::user(uid);
                // The credential's tenant, as `require_bearer` binds it: no `TenantSlug`.
                if let Some(org) = get("x-org") {
                    let org: i64 = org.parse().unwrap();
                    p = p.tenant(crate::core::tenant::TenantSlug::new(org, format!("t{org}")));
                }
                req.extensions_mut().insert(p);
            }
            #[cfg(feature = "tenancy")]
            if get("x-unresolved").is_some() {
                req.extensions_mut()
                    .insert(crate::core::tenant::RequestTenant::Unknown);
            }
            #[cfg(feature = "tenancy")]
            if let Some(id) = get("x-key") {
                req.extensions_mut()
                    .insert(crate::auth::ApiKeyId::row(id.parse().unwrap()));
            }
            if let Some(ip) = get("x-ip") {
                let addr: SocketAddr = format!("{ip}:1").parse().unwrap();
                req.extensions_mut().insert(ConnectInfo(addr));
            }
            next.run(req).await
        }

        fn app(l: RateLimitLayer) -> Router {
            Router::new()
                .route("/a", axum::routing::get(|| async { "ok" }))
                .route("/items/{id}", axum::routing::get(|| async { "ok" }))
                .rate_limit(l)
                .layer(axum::middleware::from_fn(fake_auth))
        }

        async fn hit(app: &Router, path: &str, headers: &[(&str, &str)]) -> u16 {
            let mut b = Request::builder().uri(path);
            for (k, v) in headers {
                b = b.header(*k, *v);
            }
            let req = b.body(Body::empty()).unwrap();
            app.clone().oneshot(req).await.unwrap().status().as_u16()
        }

        fn minute() -> Duration {
            Duration::from_secs(60)
        }

        #[cfg(feature = "tenancy")]
        #[tokio::test]
        async fn per_user_separates_users() {
            let app = app(RateLimitLayer::per_user(1, minute()));
            assert_eq!(hit(&app, "/a", &[("x-user", "1")]).await, 200);
            assert_eq!(hit(&app, "/a", &[("x-user", "1")]).await, 429);
            assert_eq!(hit(&app, "/a", &[("x-user", "2")]).await, 200);
        }

        #[cfg(feature = "tenancy")]
        #[tokio::test]
        async fn per_api_key_separates_keys() {
            let app = app(RateLimitLayer::per_api_key(1, minute()));
            assert_eq!(hit(&app, "/a", &[("x-key", "1")]).await, 200);
            assert_eq!(hit(&app, "/a", &[("x-key", "1")]).await, 429);
            assert_eq!(hit(&app, "/a", &[("x-key", "2")]).await, 200);
            // The same key id for another user is still the same key.
            assert_eq!(
                hit(&app, "/a", &[("x-key", "1"), ("x-user", "9")]).await,
                429
            );
        }

        #[cfg(feature = "tenancy")]
        #[tokio::test]
        async fn user_route_counts_per_user_and_route_pattern() {
            let app = app(RateLimitLayer::keyed(KeyBy::UserRoute, 1, minute()));
            let u1 = [("x-user", "1")];
            assert_eq!(hit(&app, "/a", &u1).await, 200);
            assert_eq!(hit(&app, "/a", &u1).await, 429);
            assert_eq!(hit(&app, "/items/1", &u1).await, 200, "another route");
            assert_eq!(hit(&app, "/items/2", &u1).await, 429, "same route pattern");
            assert_eq!(hit(&app, "/a", &[("x-user", "2")]).await, 200);
        }

        /// Every per-client key, for the same user, key, header and custom value
        /// in two tenants: ids repeat across tenants, buckets must not.
        #[cfg(feature = "tenancy")]
        fn tenant_keyed() -> Vec<KeyBy> {
            vec![
                KeyBy::User,
                KeyBy::UserRoute,
                KeyBy::ApiKey,
                KeyBy::Header("x-hdr"),
                KeyBy::custom("tier", |p: &Parts| {
                    p.headers.get("x-tier")?.to_str().ok().map(str::to_owned)
                }),
            ]
        }

        #[cfg(feature = "tenancy")]
        fn in_org(org: &'static str) -> [(&'static str, &'static str); 5] {
            [
                ("x-user", "5"),
                ("x-key", "7"),
                ("x-hdr", "same"),
                ("x-tier", "gold"),
                ("x-org", org),
            ]
        }

        #[cfg(feature = "tenancy")]
        #[tokio::test]
        async fn each_tenant_has_its_own_per_client_buckets() {
            let mut shared = Vec::new();
            for k in tenant_keyed() {
                let app = app_key(k.clone());
                assert_eq!(hit(&app, "/a", &in_org("1")).await, 200, "{k:?}");
                assert_eq!(hit(&app, "/a", &in_org("1")).await, 429, "{k:?}");
                if hit(&app, "/a", &in_org("2")).await != 200 {
                    shared.push(format!("{k:?}"));
                }
            }
            assert!(shared.is_empty(), "tenants share: {shared:?}");
        }

        /// The same on the app's shared cache.
        #[cfg(all(feature = "admin", feature = "cache", feature = "tenancy"))]
        #[tokio::test]
        async fn each_tenant_has_its_own_per_client_buckets_on_the_shared_cache() {
            use crate::cache::testing::SharedMemory;
            use crate::cache::{with_test_shared, BoxedCache};
            let shared: BoxedCache = Arc::new(SharedMemory::default());
            with_test_shared(Some(shared), async {
                let mut shared = Vec::new();
                for k in tenant_keyed() {
                    let app = app_key(k.clone());
                    assert_eq!(hit(&app, "/a", &in_org("1")).await, 200, "{k:?}");
                    assert_eq!(hit(&app, "/a", &in_org("1")).await, 429, "{k:?}");
                    if hit(&app, "/a", &in_org("2")).await != 200 {
                        shared.push(format!("{k:?}"));
                    }
                }
                assert!(shared.is_empty(), "tenants share: {shared:?}");
            })
            .await;
        }

        /// A `CacheRateLimitLayer` on one shared cache keeps tenants apart too.
        #[cfg(all(feature = "admin", feature = "cache", feature = "tenancy"))]
        #[tokio::test]
        async fn the_cache_limiter_keeps_tenants_apart() {
            use crate::middleware::rate_limit_cache::{
                CacheRateLimitLayer, CacheRateLimitRouterExt as _,
            };
            let mut shared = Vec::new();
            for k in tenant_keyed() {
                let cache: crate::cache::BoxedCache = Arc::new(crate::cache::InMemoryCache::new());
                let limiter =
                    CacheRateLimitLayer::new(cache.clone(), 1, minute()).key_by(k.clone());
                let app = Router::new()
                    .route("/a", axum::routing::get(|| async { "ok" }))
                    .cache_rate_limit(limiter)
                    .layer(axum::middleware::from_fn(fake_auth));
                assert_eq!(hit(&app, "/a", &in_org("1")).await, 200, "{k:?}");
                assert_eq!(hit(&app, "/a", &in_org("1")).await, 429, "{k:?}");
                if hit(&app, "/a", &in_org("2")).await != 200 {
                    shared.push(format!("{k:?}"));
                }
            }
            assert!(shared.is_empty(), "tenants share: {shared:?}");
        }

        /// Tenancy mounted and no tenant resolved: never the bare user's bucket.
        #[cfg(feature = "tenancy")]
        #[tokio::test]
        async fn an_unresolved_tenant_never_shares_the_bare_bucket() {
            let app = app(RateLimitLayer::per_user(1, minute()));
            let unresolved = [("x-user", "5"), ("x-unresolved", "1")];
            assert_eq!(hit(&app, "/a", &unresolved).await, 200);
            assert_eq!(hit(&app, "/a", &unresolved).await, 429);
            assert_eq!(hit(&app, "/a", &[("x-user", "5")]).await, 200);
        }

        /// No user: each IP has its own bucket, as with `KeyBy::Ip`.
        #[tokio::test]
        async fn without_a_user_the_key_is_the_ip() {
            let app = app(RateLimitLayer::keyed(KeyBy::User, 1, minute()));
            assert_eq!(hit(&app, "/a", &[("x-ip", "10.0.0.1")]).await, 200);
            assert_eq!(hit(&app, "/a", &[("x-ip", "10.0.0.1")]).await, 429);
            assert_eq!(hit(&app, "/a", &[("x-ip", "10.0.0.2")]).await, 200);
            let app = app_key(KeyBy::ApiKey);
            assert_eq!(hit(&app, "/a", &[("x-ip", "10.0.0.1")]).await, 200);
            assert_eq!(hit(&app, "/a", &[("x-ip", "10.0.0.1")]).await, 429);
            assert_eq!(hit(&app, "/a", &[("x-ip", "10.0.0.2")]).await, 200);
        }

        fn app_key(k: KeyBy) -> Router {
            app(RateLimitLayer::keyed(k, 1, minute()))
        }

        #[tokio::test]
        async fn a_custom_closure_picks_the_key_and_none_falls_back_to_ip() {
            let by_tier = KeyBy::custom("tier", |p: &Parts| {
                p.headers.get("x-tier")?.to_str().ok().map(str::to_owned)
            });
            let app = app_key(by_tier);
            let (gold, silver) = ([("x-tier", "gold")], [("x-tier", "silver")]);
            assert_eq!(hit(&app, "/a", &gold).await, 200);
            assert_eq!(hit(&app, "/a", &gold).await, 429);
            assert_eq!(hit(&app, "/a", &silver).await, 200);
            // None: the IP bucket.
            let ip = [("x-ip", "10.0.0.7")];
            assert_eq!(hit(&app, "/a", &ip).await, 200);
            assert_eq!(hit(&app, "/a", &ip).await, 429);
        }

        #[tokio::test]
        async fn the_hook_shapes_the_429_body() {
            let l = RateLimitLayer::global(1, minute()).on_limited(|info, _req| {
                Response::builder()
                    .status(429)
                    .body(Body::from(format!("slow down, limit {}", info.limit)))
                    .unwrap()
            });
            let app = app(l);
            assert_eq!(hit(&app, "/a", &[]).await, 200);
            let req = Request::builder().uri("/a").body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), 429);
            assert!(resp.headers().contains_key("retry-after"));
            assert_eq!(resp.headers()["x-ratelimit-limit"], "1");
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], b"slow down, limit 1");
        }

        /// The default body is untouched without a hook.
        #[tokio::test]
        async fn without_a_hook_the_body_is_the_framework_error() {
            let app = app(RateLimitLayer::global(1, minute()));
            hit(&app, "/a", &[]).await;
            let req = Request::builder().uri("/a").body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), 429);
            assert!(resp.headers().contains_key("retry-after"));
            let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            assert!(String::from_utf8_lossy(&body).contains("rate limit exceeded"));
        }

        /// The cache-backed limiter uses the same keys and the same hook.
        #[cfg(all(feature = "admin", feature = "cache", feature = "tenancy"))]
        #[tokio::test]
        async fn the_shared_cache_limiter_keys_and_hooks_alike() {
            use crate::cache::testing::SharedMemory;
            use crate::cache::{with_test_shared, BoxedCache};
            let shared: BoxedCache = Arc::new(SharedMemory::default());
            with_test_shared(Some(shared), async {
                let l = RateLimitLayer::per_user(1, minute())
                    .on_limited(|_, _| Response::new(Body::from("hooked")));
                let app = app(l);
                assert_eq!(hit(&app, "/a", &[("x-user", "1")]).await, 200);
                assert_eq!(hit(&app, "/a", &[("x-user", "2")]).await, 200);
                let req = Request::builder()
                    .uri("/a")
                    .header("x-user", "1")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.clone().oneshot(req).await.unwrap();
                assert!(resp.headers().contains_key("retry-after"));
                let body = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
                assert_eq!(&body[..], b"hooked");
            })
            .await;
        }
    }

    /// With the app's shared cache installed, the limiter counts there.
    #[cfg(all(feature = "admin", feature = "cache"))]
    mod on_the_shared_cache {
        use super::*;
        use crate::cache::testing::{Down, SharedMemory};
        use crate::cache::{with_test_shared, BoxedCache, OnStoreError};
        use tower::ServiceExt as _;

        fn app(l: RateLimitLayer) -> Router {
            Router::new()
                .route("/", axum::routing::get(|| async { "ok" }))
                .rate_limit(l)
        }

        async fn hit(app: &Router) -> u16 {
            let req = Request::builder().uri("/").body(Body::empty()).unwrap();
            app.clone().oneshot(req).await.unwrap().status().as_u16()
        }

        fn minute() -> Duration {
            Duration::from_secs(60)
        }

        /// Two replicas share one limit; another limit counts apart.
        #[tokio::test]
        async fn replicas_share_the_limit() {
            let shared: BoxedCache = Arc::new(SharedMemory::default());
            with_test_shared(Some(shared), async {
                let a = app(RateLimitLayer::global(1, minute()));
                let b = app(RateLimitLayer::global(1, minute()));
                assert_eq!(hit(&a).await, 200);
                assert_eq!(hit(&b).await, 429, "replicas count apart");
                assert_eq!(hit(&app(RateLimitLayer::global(2, minute()))).await, 200);
            })
            .await;
        }

        /// A cache error counts in process by default and answers 429 under `Deny`.
        #[tokio::test]
        async fn a_cache_error_follows_the_policy() {
            let down: BoxedCache = Arc::new(Down);
            with_test_shared(Some(down), async {
                let allow = app(RateLimitLayer::global(1, minute()));
                assert_eq!(hit(&allow).await, 200);
                assert_eq!(hit(&allow).await, 429, "the in-process fallback counts");
                let deny = RateLimitLayer::global(5, minute()).on_store_error(OnStoreError::Deny);
                assert_eq!(hit(&app(deny)).await, 429);
            })
            .await;
        }
    }

    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn give_back_refunds() {
        let l = RateLimitLayer::global(1, Duration::from_secs(60));
        assert!(l.take("k").await.is_ok());
        l.give_back("k").await;
        assert!(l.take("k").await.is_ok());
        assert!(l.take("k").await.is_err());
    }

    #[tokio::test]
    async fn refill_replenishes_tokens_over_time() {
        // 10 tokens / 100ms → 100 tokens/sec
        let l = RateLimitLayer::global(10, Duration::from_millis(100));
        // Drain
        for _ in 0..10 {
            assert!(l.take("k").await.is_ok());
        }
        assert!(l.take("k").await.is_err());
        // Wait 30ms — should refill ~3 tokens
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(
            l.take("k").await.is_ok(),
            "should have refilled at least 1 token"
        );
    }
}
