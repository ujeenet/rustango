//! Hand-written migration files: an empty scaffold, a data migration, or a
//! data op appended to an existing file.

use std::path::Path;

use super::error::MigrateError;
use super::file::{self, DataOp, Migration, Operation};
use super::snapshot::SchemaSnapshot;

/// Write an empty migration scaffold (`forward: []`) carrying the
/// predecessor's snapshot so a subsequent `make_migrations` doesn't
/// re-emit the same diff. The user fills in `forward` by hand for
/// data migrations.
///
/// Public so binaries that want a programmatic equivalent of
/// `makemigrations --empty` can call it directly.
///
/// # Errors
/// As [`crate::migrate::file::list_dir`] / [`crate::migrate::file::write`].
pub fn make_empty(dir: &Path, name: &str) -> Result<Migration, MigrateError> {
    make_empty_in_scope(dir, name, crate::migrate::MigrationScope::default())
}

/// [`make_empty`] for `scope`: chains onto that scope's last file and copies
/// its snapshot, renames included, so the next diff starts from it.
///
/// # Errors
/// As [`make_empty`].
pub fn make_empty_in_scope(
    dir: &Path,
    name: &str,
    scope: crate::migrate::MigrationScope,
) -> Result<Migration, MigrateError> {
    write_scaffold(dir, name, scope, Vec::new())
}

/// A file holding `forward`, chained onto `scope`'s last file with its
/// effective snapshot, so a later diff in that scope starts from it.
pub(crate) fn write_scaffold(
    dir: &Path,
    name: &str,
    scope: crate::migrate::MigrationScope,
    forward: Vec<Operation>,
) -> Result<Migration, MigrateError> {
    crate::migrate::require_v1_project(dir)?;
    let prior = file::list_dir(dir)?;
    let chain: Vec<&Migration> = prior.iter().filter(|m| m.scope == scope).collect();
    let head = chain.last().copied();
    let prev_snapshot = head.map_or_else(SchemaSnapshot::default, |m| {
        crate::migrate::make::effective_snapshot(&chain, m)
    });
    let prev_name = head.map(|m| m.name.clone());
    // Numbered across the whole dir, so the two scopes never share a name.
    let next_index = prior
        .last()
        .and_then(|m| file::extract_index(&m.name))
        .map_or(1, |n| n + 1);

    let full_name = format!("{next_index:04}_{name}");
    let mig = Migration {
        name: full_name.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        prev: prev_name,
        atomic: true,
        scope,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: prev_snapshot,
        forward,
    };
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    file::write(&file_path(dir, &mig.name), &mig)?;
    Ok(mig)
}

pub(crate) fn file_path(dir: &Path, name: &str) -> std::path::PathBuf {
    dir.join(format!("{name}.json"))
}

// ------------------------------------------------------------------ add-data-op

/// Create a new migration containing a single data operation.
///
/// `name` is the migration name suffix (e.g. `"backfill_slugs"`); the index
/// prefix is derived automatically from the migration chain in `dir`.
///
/// If `reverse_sql` is `Some`, the op is marked `reversible = true` and
/// `unapply` / `downgrade` will run the reverse SQL. If `None`, the op is
/// irreversible and rollback will fail fast.
///
/// # Errors
/// [`MigrateError::Io`] / [`MigrateError::Json`] if the file can't be written.
pub fn make_data_migration(
    dir: &Path,
    name: &str,
    sql: &str,
    reverse_sql: Option<&str>,
) -> Result<Migration, MigrateError> {
    make_data_migration_in_scope(
        dir,
        name,
        sql,
        reverse_sql,
        crate::migrate::MigrationScope::default(),
    )
}

/// [`make_data_migration`] for `scope`: chains onto that scope's last file,
/// as [`make_empty_in_scope`] does.
///
/// # Errors
/// As [`make_data_migration`].
pub fn make_data_migration_in_scope(
    dir: &Path,
    name: &str,
    sql: &str,
    reverse_sql: Option<&str>,
    scope: crate::migrate::MigrationScope,
) -> Result<Migration, MigrateError> {
    let op = Operation::Data(DataOp {
        sql: sql.to_owned(),
        reverse_sql: reverse_sql.map(str::to_owned),
        reversible: reverse_sql.is_some(),
    });
    write_scaffold(dir, name, scope, vec![op])
}

/// Append a data operation to an existing migration file.
///
/// `migration_name` is the full migration name (e.g. `"0002_add_slug"`).
/// The op is appended to the end of `forward`. If `reverse_sql` is `Some`
/// the op is reversible.
///
/// # Errors
/// [`MigrateError::Validation`] if `migration_name` not found in `dir`.
/// [`MigrateError::Io`] / [`MigrateError::Json`] for file I/O failures.
pub fn append_data_op(
    dir: &Path,
    migration_name: &str,
    sql: &str,
    reverse_sql: Option<&str>,
) -> Result<(), MigrateError> {
    crate::migrate::require_v1_project(dir)?;
    let path = file_path(dir, migration_name);
    let mut mig = file::load(&path).map_err(|e| match e {
        MigrateError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            MigrateError::Validation(format!(
                "migration `{migration_name}` not found at {}",
                path.display()
            ))
        }
        other => other,
    })?;
    mig.forward.push(Operation::Data(DataOp {
        sql: sql.to_owned(),
        reverse_sql: reverse_sql.map(str::to_owned),
        reversible: reverse_sql.is_some(),
    }));
    file::write(&path, &mig)?;
    Ok(())
}
