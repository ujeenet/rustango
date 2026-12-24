//! The commerce domain, as a library.
//!
//! The library target exists because `src/bin/commerce_worker.rs` is
//! **its own crate**, not a module of `main.rs` — a binary under
//! `src/bin/` cannot see `mod commerce;` declared in another binary. So
//! anything both the server and the worker need has to live here.
//!
//! This matters more than it looks: the worker's whole job is to
//! register the same job types the server dispatches. A worker that
//! registers a different set — or none — picks up rows it has no
//! handler for and returns *without unlocking them*, stranding them
//! where `pending_count()` cannot see them. Sharing one module is what
//! makes "the same four types" structurally true rather than a comment.

pub mod commerce;

/// This build's tenant backend: each image builds with one backend feature.
#[cfg(feature = "postgres")]
pub type Db = rustango::sql::sqlx::Postgres;
#[cfg(all(not(feature = "postgres"), feature = "sqlite"))]
pub type Db = rustango::sql::sqlx::Sqlite;
#[cfg(all(not(feature = "postgres"), not(feature = "sqlite"), feature = "mysql"))]
pub type Db = rustango::sql::sqlx::MySql;

/// Tenant pool sizing, from the environment.
///
/// In the library because the server and the standalone worker must size
/// their pools the same way: a worker tier sized differently from the web
/// tier is how a fleet exhausts a database while every process looks
/// correctly configured. Twenty tenants at the default 16 connections,
/// times two processes, is 640 against Postgres's default 100.
#[must_use]
pub fn pool_config_from_env() -> rustango::tenancy::TenantPoolsConfig {
    fn var(name: &str) -> Option<u32> {
        std::env::var(name).ok().and_then(|v| v.parse().ok())
    }
    let mut cfg = rustango::tenancy::TenantPoolsConfig::default();
    if let Some(n) = var("TENANT_POOL_MAX_CONNECTIONS") {
        cfg.database_pool_max_connections = n;
    }
    if let Some(n) = var("TENANT_POOL_MIN_CONNECTIONS") {
        cfg.database_pool_min_connections = n;
    }
    if let Some(n) = var("TENANT_POOL_CACHE_MAX") {
        cfg.max_cached_database_pools = n as usize;
    }
    // Schema mode (Postgres) caches its pools separately.
    if let Some(n) = var("TENANT_POOL_SCOPED_CACHE_MAX") {
        cfg.max_cached_scoped_pools = n as usize;
    }
    // `0` lifts the limit.
    if let Some(n) = var("TENANT_POOL_BUILDS_PER_MINUTE") {
        cfg.max_pool_builds_per_minute = n;
    }
    cfg
}
