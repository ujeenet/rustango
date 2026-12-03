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

#[cfg(feature = "manage")]
pub(crate) mod boot_gate;
// The migrate CLI dispatcher. `migrate::run` takes a `&crate::sql::Pool`
// and routes each verb to its companion in `crate::migrate::runner`.
pub mod migrate;
#[cfg(feature = "manage")]
mod cli;
#[cfg(feature = "manage")]
mod command;
#[cfg(feature = "manage")]
mod serve_args;

#[cfg(feature = "manage")]
pub use cli::*;
#[cfg(feature = "manage")]
pub use command::{CommandContext, CommandError, CommandFuture};
#[cfg(feature = "manage")]
#[doc(hidden)]
pub use command::{CommandEntry, __command_future};
