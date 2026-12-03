//! `migrate` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod manager_fn_derive;
pub mod manager_pattern;
pub mod migrate_ddl;
pub mod migrate_diff;
pub mod migrate_drop_and_add_cli;
pub mod migrate_embedded;
pub mod migrate_file;
pub mod migrate_invert;
pub mod migrate_junction_conflict;
pub mod migrate_make;
pub mod migrate_manage;
pub mod migrate_runner;
pub mod migrate_snapshot;
pub mod migrate_squash_atomic;
pub mod migrate_squash_relation_check;
pub mod schema_driven_insert_stamps_timestamps;
pub mod sqlmigrate;
pub mod system_migrations_gen;
