//! ORM extras on top of `core`, `sql` and `query`: audit, content types,
//! soft delete, composite keys, inheritance, managers, casts, pruning,
//! fixtures, named databases and signals.

pub mod audit;

/// The model shortcut traits `#[derive(Model)]` implements: `find`, `all`,
/// `count`, `refresh_from_db` … In [`crate::prelude`].
pub mod shortcuts;

/// ContentType framework — a runtime handle for "any registered model".
/// Used by permissions, generic foreign keys, soft-FK prefetch and
/// audit-history admin panels.
pub mod contenttypes;

/// Soft-delete query helpers — `active_filter` / `trashed_filter` /
/// `compose_with_active` / `soft_delete` / `restore` / `purge` for any
/// model carrying `#[rustango(soft_delete)]`. See [`soft_delete`].
pub mod soft_delete;

/// Composite-primary-key patterns — a multi-column key expressed as an
/// `Auto<i64>` surrogate plus `unique_together`. See [`composite_pk`].
pub mod composite_pk;

/// Model-inheritance patterns — how to share fields between models:
/// abstract bases, multi-table and proxy shapes. See [`inheritance`].
pub mod inheritance;

/// Custom Manager / QuerySet-extension pattern — give a model its own
/// named queries (`Post::published()`) with a Rust extension trait.
/// See [`manager`] for worked examples.
pub mod manager;

/// Attribute casts — `Cast<C>` field wrapper + `CastValue` trait, with the
/// `EncryptedString` AEAD-at-rest built-in.
#[cfg(feature = "casts")]
pub mod casts;

/// Model pruning — declarative bulk removal of stale rows. See
/// [`prunable::Prunable`] + [`register_prunable!`](crate::register_prunable).
pub mod prunable;

/// Test fixture loader — seed a database from JSON files.
/// See [`fixtures::Fixture`].
pub mod fixtures;

/// Named multi-database registry + `QuerySet::using(alias)`.
pub mod databases;

/// Model lifecycle signals — [`signals::connect_post_save`] etc.
/// Receivers register globally per model type and run sequentially.
#[cfg(feature = "signals")]
pub mod signals;
