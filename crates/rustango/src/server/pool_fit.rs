//! Whether the per-core runtime can split the database pools. One it cannot
//! split makes requests slower without a sign of it.

use super::shutdown::ServeOptions;
use crate::sql;
use crate::sql::Pool;

/// Why `pool` does not fit the per-core runtime, and what to set.
pub(crate) fn small_pool(options: ServeOptions, pool: &Pool) -> Option<String> {
    let cores = options.cores()?;
    let (max, needed) = pool.too_small_for(cores)?;
    Some(format!(
        "the per-core runtime needs a bigger database pool: {max} connections cannot be \
         split between {cores} cores, so all cores share them and database requests can be \
         slower than on the shared runtime. Set `[database] pool_max_size` (or {}) to at \
         least {needed}, or `[server] runtime` to \"shared\"",
        sql::MAX_CONNECTIONS_ENV
    ))
}

/// Log [`small_pool`], once per start.
pub(crate) fn warn_small_pool(options: ServeOptions, pool: &Pool) {
    if let Some(why) = small_pool(options, pool) {
        tracing::warn!(target: "rustango::server", "{why}");
    }
}

/// The same rule for the tenants' pools. No warning: they are many, and
/// small ones can be the right choice.
#[cfg(feature = "tenancy")]
pub(crate) fn note_small_tenant_pools(
    options: ServeOptions,
    pools: &crate::tenancy::TenantPoolsConfig,
) {
    let Some(cores) = options.cores() else {
        return;
    };
    let needed = sql::smallest_split_pool(cores);
    let database = pools.database_pool_max_connections;
    let scoped = pools.scoped_pool_max_connections;
    if (database.min(scoped) as usize) < needed {
        tracing::info!(
            target: "rustango::server",
            database_pool_max_connections = database,
            scoped_pool_max_connections = scoped,
            "a tenant's pool is split between the cores from {needed} connections on; all \
             cores share a smaller one, which can be slower than on the shared runtime",
        );
    }
}

#[cfg(all(test, feature = "sqlite", not(windows)))]
mod tests {
    use super::*;
    use crate::server::shutdown::options::ServeRuntime;

    /// The rule at its edge, and with nothing to say.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pool_too_small_to_split_is_reported_with_the_size_to_set() {
        let tmp = tempfile::tempdir().unwrap();
        let file = format!("sqlite:{}?mode=rwc", tmp.path().join("a.db").display());
        let pool = |url: &str, max| {
            let pool = crate::sql::SqlitePoolOptions::new()
                .max_connections(max)
                .connect_lazy(url)
                .unwrap();
            Pool::from(pool)
        };
        let per_core = ServeOptions::on(ServeRuntime::PerCore);
        let said = small_pool(per_core, &pool(&file, 9)).expect("9 < 10");
        for part in ["9 connections", "4 cores", "at least 10", "pool_max_size"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert_eq!(small_pool(per_core, &pool(&file, 10)), None);
        // Never split, so no size helps.
        assert_eq!(small_pool(per_core, &pool("sqlite::memory:", 1)), None);
        let shared = ServeOptions::on(ServeRuntime::Shared);
        assert_eq!(small_pool(shared, &pool(&file, 1)), None);
    }
}
