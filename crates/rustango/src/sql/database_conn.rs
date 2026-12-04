//! A tenant's database-mode connection. `tenancy` hands it out and re-exports
//! it; it sits here so `SqlExecutor` and `TempHost` stay sealed in `sql`.

use sqlx::pool::PoolConnection;
use sqlx::Database;

/// Owned, tenant-scoped connection. Database-mode only — there is no
/// schema variant. Deref's to `PoolConnection<DB>` so the inner sqlx
/// connection is reachable for query macros / ORM helpers.
pub struct DatabaseConn<DB: Database> {
    inner: PoolConnection<DB>,
    /// The tenant's pool, so audit rows in its transactions keep the source.
    #[cfg_attr(not(any(feature = "mysql", feature = "sqlite")), allow(dead_code))]
    pool: crate::sql::PoolId,
}

impl<DB: Database> DatabaseConn<DB> {
    /// `inner`, checked out of `pool`.
    pub(crate) fn new(inner: PoolConnection<DB>, pool: &crate::sql::Pool) -> Self {
        let pool = crate::sql::PoolId::of(pool);
        Self { inner, pool }
    }

    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    pub(crate) fn pool_id(&self) -> &crate::sql::PoolId {
        &self.pool
    }

    /// The driver connection and its pool, for a [`crate::sql::TempConn`].
    pub(crate) fn into_parts(self) -> (PoolConnection<DB>, crate::sql::PoolId) {
        (self.inner, self.pool)
    }

    /// [`Self::into_parts`] put back together.
    pub(crate) fn from_parts(inner: PoolConnection<DB>, pool: crate::sql::PoolId) -> Self {
        Self { inner, pool }
    }
}

impl<DB: Database> std::ops::Deref for DatabaseConn<DB> {
    type Target = PoolConnection<DB>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<DB: Database> std::ops::DerefMut for DatabaseConn<DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
