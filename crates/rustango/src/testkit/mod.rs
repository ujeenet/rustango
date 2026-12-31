//! Test support: schema builders and factories (`testkit` feature), the
//! test client and server, assertions, tags, fixtures and DB isolation.
//!
//! Test-support helpers: build the framework's own tables from each
//! model's [`SCHEMA`](crate::core::Model::SCHEMA) — never hand-written
//! DDL — and construct fully-populated framework model instances via
//! factories.
//!
//! ## Why this module exists
//!
//! Adding a nullable column to a framework model (e.g. the SSO change
//! that added `Org.sso_*` / `User.email` / `AdminUser.email`) breaks
//! the test suite in two mechanical ways:
//!
//! * ~20 files that hand-write `CREATE TABLE rustango_users/orgs/…`
//!   (in all three dialect quote styles) then fail at runtime with
//!   "no such column" once the model's insert/fetch emits the new one.
//! * ~75 struct-literal sites (`Org`, `User`, `AdminUser`) that fail to compile (E0063) because these
//!   models can't derive `Default` (`Auto<i64>` PK + `NOT NULL`
//!   fields).
//!
//! Routing table creation through the **same DDL emitter the migration
//! runner uses** ([`apply_all`](crate::migrate::apply_all)),
//! and construction through **one factory per model**, means a new
//! column flows in automatically — a schema change touches only the
//! factory, never the call sites.
//!
//! ## Availability
//!
//! The schema helpers, factories and [`matrix`] are gated behind
//! `#[cfg(any(test, feature = "testkit"))]`. Integration tests are
//! *external* crates, so they can't see `#[cfg(test)]` items; enable the
//! helpers there with `--features testkit` (dev-only — the feature pulls
//! in nothing and adds no runtime cost to a normal build). The other
//! submodules carry their own gates.

/// The tri-dialect harness: run one test body against every backend
/// that is compiled in and configured.
#[cfg(any(test, feature = "testkit"))]
pub mod matrix;

/// Two tenants of one registry holding different data, in database and
/// schema mode, for cross-tenant tests. See [`two_tenants::TwoTenants`].
#[cfg(all(any(test, feature = "testkit"), feature = "tenancy"))]
pub mod two_tenants;

/// Captures rendered `tracing` output for assertions. Needs `runtime`
/// (for `tracing-subscriber`) as well as `testkit`.
#[cfg(all(any(test, feature = "testkit"), feature = "runtime"))]
mod tracing_capture;
#[cfg(all(any(test, feature = "testkit"), feature = "runtime"))]
pub use tracing_capture::CaptureWriter;

/// Random passwords and keys for tests. See [`secrets::password`].
#[cfg(any(test, all(feature = "testkit", feature = "_rand")))]
pub mod secrets;

/// Raw sqlx on run-time SQL text, for tests; semver-exempt.
#[cfg(any(test, feature = "testkit"))]
pub mod sql;

#[cfg(all(test, feature = "postgres", any(feature = "sse", feature = "tenancy")))]
pub(crate) mod silent_proxy;

#[cfg(test)]
pub(crate) mod cwd;

#[cfg(any(test, feature = "testkit"))]
mod support;
#[cfg(any(test, feature = "testkit"))]
pub use support::*;

/// Test client — fire HTTP requests against an `axum::Router` in tests
/// without binding a real socket. See [`client::TestClient`].
#[cfg(any(feature = "admin", feature = "test-client"))]
pub mod client;

/// Live HTTP server for tests. Binds an `axum::Router` to a random
/// localhost port on a background task. Use it
/// when in-process [`client::TestClient`] routing is not enough, for
/// example with Selenium, websockets, or code that reads the host header.
#[cfg(any(feature = "admin", feature = "test-client"))]
pub mod server;

/// Test assertion helpers — `assert_contains` /
/// `assert_redirects` / `assert_status` / `assert_messages` over axum
/// responses, plus `query_counter` (re-exported from `sql`). The response
/// assertions carry their own `_axum` gate.
pub mod assertions;

/// Tag-based test filtering — label a test and run a subset with
/// `manage test --tag fast --exclude-tag slow`. Put `tags!("slow")` at the
/// top of a `#[test]` body and it skips itself when
/// `RUSTANGO_TEST_TAGS` / `RUSTANGO_TEST_EXCLUDE_TAGS` filter it out.
pub mod filter;

/// Shared test fixtures — the [`setup_test_data!`](crate::setup_test_data) /
/// [`setup_test_data_async!`](crate::setup_test_data_async) macros build the fixture once per process
/// (per file under `cargo test`, per test under nextest).
pub mod data;

/// Test factories — build model instances for tests without repeating
/// struct literals. A [`factory::Sequence`] counter plus the
/// [`factory::Factory`] trait with `build_batch`.
pub mod factory;

/// Test-only Settings overlay — installs a
/// per-task [`crate::config::Settings`] overlay, so tests change configuration
/// without touching process-global state. `Settings::load` /
/// `load_from_env` return the overlay while it is active.
#[cfg(feature = "config")]
pub mod settings;

/// Test-time DB isolation.
/// [`db::with_rollback`] runs an async closure in a transaction that
/// always rolls back, so one test's writes never reach the next.
pub mod db;

/// Remove the installed `[tenancy.schema_aliases]` rule and its cached
/// names, so a test can install another. Outside tests a process has one
/// rule. Hold your suite's rule mutex around it; semver-exempt.
#[cfg(all(any(test, feature = "testkit"), feature = "tenancy"))]
pub fn reset_schema_aliases() {
    crate::sql::schema_alias::uninstall_for_tests();
}
