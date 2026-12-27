//! A cache whose calls the [observer](crate::observe) hears.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use super::{BoxedCache, Cache, CacheError};
use crate::observe::{self, End, Part, Work};

/// `cache` with each call told to the [observer](crate::observe): what was
/// called, how it ended, and how much was read. Never a key or a value.
///
/// Wrap a cache you build yourself. One from `[cache]` in the settings is
/// wrapped already, and wrapping it again does nothing. Without an observer
/// it returns `cache` as it is, so install that first.
///
/// ```
/// use rustango::cache::{self, BoxedCache, InMemoryCache};
/// use std::sync::Arc;
///
/// let cache: BoxedCache = cache::observed(Arc::new(InMemoryCache::new()));
/// ```
#[must_use]
pub fn observed(cache: BoxedCache) -> BoxedCache {
    if !observe::wants(Part::Cache) || cache.without_observer().is_some() {
        return cache;
    }
    Arc::new(Observed { inner: cache })
}

/// The cache of a security store: a limit, a lockout or a used token must not
/// show in a trace.
pub(crate) fn unobserved(cache: BoxedCache) -> BoxedCache {
    cache.without_observer().unwrap_or(cache)
}

struct Observed {
    inner: BoxedCache,
}

async fn watch<T, F>(
    op: &'static str,
    call: impl FnOnce() -> F,
    done: impl FnOnce(&T) -> End,
) -> Result<T, CacheError>
where
    F: Future<Output = Result<T, CacheError>>,
{
    observe::watched(observe::begin(&Work::cache(op)), call, |out| match out {
        Ok(value) => done(value),
        Err(e) => End::Failed(kind(e)),
    })
    .await
}

fn nothing<T>(_: &T) -> End {
    End::done()
}

fn hit(found: &bool) -> End {
    End::hit(*found)
}

fn read<T: AsRef<[u8]>>(value: &Option<T>) -> End {
    End::read(value.as_ref().map(|v| v.as_ref().len()))
}

/// What a write of `len` bytes says.
fn wrote<T>(len: usize) -> impl FnOnce(&T) -> End {
    move |_| End::moved(len)
}

// Each method calls the same one of the inner cache, also where the trait has a
// default: the default of a counter or a lock is not atomic, and that of
// `is_process_local` hides a weak store. `tests/observed_forward.rs` checks it.
#[async_trait::async_trait]
impl Cache for Observed {
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        watch("get", || self.inner.get(key), read).await
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
        let call = || self.inner.set(key, value, ttl);
        watch("set", call, wrote(value.len())).await
    }

    async fn set_forever(&self, key: &str, value: &str) -> Result<(), CacheError> {
        let call = || self.inner.set_forever(key, value);
        watch("set_forever", call, wrote(value.len())).await
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<Bytes>, CacheError> {
        watch("get_bytes", || self.inner.get_bytes(key), read).await
    }

    async fn set_bytes(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let call = || self.inner.set_bytes(key, value, ttl);
        watch("set_bytes", call, wrote(value.len())).await
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        watch("delete", || self.inner.delete(key), nothing).await
    }

    async fn exists(&self, key: &str) -> Result<bool, CacheError> {
        watch("exists", || self.inner.exists(key), hit).await
    }

    async fn clear(&self) -> Result<(), CacheError> {
        watch("clear", || self.inner.clear(), nothing).await
    }

    fn is_process_local(&self) -> bool {
        self.inner.is_process_local()
    }

    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    fn as_database(&self) -> Option<&super::DatabaseCache> {
        self.inner.as_database()
    }

    fn as_observed(&self) -> Option<&BoxedCache> {
        Some(&self.inner)
    }

    fn without_observer(&self) -> Option<BoxedCache> {
        Some(unobserved(self.inner.clone()))
    }

    fn stores_nothing(&self) -> bool {
        self.inner.stores_nothing()
    }

    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        watch("incr", || self.inner.incr(key, by, ttl), nothing).await
    }

    async fn incr_within(
        &self,
        key: &str,
        by: u32,
        max: i64,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        let call = || self.inner.incr_within(key, by, max, ttl);
        watch("incr_within", call, nothing).await
    }

    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        let call = || self.inner.add(key, value, ttl);
        watch("add", call, wrote(value.len())).await
    }

    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        watch("touch", || self.inner.touch(key, ttl), hit).await
    }

    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        watch("replace", || self.inner.replace(key, value, ttl), hit).await
    }

    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        watch("delete_if", || self.inner.delete_if(key, expected), hit).await
    }

    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        let call = || self.inner.touch_if(key, expected, ttl);
        watch("touch_if", call, hit).await
    }

    async fn get_many(&self, keys: &[&str]) -> Result<HashMap<String, String>, CacheError> {
        let found =
            |found: &HashMap<String, String>| End::moved(found.values().map(String::len).sum());
        watch("get_many", || self.inner.get_many(keys), found).await
    }

    async fn set_many(
        &self,
        entries: &[(&str, &str)],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let len = entries.iter().map(|(_, value)| value.len()).sum();
        watch("set_many", || self.inner.set_many(entries, ttl), wrote(len)).await
    }

    async fn delete_many(&self, keys: &[&str]) -> Result<(), CacheError> {
        watch("delete_many", || self.inner.delete_many(keys), nothing).await
    }

    async fn has_key(&self, key: &str) -> Result<bool, CacheError> {
        watch("has_key", || self.inner.has_key(key), hit).await
    }

    async fn decr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        watch("decr", || self.inner.decr(key, by, ttl), nothing).await
    }

    async fn get_or(&self, key: &str, default: &str) -> Result<String, CacheError> {
        watch("get_or", || self.inner.get_or(key, default), nothing).await
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        let call = || self.inner.delete_prefix(prefix);
        watch("delete_prefix", call, nothing).await
    }

    async fn delete_prefixes(&self, prefixes: &[&str]) -> Result<(), CacheError> {
        let call = || self.inner.delete_prefixes(prefixes);
        watch("delete_prefixes", call, nothing).await
    }
}

fn kind(e: &CacheError) -> &'static str {
    match e {
        CacheError::Connection(_) => "connection",
        CacheError::Serialization(_) => "serialization",
        CacheError::Refused(_) => "refused",
    }
}
