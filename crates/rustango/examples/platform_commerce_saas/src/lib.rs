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
//!
//! In this app it carries the tenant supervisor too, since the worker
//! needs exactly the same per-tenant queue fan-out the server does.

pub mod commerce;

/// This build's tenant backend: each image builds with one backend feature.
#[cfg(feature = "postgres")]
pub type Db = rustango::sql::sqlx::Postgres;
#[cfg(all(not(feature = "postgres"), feature = "sqlite"))]
pub type Db = rustango::sql::sqlx::Sqlite;
#[cfg(all(not(feature = "postgres"), not(feature = "sqlite"), feature = "mysql"))]
pub type Db = rustango::sql::sqlx::MySql;
