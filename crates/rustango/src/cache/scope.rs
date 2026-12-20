//! The tenant view of one root cache for a request: one call, not a
//! `TenantSlug` built by hand at every call site.
//!
//! ```ignore
//! let scope = CacheScope::from_request(&root, &mut parts).await?; // None: tenant unknown
//! let session = scope.sessions().load(&sid).await?;
//! let beta = scope.flags().is_enabled_for("beta", &user_id).await;
//!
//! // A job, for each tenant: every key is `tenant:#org:<id>:<slug>:<area>:…`.
//! let locks = CacheScope::for_tenant(root.clone(), &tenant).locks();
//! ```

use super::keyspace::{Area, KeySpace};
use super::{BoxedCache, CacheError, ScopedCache};
use crate::core::tenant::{RequestTenant, TenantSlug};

/// A root cache and the request's tenant. Cheap to clone.
#[derive(Clone)]
pub struct CacheScope {
    root: BoxedCache,
    space: KeySpace,
}

impl CacheScope {
    /// The scope of the request's [`RequestTenant`]: global when no tenant
    /// matched. `None` when resolution failed, or when no tenant context is
    /// mounted or stored: nothing may be shared then. A single-db app uses
    /// `SessionStore::new(root)` and `FeatureFlags::new(root)` directly.
    pub async fn from_request(
        root: &BoxedCache,
        parts: &mut axum::http::request::Parts,
    ) -> Option<Self> {
        if RequestTenant::unmounted(&parts.extensions) {
            return None;
        }
        let space = KeySpace::of_request(parts).await.ok()?;
        Some(Self {
            root: root.clone(),
            space,
        })
    }

    /// One tenant's scope, for a job or the scheduler.
    #[must_use]
    pub fn for_tenant(root: BoxedCache, tenant: &TenantSlug) -> Self {
        Self {
            root,
            space: KeySpace::Tenant(tenant.clone()),
        }
    }

    /// The platform-wide scope: keys as without tenancy.
    #[must_use]
    pub fn global(root: BoxedCache) -> Self {
        Self {
            root,
            space: KeySpace::Global,
        }
    }

    /// The request's tenant; `None` for a global request.
    #[must_use]
    pub fn tenant(&self) -> Option<&TenantSlug> {
        self.space.tenant()
    }

    /// App keys: `tenant:#org:<id>:<slug>:app:<key>`, or bare for global.
    /// A tenant's `clear()` keeps its locks, sessions and markers. A global
    /// scope's `clear()` is refused (`CacheError::Refused`): it would delete
    /// every tenant's keys; call the root cache's `clear()` on purpose.
    #[must_use]
    pub fn app(&self) -> BoxedCache {
        ScopedCache::in_space(self.root.clone(), self.space.clone(), Area::App).boxed()
    }

    /// Locks of this tenant; process-wide for a global scope.
    #[must_use]
    pub fn locks(&self) -> crate::cache::distributed_lock::DistributedLock {
        crate::cache::distributed_lock::DistributedLock::in_space(
            self.root.clone(),
            self.space.clone(),
        )
    }

    /// At most `permits` holders at once for this tenant, over every process;
    /// platform-wide for a global scope. A permit is renewed while held and
    /// ends `ttl` after a crash.
    ///
    /// # Errors
    /// More than 256 permits, or a `ttl` under 30 s.
    pub fn semaphore(
        &self,
        name: impl Into<String>,
        permits: std::num::NonZeroU32,
        ttl: std::time::Duration,
    ) -> Result<super::semaphore::Semaphore, super::semaphore::SemaphoreError> {
        let (root, space) = self.parts();
        super::semaphore::Semaphore::in_space(root, space, name.into(), permits, ttl)
    }

    /// Values of this tenant kept in this process and checked against a shared
    /// stamp; see [`StampedCache`](super::StampedCache). `capacity` is per
    /// tenant; `max_age` bounds a value whose invalidation was lost.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    #[must_use]
    pub fn stamped<V: Clone + Send + Sync + 'static>(
        &self,
        name: impl Into<String>,
        capacity: usize,
        max_age: std::time::Duration,
    ) -> super::StampedCache<V> {
        let (root, space) = self.parts();
        super::StampedCache::in_space(root, space, name.into(), capacity, max_age)
    }

    /// Sessions of this tenant; unscoped for a global request.
    #[cfg(feature = "sessions")]
    #[must_use]
    pub fn sessions(&self) -> crate::auth::session_store::SessionStore {
        crate::auth::session_store::SessionStore::new(self.root.clone())
            .in_space(self.space.clone())
    }

    /// Feature flags with this tenant's per-user overrides.
    #[must_use]
    pub fn flags(&self) -> crate::cache::feature_flags::FeatureFlags {
        crate::cache::feature_flags::FeatureFlags::new(self.root.clone())
            .in_space(self.space.clone())
    }

    /// The root cache and the key space, for a store built on this scope.
    pub(crate) fn parts(&self) -> (BoxedCache, KeySpace) {
        (self.root.clone(), self.space.clone())
    }

    /// Delete every key of this tenant from the root, in every area.
    /// A global scope deletes nothing.
    ///
    /// # Errors
    /// The backend's `delete_prefixes` error.
    pub async fn purge(&self) -> Result<(), CacheError> {
        let prefixes = self.space.purge_prefixes();
        if prefixes.is_empty() {
            return Ok(());
        }
        let refs: Vec<&str> = prefixes.iter().map(String::as_str).collect();
        self.root.delete_prefixes(&refs).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two tenants on one root cache: each has its own permits and values.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    #[tokio::test]
    async fn tenants_on_one_cache_share_no_permit_and_no_value() {
        let root: BoxedCache = std::sync::Arc::new(crate::cache::InMemoryCache::new());
        let of = |id, slug| CacheScope::for_tenant(root.clone(), &TenantSlug::new(id, slug));
        let (one, age) = (
            std::num::NonZeroU32::MIN,
            std::time::Duration::from_secs(30),
        );
        let mut held = Vec::new();
        for (id, scope) in [(1, of(1, "acme")), (2, of(2, "globex"))] {
            let permit = scope
                .semaphore("api", one, age)
                .unwrap()
                .try_acquire()
                .await;
            held.push(permit.expect("another tenant took the permit"));
            let values = scope.stamped::<i32>("c", 10, age);
            let value = values.get_or_load("k", || async { Ok::<_, ()>(id) }).await;
            assert_eq!(value, Ok(id), "another tenant's value");
        }
    }

    /// No tenant context mounted: no scope, so a session cannot load across hosts.
    #[tokio::test]
    async fn no_context_gives_no_scope() {
        let root: BoxedCache = std::sync::Arc::new(crate::cache::InMemoryCache::new());
        let mut parts = axum::http::Request::new(()).into_parts().0;
        assert!(CacheScope::from_request(&root, &mut parts).await.is_none());
        parts.extensions.insert(RequestTenant::Global);
        assert!(CacheScope::from_request(&root, &mut parts).await.is_some());
    }
}
