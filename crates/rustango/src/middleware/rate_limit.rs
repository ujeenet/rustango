//! Token-bucket rate limiting middleware for axum routers.
//!
//! Configurable per-IP or per-user limits with burst allowance. Returns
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
pub(crate) fn client_ip_key(req: &Request<Body>) -> String {
    crate::middleware::real_ip::client_ip(req.extensions(), req.headers()).map_or_else(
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
}

/// A [`KeyBy::Tenant`] bucket.
pub(crate) enum TenantBucket {
    #[cfg(feature = "tenancy")]
    Tenant(crate::core::tenant::TenantSlug),
    /// One shared bucket: `<global>`, `<no-tenant>` or `<unknown-tenant>`.
    Fixed(&'static str),
}

impl TenantBucket {
    /// The in-process bucket name.
    fn name(self) -> String {
        match self {
            #[cfg(feature = "tenancy")]
            Self::Tenant(t) => t.namespace(),
            Self::Fixed(n) => n.to_owned(),
        }
    }
}

/// The [`KeyBy::Tenant`] bucket of `req`.
pub(crate) async fn tenant_bucket(req: Request<Body>) -> (Request<Body>, TenantBucket) {
    #[cfg(feature = "tenancy")]
    {
        use crate::core::tenant::RequestTenant;
        // Nothing to tell tenants apart by: never the `Global` bucket by mistake.
        if RequestTenant::unmounted(req.extensions()) {
            warn_unmounted_tenant_key();
            return (req, TenantBucket::Fixed("<unknown-tenant>"));
        }
        let (req, tenant) = RequestTenant::resolve_request(req).await;
        let bucket = match tenant {
            RequestTenant::Tenant(t) => TenantBucket::Tenant(t),
            RequestTenant::Global => TenantBucket::Fixed("<global>"),
            RequestTenant::Unmatched => TenantBucket::Fixed("<no-tenant>"),
            _ => TenantBucket::Fixed("<unknown-tenant>"),
        };
        (req, bucket)
    }
    #[cfg(not(feature = "tenancy"))]
    (req, TenantBucket::Fixed("<global>"))
}

/// [`tenant_bucket`] as the in-process limiter's bucket name.
async fn tenant_key(req: Request<Body>) -> (Request<Body>, String) {
    let (req, bucket) = tenant_bucket(req).await;
    (req, bucket.name())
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
    store: Arc<tokio::sync::Mutex<HashMap<String, Bucket>>>,
    /// The app's shared cache, picked at the first request; `None` counts in `store`.
    #[cfg(all(feature = "admin", feature = "cache"))]
    shared:
        Arc<std::sync::OnceLock<Option<crate::middleware::rate_limit_cache::CacheRateLimitLayer>>>,
    #[cfg(all(feature = "admin", feature = "cache"))]
    on_store_error: crate::cache::OnStoreError,
}

#[derive(Clone, Copy, Debug)]
struct Bucket {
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
        }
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
                let key_by = match &self.key_by {
                    KeyBy::Ip => "ip".to_owned(),
                    KeyBy::Header(h) => format!("header={h}"),
                    KeyBy::Global => "global".to_owned(),
                    KeyBy::Tenant => "tenant".to_owned(),
                };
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
                })
            })
            .as_ref()
    }

    /// Override the distinct-bucket ceiling (default [`MAX_BUCKETS`]).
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
    fn make_room(&self, store: &mut HashMap<String, Bucket>, now: Instant) {
        if store.len() < self.max_buckets {
            return;
        }
        let cap = self.capacity as f64;
        let rate = self.rate_per_sec();
        // What this bucket would hold if it were touched right now.
        let projected = |b: &Bucket| {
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
        let bucket = store.entry(key.to_owned()).or_insert(Bucket {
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

    fn extract_key(&self, req: &Request<Body>) -> String {
        match &self.key_by {
            KeyBy::Ip => client_ip_key(req),
            // Hashed: a raw value can be hundreds of KB per bucket.
            KeyBy::Header(name) => req
                .headers()
                .get(*name)
                .and_then(|v| v.to_str().ok())
                .map(hash_discriminator)
                .unwrap_or_else(|| {
                    warn_missing_discriminator(name);
                    "<no-header>".to_owned()
                }),
            KeyBy::Global | KeyBy::Tenant => "<global>".to_owned(),
        }
    }

    /// The bucket key; [`KeyBy::Tenant`] may resolve the tenant first.
    async fn bucket_key(&self, req: Request<Body>) -> (Request<Body>, String) {
        if matches!(self.key_by, KeyBy::Tenant) {
            return tenant_key(req).await;
        }
        let key = self.extract_key(&req);
        (req, key)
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
    let (req, key) = cfg.bucket_key(req).await;
    match cfg.take(&key).await {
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
            let mut resp = crate::http::api_errors::ApiError::rate_limited_response(
                "rate limit exceeded",
                retry_secs,
            );
            let h = resp.headers_mut();
            h.insert("x-ratelimit-limit", cfg.capacity.into());
            h.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
            resp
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
        assert_eq!(super::tenant_key(req).await.1, "<unknown-tenant>");
    }

    use super::*;
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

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
            l.extract_key(&req)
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
            l.extract_key(&req)
        };
        let long = "s".repeat(64 * 1024);
        assert_eq!(key(&long).len(), 16);
        assert_eq!(key(&long), key(&long));
        assert_ne!(key(&long), key("other"));
        assert!(!key("secret-api-key").contains("secret"));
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
