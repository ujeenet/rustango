//! Demo: extra columns on `rustango_users` via the
//! [`rustango::tenancy::TenantUserModel`] trait.
//!
//! See `README.md` for the runnable walkthrough. The library exposes
//! [`models::AppUser`] (the framework's `User` shape + two extra
//! columns) and [`api::router`] (a tiny JSON API showcasing how to
//! read those extras).

pub mod api;
pub mod models;

/// This build's database: each build turns on one backend feature.
#[cfg(feature = "postgres")]
pub type Db = rustango::sql::sqlx::Postgres;
#[cfg(all(not(feature = "postgres"), feature = "sqlite"))]
pub type Db = rustango::sql::sqlx::Sqlite;
#[cfg(all(not(feature = "postgres"), not(feature = "sqlite"), feature = "mysql"))]
pub type Db = rustango::sql::sqlx::MySql;
