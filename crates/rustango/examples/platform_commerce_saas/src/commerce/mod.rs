//! `commerce` — the domain, multi-tenant.
//!
//! Scaffolded by `manage startapp commerce`, then filled in. The twin
//! of this module lives in `platform_commerce`. `models.rs`,
//! `serializers.rs`, `jobs.rs` and `probes.rs` are byte for byte
//! identical there; `urls.rs` differs only in swapping
//! `router_pool` for `tenant_router`. `job_pool.rs` is the one place the
//! job files differ: here a job's pool comes from the tenant's worker.

pub mod job_pool;
pub mod jobs;
pub mod ledger;
pub mod models;
pub mod probes;
pub mod serializers;
pub mod urls;
pub mod views;

#[cfg(test)]
mod tests;
