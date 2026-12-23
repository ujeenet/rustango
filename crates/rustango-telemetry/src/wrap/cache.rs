use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rustango::cache::{BoxedCache, Cache, CacheError};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::{bytes, failed, is_recorded, part_span, watched};

/// `cache` with a span for each call, such as `cache.get`: how long it took,
/// `cache.hit` and `cache.bytes`. Never a key or a value.
///
/// Only calls inside a recorded request, job or task get one: limiters and
/// locks also use a cache between requests, and would fill the traces.
///
/// A cache that `[cache]` in the settings builds has no spans: build yours and
/// pass this one on. Switch on this crate's `postgres`, `mysql` or `sqlite`
/// feature, the one your app uses. Without it a program that calls this
/// function does not build: rustango could not see a database cache behind it.
pub fn traced_cache<C: Cache + ?Sized>(cache: Arc<C>) -> BoxedCache {
    #[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
    const {
        assert!(
            size_of::<&C>() == 0,
            "`traced_cache` needs the `postgres`, `mysql` or `sqlite` feature of rustango-telemetry"
        );
    }
    Arc::new(TracedCache { inner: cache })
}

struct TracedCache<C: ?Sized> {
    inner: Arc<C>,
}

/// Run `call` in a span named `name`, when something records it.
async fn watch<T>(
    name: &'static str,
    call: impl Future<Output = Result<T, CacheError>>,
    facts: impl FnOnce(&Span, &T),
) -> Result<T, CacheError> {
    if !is_recorded() {
        return call.await;
    }
    let span = part_span!("cache", "internal", name);
    watched(span, call, |span, out| match out {
        Ok(value) => facts(span, value),
        Err(e) => failed(span, kind(e)),
    })
    .await
}

fn nothing<T>(_: &Span, _: &T) {}

fn hit(span: &Span, found: &bool) {
    span.set_attribute("cache.hit", *found);
}

/// Whether a read found something, and how much.
fn read<T: AsRef<[u8]>>(span: &Span, value: &Option<T>) {
    span.set_attribute("cache.hit", value.is_some());
    if let Some(value) = value {
        span.set_attribute("cache.bytes", bytes(value.as_ref().len()));
    }
}

/// What a write of `len` bytes says.
fn wrote<T>(len: usize) -> impl FnOnce(&Span, &T) {
    move |span, _| span.set_attribute("cache.bytes", bytes(len))
}

// Each method calls the same one of the inner cache, also where the trait has a
// default: the default of a counter or a lock is not atomic, and that of
// `is_process_local` hides a weak store. `tests/wrappers_forward.rs` checks it.
#[rustango::async_trait]
impl<C: Cache + ?Sized> Cache for TracedCache<C> {
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        watch("cache.get", self.inner.get(key), read).await
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
        let call = self.inner.set(key, value, ttl);
        watch("cache.set", call, wrote(value.len())).await
    }

    async fn set_forever(&self, key: &str, value: &str) -> Result<(), CacheError> {
        let call = self.inner.set_forever(key, value);
        watch("cache.set_forever", call, wrote(value.len())).await
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<Bytes>, CacheError> {
        watch("cache.get_bytes", self.inner.get_bytes(key), read).await
    }

    async fn set_bytes(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let call = self.inner.set_bytes(key, value, ttl);
        watch("cache.set_bytes", call, wrote(value.len())).await
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        watch("cache.delete", self.inner.delete(key), nothing).await
    }

    async fn exists(&self, key: &str) -> Result<bool, CacheError> {
        watch("cache.exists", self.inner.exists(key), hit).await
    }

    async fn clear(&self) -> Result<(), CacheError> {
        watch("cache.clear", self.inner.clear(), nothing).await
    }

    fn is_process_local(&self) -> bool {
        self.inner.is_process_local()
    }

    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    fn as_database(&self) -> Option<&rustango::cache::DatabaseCache> {
        self.inner.as_database()
    }

    fn stores_nothing(&self) -> bool {
        self.inner.stores_nothing()
    }

    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        watch("cache.incr", self.inner.incr(key, by, ttl), nothing).await
    }

    async fn incr_within(
        &self,
        key: &str,
        by: u32,
        max: i64,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        let call = self.inner.incr_within(key, by, max, ttl);
        watch("cache.incr_within", call, nothing).await
    }

    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        let call = self.inner.add(key, value, ttl);
        watch("cache.add", call, wrote(value.len())).await
    }

    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        watch("cache.touch", self.inner.touch(key, ttl), hit).await
    }

    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        watch("cache.replace", self.inner.replace(key, value, ttl), hit).await
    }

    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        watch("cache.delete_if", self.inner.delete_if(key, expected), hit).await
    }

    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        let call = self.inner.touch_if(key, expected, ttl);
        watch("cache.touch_if", call, hit).await
    }

    async fn get_many(&self, keys: &[&str]) -> Result<HashMap<String, String>, CacheError> {
        let facts = |span: &Span, found: &HashMap<String, String>| {
            let len = found.values().map(String::len).sum();
            span.set_attribute("cache.bytes", bytes(len));
        };
        watch("cache.get_many", self.inner.get_many(keys), facts).await
    }

    async fn set_many(
        &self,
        entries: &[(&str, &str)],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let len = entries.iter().map(|(_, value)| value.len()).sum();
        let call = self.inner.set_many(entries, ttl);
        watch("cache.set_many", call, wrote(len)).await
    }

    async fn delete_many(&self, keys: &[&str]) -> Result<(), CacheError> {
        watch("cache.delete_many", self.inner.delete_many(keys), nothing).await
    }

    async fn has_key(&self, key: &str) -> Result<bool, CacheError> {
        watch("cache.has_key", self.inner.has_key(key), hit).await
    }

    async fn decr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        watch("cache.decr", self.inner.decr(key, by, ttl), nothing).await
    }

    async fn get_or(&self, key: &str, default: &str) -> Result<String, CacheError> {
        watch("cache.get_or", self.inner.get_or(key, default), nothing).await
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        let call = self.inner.delete_prefix(prefix);
        watch("cache.delete_prefix", call, nothing).await
    }

    async fn delete_prefixes(&self, prefixes: &[&str]) -> Result<(), CacheError> {
        let call = self.inner.delete_prefixes(prefixes);
        watch("cache.delete_prefixes", call, nothing).await
    }
}

fn kind(e: &CacheError) -> &'static str {
    match e {
        CacheError::Connection(_) => "connection",
        CacheError::Serialization(_) => "serialization",
        CacheError::Refused(_) => "refused",
        _ => "other",
    }
}
