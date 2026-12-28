//! Unified manage runner — collapses `src/main.rs` + `src/bin/manage.rs`
//! boilerplate into one builder so apps stop hand-writing the
//! dispatcher.
//!
//! ```ignore
//! mod apps;
//! mod settings;
//!
//! #[rustango::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     rustango::manage::Cli::new()
//!         .api(apps::api())
//!         .seed(apps::seed)
//!         .run().await
//! }
//! ```
//!
//! `Cli::run()` reads `std::env::args()` and dispatches:
//!
//! * (no args) or `runserver` — open the pool from `DATABASE_URL`,
//!   apply pending migrations, mount the user's API router, serve.
//! * everything else — forward to [`crate::manage::migrate::run`]
//!   (or [`crate::tenancy::manage::run`] when [`Cli::tenancy`] is on).
//!
//! The dispatcher owns the `cargo run` vs `cargo run -- migrate` split
//! so users have one binary instead of two.
//!
//! [`Cli::tenancy`]: crate::manage::Cli::tenancy
//!
//! [`migrate`] is the migration CLI and needs no `manage` feature.
//!
//! The `manage` feature is on by default and pulls in a small axum + tokio
//! surface, so bare-API projects can use the dispatcher without `admin`.
//!
//! Common verbs (each supports `--help`):
//!
//! | Group | Verbs |
//! |---|---|
//! | Migrations | `makemigrations`, `migrate [target]`, `downgrade [N]`, `showmigrations` |
//! | Scaffolders | `startapp`, `make:viewset`, `make:views`, `make:serializer`, `make:form`, `make:job`, `make:middleware`, `make:test` |
//! | System | `about`, `check`, `check --deploy`, `version` |
//! | Tenancy | `create-tenant`, `create-operator`, `create-user`, `list-tenants`, `create-api-key`, `grant-perm`, `audit-cleanup` |
//!
//! # Quick start (scaffolder)
//!
//! ```bash
//! cargo install cargo-rustango
//! cargo rustango new myblog                 # default: ORM + admin
//! cargo rustango new myapi --template api   # JSON-only, no admin
//! cargo rustango new shop --template tenant # multi-tenancy + operator console
//!
//! cd myblog
//! cp .env.example .env                      # set DATABASE_URL
//! cargo run -- migrate                      # apply bootstrap migrations
//! cargo run                                 # http://localhost:8080
//! ```

#[cfg(feature = "manage")]
pub(crate) mod app_services;
#[cfg(feature = "manage")]
pub(crate) mod boot_gate;
// The migrate CLI dispatcher. `migrate::run` takes a `&crate::sql::Pool`
// and routes each verb to its companion in `crate::migrate::runner`.
#[cfg(feature = "manage")]
mod args;
#[cfg(feature = "manage")]
mod cli;
#[cfg(feature = "manage")]
mod command;
#[cfg(feature = "manage")]
mod exit;
pub mod migrate;
#[cfg(feature = "manage")]
mod serve_args;
#[cfg(all(test, feature = "manage", feature = "sqlite"))]
mod usage_tests;
#[cfg(feature = "manage")]
pub(crate) mod workers;

#[cfg(feature = "manage")]
pub use crate::cli_args::ArgError;
#[cfg(feature = "manage")]
pub use args::{ArgSpec, ParsedArgs};
#[cfg(feature = "manage")]
pub use cli::*;
#[cfg(feature = "manage")]
pub use command::{CommandContext, CommandError, CommandFuture};
#[cfg(feature = "manage")]
#[doc(hidden)]
pub use command::{CommandEntry, __command_future};
#[cfg(feature = "manage")]
pub use exit::exit_code;
#[cfg(feature = "manage")]
pub use workers::{JobsUnderTenancy, SchedulerUnderTenancy, WorkersError};
