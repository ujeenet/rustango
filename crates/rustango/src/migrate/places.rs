//! Where a managed `schema = "…"` table lives while a migration runs.
//!
//! Migration files hold logical names only: a table's `schema` in the
//! snapshot. The runner resolves them for the database it migrates and
//! keeps the answer in a task-local while the migration's DDL is written
//! and run, so `diff::target` and the catalog reads name the physical
//! database (Postgres: schema).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use super::{MigrateError, SchemaSnapshot};
use crate::sql::{Pool, SchemaNames};

/// The physical schema of each aliased table of one migration.
#[derive(Debug, Default)]
pub(crate) struct Places {
    by_table: HashMap<String, &'static str>,
    /// The database's names, for a logical name no table carries now
    /// (the `from` of a move). `None` in a preview.
    names: Option<SchemaNames>,
    /// The connection's own MySQL database: an FK from a sibling table
    /// names its parent there, or MySQL looks in the sibling.
    own: Option<&'static str>,
}

impl Places {
    /// The physical names, sorted, without repeats.
    pub(crate) fn physical(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = self.by_table.values().copied().collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

tokio::task_local! {
    static PLACES: Arc<Places>;
}

/// A physical name kept for the life of the process: DDL targets borrow
/// it. Bounded by tenants times logical names.
fn intern(name: &str) -> &'static str {
    static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut set = NAMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(hit) = set.get(name) {
        return hit;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// The physical schema of `table` for the DDL being written; `None`
/// outside a migration run, or for a table in the connection's database.
pub(crate) fn schema_of(table: &str) -> Option<&'static str> {
    PLACES
        .try_with(|p| p.by_table.get(table).copied())
        .ok()
        .flatten()
}

/// The connection's own MySQL database while a migration with aliased
/// tables runs; `None` otherwise.
pub(crate) fn own_database() -> Option<&'static str> {
    PLACES.try_with(|p| p.own).ok().flatten()
}

/// The physical name of `logical` in the running migration; the logical
/// name itself in a preview; `None` (the connection's database) for `None`.
///
/// # Errors
/// As [`SchemaNames::physical`].
pub(crate) fn physical_of(logical: Option<&str>) -> Result<Option<&'static str>, String> {
    let Some(logical) = logical else {
        return Ok(None);
    };
    let names = PLACES.try_with(|p| p.names.clone()).ok().flatten();
    match names {
        Some(n) => n
            .physical(logical)
            .map(|p| Some(intern(p)))
            .map_err(|e| e.to_string()),
        None => Ok(Some(intern(logical))),
    }
}

/// The logical names of `snaps`' aliased tables, unresolved: what a
/// preview (`sqlmigrate`, `--dry-run`) shows.
pub(crate) fn logical(snaps: &[&SchemaSnapshot]) -> Places {
    let by_table = logical_tables(snaps)
        .into_iter()
        .map(|(t, s)| (t.to_owned(), intern(s)))
        .collect();
    Places {
        by_table,
        names: None,
        own: None,
    }
}

/// Run `f` with the logical names of `snaps` in place: a preview.
pub(crate) fn preview<T>(snaps: &[&SchemaSnapshot], f: impl FnOnce() -> T) -> T {
    PLACES.sync_scope(Arc::new(logical(snaps)), f)
}

/// The logical schema of every table in `snaps`, later snapshots first.
fn logical_tables<'a>(snaps: &[&'a SchemaSnapshot]) -> HashMap<&'a str, &'a str> {
    let mut out = HashMap::new();
    for snap in snaps.iter().rev() {
        for t in &snap.tables {
            if let Some(s) = t.schema.as_deref() {
                out.entry(t.name.as_str()).or_insert(s);
            }
        }
    }
    out
}

/// Resolve every aliased table of `snaps` for `pool`.
///
/// # Errors
/// An aliased table with no rule installed, or names the rule refuses
/// for this database (no match under `on_no_match = "error"`, a logical
/// name the map lacks, SQLite).
pub(crate) fn for_pool(pool: &Pool, snaps: &[&SchemaSnapshot]) -> Result<Places, MigrateError> {
    let logical = logical_tables(snaps);
    if logical.is_empty() {
        return Ok(Places::default());
    }
    if !crate::sql::schema_alias::schema_aliases_configured() {
        let mut tables: Vec<String> = logical
            .iter()
            .map(|(t, s)| format!("`{t}` (schema `{s}`)"))
            .collect();
        tables.sort();
        return Err(MigrateError::Validation(format!(
            "migrations manage {} in another database, which needs \
             [tenancy.schema_aliases]: configure it, or mark the model `managed = false`",
            tables.join(", ")
        )));
    }
    let names = crate::sql::schema_alias::for_pool(pool);
    let mut places = resolve(names, &logical)?;
    if pool.dialect().kind() == crate::sql::DialectKind::Mysql {
        places.own = crate::sql::schema_alias::pool_target_name(pool).map(|n| intern(&n));
    }
    Ok(places)
}

fn resolve(names: SchemaNames, logical: &HashMap<&str, &str>) -> Result<Places, MigrateError> {
    let mut by_table = HashMap::new();
    for (table, schema) in logical {
        let physical = names
            .physical(schema)
            .map_err(|e| MigrateError::Validation(format!("table `{table}`: {e}")))?;
        by_table.insert((*table).to_owned(), intern(physical));
    }
    Ok(Places {
        by_table,
        names: Some(names),
        own: None,
    })
}

/// Run `fut` with `places` as the running migration's.
pub(crate) async fn scope<F, T>(places: Places, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    // Set even when empty, so a run never reads an outer one's.
    PLACES.scope(Arc::new(places), fut).await
}

/// Create every database (Postgres: schema) `places` names, if missing.
/// MySQL copies the connection database's charset and collation. Runs
/// outside any transaction: `CREATE DATABASE` commits on MySQL.
///
/// # Errors
/// Driver errors, such as a login without the right to create them.
pub(crate) async fn ensure_siblings(pool: &Pool, places: &Places) -> Result<(), MigrateError> {
    let physical = places.physical();
    if physical.is_empty() {
        return Ok(());
    }
    let own = crate::sql::schema_alias::pool_target_name(pool);
    for name in physical {
        if own.as_deref() == Some(name) {
            continue;
        }
        create_sibling(pool, name).await?;
    }
    Ok(())
}

/// `CREATE DATABASE IF NOT EXISTS` (MySQL, with the connection database's
/// charset and collation) or `CREATE SCHEMA IF NOT EXISTS` (Postgres).
///
/// # Errors
/// Driver errors; SQLite is refused.
pub(crate) async fn create_sibling(pool: &Pool, name: &str) -> Result<(), MigrateError> {
    crate::sql::schema_alias::check_identifier(name, "sibling database")
        .map_err(|e| MigrateError::Validation(e.to_string()))?;
    let d = pool.dialect();
    match pool {
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let (charset, collation): (String, String) = sqlx::query_as(
                "SELECT CAST(DEFAULT_CHARACTER_SET_NAME AS CHAR), \
                 CAST(DEFAULT_COLLATION_NAME AS CHAR) \
                 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = DATABASE()",
            )
            .fetch_one(my)
            .await?;
            let ok = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !ok(&charset) || !ok(&collation) {
                return Err(MigrateError::Validation(format!(
                    "unexpected charset `{charset}` / collation `{collation}`"
                )));
            }
            let sql = format!(
                "CREATE DATABASE IF NOT EXISTS {} CHARACTER SET {charset} COLLATE {collation}",
                d.quote_ident(name)
            );
            sqlx::query(&sql).execute(my).await?;
        }
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => {
            let sql = format!("CREATE SCHEMA IF NOT EXISTS {}", d.quote_ident(name));
            sqlx::query(&sql).execute(pg).await?;
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => {
            let _ = d;
            return Err(MigrateError::Validation(
                "schema aliases need MySQL or Postgres; SQLite is not supported".into(),
            ));
        }
    }
    tracing::info!(target: "rustango::migrate", database = name, "sibling database ready");
    Ok(())
}

/// Run `f` with `pairs` (table, physical schema) placed, `own` as the
/// connection's MySQL database and `names` for moves.
#[cfg(test)]
pub(crate) fn with_places_for_test<T>(
    pairs: &[(&str, &str)],
    own: Option<&str>,
    names: Option<SchemaNames>,
    f: impl FnOnce() -> T,
) -> T {
    let by_table = pairs
        .iter()
        .map(|(t, p)| ((*t).to_owned(), intern(p)))
        .collect();
    let places = Places {
        by_table,
        names,
        own: own.map(intern),
    };
    PLACES.sync_scope(Arc::new(places), f)
}
