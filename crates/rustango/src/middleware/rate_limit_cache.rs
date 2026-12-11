//! Distributed rate limiting via the [`Cache`](crate::cache::Cache) trait.
//!
//! One counter per `(key, window)` pair, held in the cache. With
//! `cache::RedisCache` the limit is shared: every process counts into
//! the same bucket via `INCRBY`. With `InMemoryCache` the limit is
//! **per process**, so N replicas allow N times the capacity — use it
//! for tests, not for a scaled deployment.
//!
//! ## Algorithm: fixed-window counter
//!
//! The bucket id is the window start in unix seconds
//! (`(now / window_secs) * window_secs`). Each request increments that
//! counter, and the counter expires with its window. No per-request
//! locks.
//!
//! The cost: a burst that straddles a window edge can reach
//! `2 * capacity` in one second. If you need smoothing, use the
//! in-process [`crate::middleware::rate_limit::RateLimitLayer`] or build a
//! sliding-window counter on the same `Cache` trait.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::rate_limit::KeyBy;
//! use rustango::middleware::rate_limit_cache::{CacheRateLimitLayer, CacheRateLimitRouterExt};
//! use rustango::cache::RedisCache;
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! let cache: rustango::cache::BoxedCache =
//!     Arc::new(RedisCache::connect("redis://localhost").await?);
//!
//! let app = axum::Router::new()
//!     .route("/api/login", axum::routing::post(login))
//!     .cache_rate_limit(
//!         CacheRateLimitLayer::new(cache, 5, Duration::from_secs(60))
//!             .key_by(KeyBy::Ip)
//!             .key_prefix("login"),
//!     );
//! ```

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Response};
use axum::middleware::Next;
use axum::Router;

use crate::cache::keyspace::{Area, KeySpace};
use crate::cache::{BoxedCache, OnStoreError};
use crate::middleware::rate_limit::{KeyBy, RateLimitLayer, TenantBucket};

/// Where a request counts.
enum Bucket {
    /// A platform-wide discriminator: IP, header hash, or a fixed name.
    Shared(String),
    /// One tenant's [`KeyBy::Tenant`] bucket.
    #[cfg(feature = "tenancy")]
    Tenant(crate::core::tenant::TenantSlug),
}

impl Bucket {
    /// The in-process limiter's key for the same bucket.
    fn local_key(&self) -> String {
        match self {
            Self::Shared(key) => key.clone(),
            #[cfg(feature = "tenancy")]
            Self::Tenant(t) => t.namespace(),
        }
    }
}

/// Warn once per process that the limiter could not derive a
/// per-client key and fell back to one shared bucket, which turns it
/// into a site-wide throttle. One line only, so a hot path cannot
/// flood the logs.
fn warn_missing_discriminator(what: &str) {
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

/// Fixed-window counter rate limiter backed by a [`Cache`](crate::cache::Cache).
///
/// Cheap to clone (everything is `Arc`-wrapped or `Copy`).
#[derive(Clone)]
pub struct CacheRateLimitLayer {
    cache: BoxedCache,
    capacity: u32,
    window: Duration,
    key_by: KeyBy,
    /// Prefix for cache keys. Distinguishes multiple limiters that share
    /// the same cache (e.g. `"login"` vs `"signup"`).
    key_prefix: Arc<String>,
    on_store_error: OnStoreError,
}

impl CacheRateLimitLayer {
    /// New limiter: `capacity` requests per `window`, keyed by IP.
    #[must_use]
    pub fn new(cache: BoxedCache, capacity: u32, window: Duration) -> Self {
        Self {
            cache,
            capacity,
            window,
            key_by: KeyBy::Ip,
            key_prefix: Arc::new("rl".to_owned()),
            on_store_error: OnStoreError::Allow,
        }
    }

    /// What a cache error does: [`OnStoreError::Allow`] (the default) lets
    /// the request through uncounted; [`OnStoreError::Deny`] answers `429`.
    #[must_use]
    pub fn on_store_error(mut self, policy: OnStoreError) -> Self {
        self.on_store_error = policy;
        self
    }

    #[must_use]
    pub fn key_by(mut self, key_by: KeyBy) -> Self {
        self.key_by = key_by;
        self
    }

    #[must_use]
    pub fn key_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_prefix = Arc::new(prefix.into());
        self
    }

    fn extract_key(&self, req: &Request<Body>) -> String {
        match &self.key_by {
            KeyBy::Ip => crate::middleware::rate_limit::client_ip_key(req),
            // Hash the header value, never store it raw. With
            // `authorization` or `x-api-key` the value is a live
            // credential, and this counter lives in a shared cache, so
            // a raw key would hand it to anyone who can list keys
            // (`SCAN`, an RDB dump).
            KeyBy::Header(name) => req
                .headers()
                .get(*name)
                .and_then(|v| v.to_str().ok())
                .map(crate::middleware::rate_limit::hash_discriminator)
                .unwrap_or_else(|| {
                    warn_missing_discriminator(name);
                    "<no-header>".to_owned()
                }),
            KeyBy::Global | KeyBy::Tenant => "<global>".to_owned(),
        }
    }

    /// The bucket; [`KeyBy::Tenant`] may resolve the tenant first.
    async fn bucket(&self, req: Request<Body>) -> (Request<Body>, Bucket) {
        if matches!(self.key_by, KeyBy::Tenant) {
            let (req, bucket) = crate::middleware::rate_limit::tenant_bucket(req).await;
            let bucket = match bucket {
                #[cfg(feature = "tenancy")]
                TenantBucket::Tenant(t) => Bucket::Tenant(t),
                TenantBucket::Fixed(name) => Bucket::Shared(name.to_owned()),
            };
            return (req, bucket);
        }
        let key = self.extract_key(&req);
        (req, Bucket::Shared(key))
    }

    fn window_secs(&self) -> u64 {
        self.window.as_secs().max(1)
    }

    /// `(now, window_start)` in unix seconds.
    fn window_now(&self) -> (u64, u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        (now, (now / self.window_secs()) * self.window_secs())
    }

    fn cache_key(&self, key: &str, window_start: u64) -> String {
        self.bucket_cache_key(&Bucket::Shared(key.to_owned()), window_start)
    }

    /// `<prefix>:<key>:<window>`; `tenant:#org:<id>:<slug>:rl:<prefix>:<window>` for a tenant.
    fn bucket_cache_key(&self, bucket: &Bucket, window_start: u64) -> String {
        let prefix = self.key_prefix.as_str();
        match bucket {
            Bucket::Shared(key) => {
                KeySpace::Global.key(Area::Rl, &format!("{prefix}:{key}:{window_start}"))
            }
            #[cfg(feature = "tenancy")]
            Bucket::Tenant(t) => {
                KeySpace::Tenant(t.clone()).key(Area::Rl, &format!("{prefix}:{window_start}"))
            }
        }
    }

    fn retry_after(&self, now: u64, window_start: u64) -> u64 {
        (window_start + self.window_secs())
            .saturating_sub(now)
            .max(1)
    }

    /// Take one slot from the bucket for `key`. On success returns
    /// `(current_count, reset_at_unix_secs)`.
    ///
    /// # Errors
    /// `Err(retry_after_secs)` when the limit is hit. On a cache error,
    /// [`Self::on_store_error`] decides: by default the request is
    /// allowed and `Ok((0, 0))` returned, so a short cache outage does not
    /// block all traffic; [`OnStoreError::Deny`] returns `Err(1)`.
    pub async fn take(&self, key: &str) -> Result<(u32, u64), u64> {
        self.take_in(&Bucket::Shared(key.to_owned()), None).await
    }

    /// With `fallback`, an allowed cache error counts there instead of
    /// passing uncounted.
    async fn take_in(
        &self,
        bucket: &Bucket,
        fallback: Option<&RateLimitLayer>,
    ) -> Result<(u32, u64), u64> {
        match self.try_take_in(bucket).await {
            Ok(r) => r
                .map(|(count, window_start)| (count, window_start + self.window_secs()))
                .map_err(|(retry_after, _)| retry_after),
            Err(e) if self.on_store_error == OnStoreError::Deny => {
                tracing::error!(target: "rustango::rate_limit_cache", error = %e, "rate-limit cache incr failed; refusing request");
                Err(1)
            }
            Err(e) => match fallback {
                Some(local) => {
                    tracing::warn!(target: "rustango::rate_limit_cache", error = %e, "rate-limit cache incr failed; counting in process");
                    local
                        .take(&bucket.local_key())
                        .await
                        .map(|(left, _)| (self.capacity.saturating_sub(left), 0))
                }
                None => {
                    // Fail-open: cache outage shouldn't deny all traffic.
                    tracing::warn!(target: "rustango::rate_limit_cache", error = %e, "rate-limit cache incr failed; allowing request");
                    Ok((0, 0))
                }
            },
        }
    }

    /// [`Self::take`] that reports a cache error: `Ok((count, window_start))`,
    /// or `Err((retry_after_secs, window_start))` when full.
    pub(crate) async fn try_take(
        &self,
        key: &str,
    ) -> Result<Result<(u32, u64), (u64, u64)>, crate::cache::CacheError> {
        self.try_take_in(&Bucket::Shared(key.to_owned())).await
    }

    async fn try_take_in(
        &self,
        bucket: &Bucket,
    ) -> Result<Result<(u32, u64), (u64, u64)>, crate::cache::CacheError> {
        let (now, window_start) = self.window_now();
        let count = self
            .cache
            .incr(
                &self.bucket_cache_key(bucket, window_start),
                1,
                Some(Duration::from_secs(self.window_secs())),
            )
            .await?;
        Ok(if count > i64::from(self.capacity) {
            Err((self.retry_after(now, window_start), window_start))
        } else {
            // Fits in u32: capacity is u32 and the check above passed.
            Ok((u32::try_from(count).unwrap_or(u32::MAX), window_start))
        })
    }

    /// [`Self::try_take`] without counting: `Err(retry_after_secs)` when full.
    #[cfg(feature = "admin")] // only `login_throttle` calls it
    pub(crate) async fn try_peek(
        &self,
        key: &str,
    ) -> Result<Result<(), u64>, crate::cache::CacheError> {
        let (now, window_start) = self.window_now();
        let count = self
            .cache
            .get(&self.cache_key(key, window_start))
            .await?
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        Ok(if count >= i64::from(self.capacity) {
            Err(self.retry_after(now, window_start))
        } else {
            Ok(())
        })
    }

    /// Refund a slot [`Self::try_take`] counted in `window_start`. A past
    /// window has expired, and a counter is never taken below 0: an
    /// evicted key would otherwise hand out an extra slot.
    pub(crate) async fn give_back_at(&self, key: &str, window_start: u64) {
        if self.window_now().1 != window_start {
            return;
        }
        let ttl = Some(Duration::from_secs(self.window_secs()));
        let cache_key = self.cache_key(key, window_start);
        let current = self.cache.get(&cache_key).await;
        if !matches!(&current, Ok(Some(v)) if v.parse::<i64>().is_ok_and(|n| n > 0)) {
            return;
        }
        match self.cache.decr(&cache_key, 1, ttl).await {
            // Evicted between the read and the decr: undo it.
            Ok(n) if n < 0 => {
                let _ = self.cache.incr(&cache_key, 1, ttl).await;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(target: "rustango::rate_limit_cache", cache_key, error = %e, "rate-limit cache refund failed")
            }
        }
    }

    /// The key prefix of every window's counter of `key`, in [`Self::cache`].
    #[cfg(all(feature = "admin", feature = "tenancy"))] // only `login_throttle` calls it
    pub(crate) fn counter_prefix(&self, key: &str) -> String {
        KeySpace::Global.key(Area::Rl, &format!("{}:{key}:", self.key_prefix.as_str()))
    }

    /// The cache the counters live in.
    pub(crate) fn cache(&self) -> &BoxedCache {
        &self.cache
    }
}

/// Extension trait — apply a cache-backed rate-limit layer to a router.
pub trait CacheRateLimitRouterExt {
    #[must_use]
    fn cache_rate_limit(self, layer: CacheRateLimitLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> CacheRateLimitRouterExt for Router<S> {
    fn cache_rate_limit(self, layer: CacheRateLimitLayer) -> Self {
        crate::cache::note_cache(crate::cache::SecurityStore::RateLimit, layer.cache.as_ref());
        let cfg = Arc::new(layer);
        self.layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let cfg = cfg.clone();
                async move { handle(cfg, req, next).await }
            },
        ))
    }
}

async fn handle(cfg: Arc<CacheRateLimitLayer>, req: Request<Body>, next: Next) -> Response<Body> {
    serve(&cfg, None, req, next).await
}

/// Count `req` in `cfg`, or in `fallback` on an allowed cache error.
pub(crate) async fn serve(
    cfg: &CacheRateLimitLayer,
    fallback: Option<&RateLimitLayer>,
    req: Request<Body>,
    next: Next,
) -> Response<Body> {
    let (req, bucket) = cfg.bucket(req).await;
    match cfg.take_in(&bucket, fallback).await {
        Ok((count, reset_at)) => {
            let mut response = next.run(req).await;
            let remaining = i64::from(cfg.capacity).saturating_sub(i64::from(count));
            let _ = response.headers_mut().insert(
                "x-ratelimit-limit",
                HeaderValue::from_str(&cfg.capacity.to_string())
                    .unwrap_or(HeaderValue::from_static("0")),
            );
            let _ = response.headers_mut().insert(
                "x-ratelimit-remaining",
                HeaderValue::from_str(&remaining.max(0).to_string())
                    .unwrap_or(HeaderValue::from_static("0")),
            );
            if reset_at > 0 {
                let _ = response.headers_mut().insert(
                    "x-ratelimit-reset",
                    HeaderValue::from_str(&reset_at.to_string())
                        .unwrap_or(HeaderValue::from_static("0")),
                );
            }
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
    use super::*;
    use crate::cache::InMemoryCache;

    fn layer(capacity: u32, window_secs: u64) -> CacheRateLimitLayer {
        let cache: BoxedCache = Arc::new(InMemoryCache::new());
        CacheRateLimitLayer::new(cache, capacity, Duration::from_secs(window_secs))
            .key_prefix("test")
    }

    #[test]
    fn header_value_is_hashed_not_stored_raw() {
        // A secret header value must never appear verbatim in a
        // cache key.
        let secret = "super-secret-api-key-abc123";
        let h = crate::middleware::rate_limit::hash_discriminator(secret);
        assert_ne!(h, secret, "value must be transformed");
        assert!(
            !h.contains("secret"),
            "raw secret must not leak into the key"
        );
        assert_eq!(h.len(), 16, "expected a 16-hex-char digest prefix");
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        // Deterministic: the same client hashes to the same bucket.
        assert_eq!(h, crate::middleware::rate_limit::hash_discriminator(secret));
        // Distinct values → distinct keys.
        assert_ne!(
            h,
            crate::middleware::rate_limit::hash_discriminator("a-different-key")
        );
    }

    /// `KeyBy::Tenant`: a bucket per tenant, one for unresolved tenants,
    /// and `Global` stays one platform-wide bucket.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn key_by_tenant_counts_each_tenant_apart() {
        use crate::core::tenant::{RequestTenant, TenantSlug};
        use tower::ServiceExt as _;
        let marked = |key_by: KeyBy| {
            axum::Router::new()
                .route("/", axum::routing::get(|| async { "ok" }))
                .cache_rate_limit(layer(1, 60).key_by(key_by))
                .layer(axum::middleware::from_fn(
                    |mut req: Request<Body>, next: Next| async move {
                        let t = match req.headers().get("x-org").map(|v| v.as_bytes()) {
                            Some(b"1") => RequestTenant::Tenant(TenantSlug::new(1, "acme")),
                            Some(b"2") => RequestTenant::Tenant(TenantSlug::new(2, "acme")),
                            _ => RequestTenant::Unknown,
                        };
                        req.extensions_mut().insert(t);
                        next.run(req).await
                    },
                ))
        };
        let status = |app: &axum::Router, org: &'static str| {
            let app = app.clone();
            async move {
                let req = axum::http::Request::get("/")
                    .header("x-org", org)
                    .body(Body::empty())
                    .unwrap();
                app.oneshot(req).await.unwrap().status().as_u16()
            }
        };
        let app = marked(KeyBy::Tenant);
        assert_eq!(status(&app, "1").await, 200);
        assert_eq!(status(&app, "1").await, 429);
        assert_eq!(
            status(&app, "2").await,
            200,
            "a reused slug shares a bucket"
        );
        assert_eq!(status(&app, "x").await, 200);
        assert_eq!(
            status(&app, "y").await,
            429,
            "unknown tenants share one bucket"
        );
        let app = marked(KeyBy::Global);
        assert_eq!(status(&app, "1").await, 200);
        assert_eq!(status(&app, "2").await, 429, "Global is platform-wide");
    }

    #[tokio::test]
    async fn first_n_under_capacity_succeed() {
        let l = layer(3, 60);
        for _ in 0..3 {
            assert!(l.take("alice").await.is_ok());
        }
    }

    #[tokio::test]
    async fn n_plus_one_returns_retry_after() {
        let l = layer(2, 60);
        assert!(l.take("alice").await.is_ok());
        assert!(l.take("alice").await.is_ok());
        let err = l.take("alice").await.unwrap_err();
        assert!(err >= 1, "retry_after must be at least 1 sec, got {err}");
    }

    #[tokio::test]
    async fn separate_keys_have_independent_counters() {
        let l = layer(1, 60);
        assert!(l.take("alice").await.is_ok());
        assert!(l.take("alice").await.is_err());
        // Different key — fresh bucket
        assert!(l.take("bob").await.is_ok());
    }

    #[tokio::test]
    async fn separate_prefixes_have_independent_counters() {
        let cache: BoxedCache = Arc::new(InMemoryCache::new());
        let a =
            CacheRateLimitLayer::new(cache.clone(), 1, Duration::from_secs(60)).key_prefix("login");
        let b = CacheRateLimitLayer::new(cache, 1, Duration::from_secs(60)).key_prefix("signup");
        assert!(a.take("alice").await.is_ok());
        assert!(a.take("alice").await.is_err());
        // b uses a different prefix — same key gets its own counter
        assert!(b.take("alice").await.is_ok());
    }

    #[tokio::test]
    async fn count_returned_increases_per_call() {
        let l = layer(5, 60);
        let (c1, _) = l.take("k").await.unwrap();
        let (c2, _) = l.take("k").await.unwrap();
        let (c3, _) = l.take("k").await.unwrap();
        assert_eq!((c1, c2, c3), (1, 2, 3));
    }

    #[tokio::test]
    async fn reset_at_advances_with_window() {
        let l = layer(1, 60);
        let (_, reset_at) = l.take("k").await.unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // reset_at must be in the future and within one window-length.
        assert!(reset_at > now);
        assert!(reset_at <= now + 60);
    }

    /// A refund to an evicted counter does not make it negative.
    #[tokio::test]
    async fn refund_never_goes_below_zero() {
        let l = layer(1, 3600);
        let (_, window) = l.try_take("k").await.unwrap().unwrap();
        let key = l.cache_key("k", window);
        l.cache.delete(&key).await.unwrap();
        l.give_back_at("k", window).await;
        let v = l.cache.get(&key).await.unwrap();
        assert!(
            v.as_deref().is_none_or(|v| v == "0"),
            "counter went to {v:?}"
        );
        assert!(l.try_take("k").await.unwrap().is_ok());
        assert!(l.try_take("k").await.unwrap().is_err(), "an extra slot");
    }

    /// A refund for a past window touches neither that window nor this one.
    #[tokio::test]
    async fn refund_after_the_window_changed_is_dropped() {
        let l = layer(1, 3600);
        let (_, window) = l.try_take("k").await.unwrap().unwrap();
        let past = window - 3600;
        l.give_back_at("k", past).await;
        assert_eq!(l.cache.get(&l.cache_key("k", past)).await.unwrap(), None);
        assert!(
            l.try_take("k").await.unwrap().is_err(),
            "this window refunded"
        );
    }

    /// A cache error passes uncounted by default and answers 429 under `Deny`.
    #[tokio::test]
    async fn a_cache_error_follows_the_policy() {
        use tower::ServiceExt as _;
        let down: BoxedCache = Arc::new(crate::cache::testing::Down);
        let l = CacheRateLimitLayer::new(down, 1, Duration::from_secs(60)).key_by(KeyBy::Global);
        assert_eq!(l.take("k").await, Ok((0, 0)));
        assert_eq!(l.take("k").await, Ok((0, 0)));
        let hit = |l: CacheRateLimitLayer| async move {
            let app = Router::new()
                .route("/", axum::routing::get(|| async { "ok" }))
                .cache_rate_limit(l);
            let req = Request::builder().uri("/").body(Body::empty()).unwrap();
            app.oneshot(req).await.unwrap().status()
        };
        assert_eq!(hit(l.clone()).await, 200);
        let deny = l.on_store_error(OnStoreError::Deny);
        assert_eq!(deny.take("k").await, Err(1));
        assert_eq!(hit(deny).await, 429);
    }
}
