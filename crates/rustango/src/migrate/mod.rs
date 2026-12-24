//! Migrations for rustango.
//!
//! A migration is an on-disk file ([`file::Migration`]) holding a schema
//! snapshot plus an ordered list of schema and data operations. The
//! runner applies pending files and records each one in a
//! `__rustango_migrations__` ledger; rollback replays the inverse.
//!
//! `make_migrations` writes new files by diffing the model registry
//! against the last snapshot. `migrate` and `downgrade` apply and undo
//! them.

pub mod callbacks;
pub(crate) mod chains;
#[doc(hidden)]
pub mod ddl;
#[doc(hidden)]
pub mod diff;
mod engine;
pub(crate) mod ensure;
mod error;
mod exit;
pub mod file;
// Fixture JSON to SQL values; the engine, `loaddata` and `orm::fixtures` share it.
pub(crate) mod fixture_values;
// Empty and data-only migration files, written by hand or by the CLI.
pub(crate) mod handwritten;
// The CLI's "emit Model derives from a live schema" verb. Works on any
// backend: `information_schema` on PG and MySQL, PRAGMA plus
// `sqlite_master` on SQLite.
pub(crate) mod inspectdb;
#[doc(hidden)]
pub mod invert;
pub mod library;
pub(crate) mod lock_wait;
#[doc(hidden)]
pub mod make;
pub(crate) mod places;
/// Watching a migration run while it happens: the observer the
/// progress-reporting entry points take.
pub mod progress;
mod rebuild;
pub(crate) mod runner;
#[doc(hidden)]
pub mod scaffold;
#[doc(hidden)]
pub mod snapshot;
/// Rewriting old `SQLite` datetime columns onto the one text shape that
/// compares correctly against a Rust-bound timestamp.
#[cfg(feature = "sqlite")]
pub mod sqlite_datetime;
/// Engine v2: file format, loader, checksum and state by replay.
/// Migrations engine v2: data steps (`#[data_step]`) and their context.
pub mod v2;

/// What [`migrate_embedded_v2`] applied.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EmbeddedReport {
    /// `<app>:<id>` of each framework system migration, run first.
    pub system: Vec<String>,
    /// The id of each project migration, in the order it ran.
    pub applied: Vec<String>,
    /// Data steps whose code changed after they ran, and long moves.
    pub warnings: Vec<String>,
}

/// Apply an engine v2 project baked in with `embed_migrations!`, one call
/// per app folder: the framework's system chain first, then every folder,
/// as `manage dbmigrate apply` does. Engine v1 folders use
/// [`migrate_embedded`]; registry files (tenancy) are refused.
///
/// ```no_run
/// # async fn boot(pool: &rustango::sql::Pool) -> Result<(), rustango::migrate::MigrateError> {
/// # const MIGRATIONS: &[(&str, &str)] = &[];
/// # const BLOG: &[(&str, &str)] = &[];
/// // MIGRATIONS = embed_migrations!("migrations"), BLOG = embed_migrations!("blog/migrations")
/// let report = rustango::migrate::migrate_embedded_v2(pool, &[MIGRATIONS, BLOG]).await?;
/// println!("applied {:?}", report.applied);
/// # Ok(())
/// # }
/// ```
///
/// # Errors
/// [`MigrateError::V2`] for a v2 load error or refusal (its code says
/// which), [`MigrateError::Stopped`] for a planned stop, a failed unit, or
/// a lost lock.
pub async fn migrate_embedded_v2(
    pool: &crate::sql::Pool,
    folders: &[&[(&str, &str)]],
) -> Result<EmbeddedReport, MigrateError> {
    let r = v2::run::migrate_embedded(pool, folders, &v2::run::Options::default()).await?;
    if let Some(why) = r.stopped {
        return Err(MigrateError::Stopped(why));
    }
    Ok(EmbeddedReport {
        system: r.system,
        applied: r.applied,
        warnings: r.warnings,
    })
}

pub use diff::{detect_changes, detect_unsupported_field_changes, SchemaChange};
#[doc(hidden)]
pub use diff::{render_changes, render_changes_split_with_dialect, RenderedBatch};
#[cfg(any(feature = "manage", feature = "tenancy"))]
pub(crate) use engine::boot_skips_switched_db;
pub(crate) use engine::require_v1_project;
#[cfg_attr(not(feature = "manage"), allow(unused_imports))]
pub(crate) use engine::DeclaredEngine;
pub use engine::ProjectEngine;
pub(crate) use engine::DBMIGRATE;
#[cfg(any(all(feature = "admin", feature = "totp"), feature = "jobs-postgres"))]
pub(crate) use ensure::add_columns_idempotent;
pub(crate) use ensure::apply_idempotent;
pub use error::MigrateError;
pub use exit::MigrateExit;
pub use file::{
    discover_migration_dirs, list_dirs, project_root_of, CallbackOp, DataOp, Migration,
    MigrationScope, Operation,
};
pub use handwritten::{append_data_op, make_data_migration, make_data_migration_in_scope};
#[doc(hidden)]
pub use invert::invert;
pub use make::{
    make_migrations, make_migrations_for_app, make_migrations_for_app_with,
    make_migrations_for_scope_with, make_migrations_from, make_migrations_from_with,
    make_migrations_scoped_with, make_migrations_system, make_migrations_with, DropAndAdd,
};
pub use progress::{MigrationEvent, MigrationObserver, Outcome};
pub use rebuild::TableRebuild;
#[cfg(feature = "_dynmodels")]
pub(crate) use runner::change_table;

// Engine v1 internals and the per-ledger permutations `Builder` covers.
#[doc(hidden)]
pub use runner::migrate_dry_run_with_ledger;
#[cfg(any(feature = "manage", feature = "tenancy"))]
pub(crate) use runner::migrate_pool_locked;
#[doc(hidden)]
pub use runner::migrate_with_ledger;
#[doc(hidden)]
pub use runner::migrate_with_ledger_fake_initial;
#[doc(hidden)]
pub use runner::migrate_with_ledger_fake_initial_with_progress;
#[doc(hidden)]
pub use runner::migrate_with_progress;
#[doc(hidden)]
pub use runner::{applied_set_with_ledger, migrate_to_with_ledger};
#[cfg(feature = "tenancy")]
pub(crate) use runner::{rollback_pool, rollback_previews, ApplyOrder, Rollback};
// Ungated like the fn itself: a caller list here drifts from the callers' gates.
#[cfg(feature = "tenancy")]
pub(crate) use runner::applied_or_empty;
#[allow(unused_imports)]
pub(crate) use runner::try_table_exists_here;
#[cfg(all(feature = "tenancy", feature = "media", feature = "postgres"))]
pub(crate) use runner::try_table_exists_in_schema;
#[doc(hidden)]
pub use runner::unapply_with_ledger;
#[cfg(all(feature = "tenancy", feature = "postgres"))]
pub(crate) use runner::LEDGER_TABLES;
// Tests of `manage` read it in builds without tenancy.
#[cfg(feature = "tenancy")]
pub(crate) use runner::sqlite_side_files;
// The v2 runner reads it in every build (unfinished v1 runs).
pub(crate) use runner::SYSTEM_LEDGER_TABLE;
#[doc(hidden)]
pub use runner::{ensure_ledger_with_ledger, render_changes_between};
pub(crate) use runner::{v2_ledger, with_migrate_lock_held_v2, LockScope};
pub(crate) use runner::{LockHeld, Signals};
// Always on: entry points that work on PG, MySQL and SQLite through the
// `Pool` enum, plus the inventory and builder surface.
#[cfg(feature = "tenancy")]
pub(crate) use lock_wait::carry as carry_timeouts;
pub(crate) use lock_wait::take_flag as take_table_lock_flag;
pub(crate) use lock_wait::Scope as LockWaitScope;
pub use lock_wait::{with_table_lock_timeout, TableLockTimeout};
pub use runner::{
    applied_set, apply_all, downgrade, downgrade_plan, drop_all, ensure_ledger, migrate,
    migrate_dry_run, migrate_embedded, migrate_to, unapply, unapply_force, with_lock_timeout,
    Builder, MigrationPreview, LEDGER_TABLE,
};
#[doc(hidden)]
pub use runner::{registered_models, sqlmigrate_one};
#[cfg(feature = "jobs-postgres")]
pub(crate) use snapshot::MySqlText;
pub use snapshot::{FieldSnapshot, IndexSnapshot, RelationSnapshot, SchemaSnapshot, TableSnapshot};

/// `make`'s future on the heap, built in this frame: in a debug build each
/// arm of a dispatcher, or each step of a run, otherwise keeps a copy of
/// its whole future in the poll frame, and a fleet run overflows 2 MiB.
#[inline(never)]
pub(crate) fn boxed<F: std::future::Future>(make: impl FnOnce() -> F) -> std::pin::Pin<Box<F>> {
    Box::pin(make())
}
