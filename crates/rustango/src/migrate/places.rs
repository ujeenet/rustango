//! Where a managed `schema = "…"` table lives while a migration runs.
//!
//! Migration files hold logical names only: a table's `schema` in the
//! snapshot. The runner resolves them for the database it migrates and
//! keeps the answer in a task-local while the migration's DDL is written
//! and run, so `diff::target` and the catalog reads name the physical
//! database (Postgres: schema).

use std::collections::{BTreeMap, HashMap, HashSet};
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
    /// Each logical name in use, with its physical one.
    logical: BTreeMap<String, &'static str>,
}

impl Places {
    /// `-- schema aliases: logical = physical, …`, for a preview; `None`
    /// with no aliased table.
    pub(crate) fn describe(&self) -> Option<String> {
        if self.logical.is_empty() {
            return None;
        }
        let pairs: Vec<String> = self
            .logical
            .iter()
            .map(|(l, p)| {
                if l == p {
                    format!("{l} (logical; each tenant's rule names the database)")
                } else {
                    format!("{l} = {p}")
                }
            })
            .collect();
        Some(format!("-- schema aliases: {}", pairs.join(", ")))
    }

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
    let tables = logical_tables(snaps);
    let logical = tables
        .values()
        .map(|s| ((*s).to_owned(), intern(s)))
        .collect();
    let by_table = tables
        .into_iter()
        .map(|(t, s)| (t.to_owned(), intern(s)))
        .collect();
    Places {
        by_table,
        names: None,
        own: None,
        logical,
    }
}

/// Run `f` with the logical names of `snaps` in place: a preview. A
/// preview for a database ([`with_places`]) keeps its physical names.
pub(crate) fn preview<T>(snaps: &[&SchemaSnapshot], f: impl FnOnce() -> T) -> T {
    if PLACES.try_with(|_| ()).is_ok() {
        return f();
    }
    PLACES.sync_scope(Arc::new(logical(snaps)), f)
}

/// Run the synchronous `f` (a preview's rendering) with `places`.
pub(crate) fn with_places<T>(places: Places, f: impl FnOnce() -> T) -> T {
    PLACES.sync_scope(Arc::new(places), f)
}

/// [`Places::describe`] of the places in scope.
pub(crate) fn describe_current() -> Option<String> {
    PLACES.try_with(|p| p.describe()).ok().flatten()
}

/// `true` while a migration with aliased tables runs.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) fn active() -> bool {
    PLACES.try_with(|p| !p.by_table.is_empty()).unwrap_or(false)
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
    let mut pairs = BTreeMap::new();
    for (table, schema) in logical {
        let physical = names
            .physical(schema)
            .map_err(|e| MigrateError::Validation(format!("table `{table}`: {e}")))?;
        by_table.insert((*table).to_owned(), intern(physical));
        pairs.insert((*schema).to_owned(), intern(physical));
    }
    Ok(Places {
        by_table,
        names: Some(names),
        own: None,
        logical: pairs,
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
#[cfg_attr(
    not(any(feature = "mysql", feature = "postgres")),
    allow(clippy::unused_async)
)]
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
            crate::sql::audited::query(sql).execute(my).await?;
            sibling_ready(name);
            Ok(())
        }
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => {
            let sql = format!("CREATE SCHEMA IF NOT EXISTS {}", d.quote_ident(name));
            crate::sql::audited::query(sql).execute(pg).await?;
            sibling_ready(name);
            Ok(())
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => {
            let _ = d;
            Err(MigrateError::Validation(
                "schema aliases need MySQL or Postgres; SQLite is not supported".into(),
            ))
        }
    }
}

#[cfg(any(feature = "mysql", feature = "postgres"))]
fn sibling_ready(name: &str) {
    tracing::info!(target: "rustango::migrate", database = name, "sibling database ready");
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
        logical: BTreeMap::new(),
    };
    PLACES.sync_scope(Arc::new(places), f)
}

/// Where a database records the physical names it was migrated with.
pub(crate) const RECORD_TABLE: &str = "rustango_schema_aliases";

/// Refuse when this database was migrated with other physical names than
/// the rule gives now: the pattern or map changed, or the database was
/// moved or renamed. Nothing is created first, so a changed rule never
/// leaves new empty siblings behind.
///
/// # Errors
/// A recorded name that differs; driver errors.
pub(crate) async fn check_recorded(pool: &Pool, places: &Places) -> Result<(), MigrateError> {
    if places.names.is_none() || places.logical.is_empty() {
        return Ok(());
    }
    if !super::runner::try_table_exists_here(pool, RECORD_TABLE).await? {
        return Ok(());
    }
    let rows: Vec<(String, String)> = crate::sql::raw_query_pool(
        &format!("SELECT logical, physical FROM {RECORD_TABLE}"),
        Vec::new(),
        pool,
    )
    .await?;
    let changed: Vec<String> = rows
        .iter()
        .filter_map(|(l, was)| {
            let now = places.logical.get(l)?;
            (*now != was.as_str()).then(|| format!("{l}: migrated as `{was}`, now `{now}`"))
        })
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let db = crate::sql::schema_alias::pool_target_name(pool).unwrap_or_default();
    Err(MigrateError::Validation(format!(
        "database `{db}` was migrated with other [tenancy.schema_aliases] names ({}). \
         The pattern or map changed, or the database was renamed. Nothing was created. \
         Restore the rule, or move those tables to the new databases and update \
         `{RECORD_TABLE}` to match",
        changed.join("; ")
    )))
}

/// Record the physical names this database is migrated with.
///
/// # Errors
/// Driver errors.
pub(crate) async fn record(pool: &Pool, places: &Places) -> Result<(), MigrateError> {
    if places.names.is_none() || places.logical.is_empty() {
        return Ok(());
    }
    let d = pool.dialect();
    crate::sql::raw_execute_pool(
        &format!(
            "CREATE TABLE IF NOT EXISTS {RECORD_TABLE} (logical VARCHAR(64) NOT NULL PRIMARY KEY, \
             physical VARCHAR(64) NOT NULL)"
        ),
        Vec::new(),
        pool,
    )
    .await?;
    for (l, p) in &places.logical {
        // Both are checked identifiers: no quote can reach the literal.
        crate::sql::schema_alias::check_identifier(l, "logical name")
            .and_then(|()| crate::sql::schema_alias::check_identifier(p, "physical name"))
            .map_err(|e| MigrateError::Validation(e.to_string()))?;
        let sql = match d.kind() {
            crate::sql::DialectKind::Mysql => format!(
                "INSERT INTO {RECORD_TABLE} (logical, physical) VALUES ('{l}', '{p}') \
                 ON DUPLICATE KEY UPDATE physical = VALUES(physical)"
            ),
            _ => format!(
                "INSERT INTO {RECORD_TABLE} (logical, physical) VALUES ('{l}', '{p}') \
                 ON CONFLICT (logical) DO UPDATE SET physical = EXCLUDED.physical"
            ),
        };
        crate::sql::raw_execute_pool(&sql, Vec::new(), pool).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::diff::{render_changes_split_with_dialect, SchemaChange};
    use super::super::SchemaSnapshot;
    use super::with_places_for_test;
    use crate::sql::{Dialect, SchemaNames};

    /// `facts` in the `warehouse` sibling with an FK to the tenant's own
    /// `users`; `notes` in the tenant database with an FK to `facts`.
    fn snap() -> SchemaSnapshot {
        let id = serde_json::json!({ "name": "id", "column": "id", "ty": "i64",
            "nullable": false, "primary_key": true, "auto": true });
        let fk = |col: &str, to: &str| {
            serde_json::json!({ "name": col, "column": col,
            "ty": "i64", "nullable": true, "primary_key": false,
            "fk": { "kind": "fk", "to": to, "on": "id" } })
        };
        serde_json::from_value(serde_json::json!({
            "tables": [
                { "name": "users", "model": "User", "fields": [id] },
                { "name": "facts", "model": "Fact", "schema": "warehouse",
                  "fields": [id, fk("user_id", "users")] },
                { "name": "notes", "model": "Note", "fields": [id, fk("fact_id", "facts")] }
            ],
            "indexes": [{ "name": "facts_user_idx", "table": "facts",
                          "columns": ["user_id"], "unique": false }]
        }))
        .unwrap()
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    fn change(v: serde_json::Value) -> SchemaChange {
        serde_json::from_value(v).unwrap()
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    fn changes() -> Vec<SchemaChange> {
        vec![
            SchemaChange::CreateTable("facts".into()),
            SchemaChange::CreateTable("notes".into()),
            change(
                serde_json::json!({ "CreateIndex": { "name": "facts_user_idx",
                "table": "facts", "columns": ["user_id"], "unique": false } }),
            ),
            change(serde_json::json!({ "AddColumn": { "table": "facts", "column": "user_id" } })),
            SchemaChange::DropTable("facts".into()),
        ]
    }

    fn names(n: u8) -> SchemaNames {
        SchemaNames::mapped(
            format!("deep_{n}_web"),
            [("warehouse", format!("deep_{n}_dw"))],
        )
        .unwrap()
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    /// All statements of `changes` for tenant `n` on `d`.
    fn render(d: &dyn Dialect, n: u8, changes: &[SchemaChange]) -> Vec<String> {
        let own = (d.kind() == crate::sql::DialectKind::Mysql).then(|| format!("deep_{n}_web"));
        let dw = format!("deep_{n}_dw");
        with_places_for_test(&[("facts", &dw)], own.as_deref(), Some(names(n)), || {
            let b = render_changes_split_with_dialect(changes, &snap(), d).unwrap();
            b.immediate.into_iter().chain(b.deferred_fks).collect()
        })
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_ddl_names_each_tenants_sibling_and_its_own_database() {
        let d = &crate::sql::MySql;
        for n in [1, 2] {
            let all = render(d, n, &changes()).join("\n");
            let other = if n == 1 { "deep_2" } else { "deep_1" };
            assert!(
                all.contains(&format!("CREATE TABLE `deep_{n}_dw`.`facts`")),
                "{all}"
            );
            assert!(
                all.contains(&format!("ON `deep_{n}_dw`.`facts`")),
                "index: {all}"
            );
            assert!(
                all.contains(&format!("ALTER TABLE `deep_{n}_dw`.`facts` ADD")),
                "{all}"
            );
            assert!(
                all.contains(&format!("DROP TABLE `deep_{n}_dw`.`facts`")),
                "{all}"
            );
            // A sibling's FK names its parent in the tenant's database.
            assert!(
                all.contains(&format!("REFERENCES `deep_{n}_web`.`users`")),
                "{all}"
            );
            // A tenant table's FK names the sibling.
            assert!(
                all.contains(&format!("REFERENCES `deep_{n}_dw`.`facts`")),
                "{all}"
            );
            assert!(!all.contains(other), "{all}");
            assert!(!all.contains("warehouse"), "{all}");
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn postgres_ddl_names_each_tenants_schema() {
        let d = &crate::sql::Postgres;
        for n in [1, 2] {
            let all = render(d, n, &changes()).join("\n");
            assert!(
                all.contains(&format!(r#"CREATE TABLE "deep_{n}_dw"."facts""#)),
                "{all}"
            );
            assert!(
                all.contains(&format!(r#"REFERENCES "deep_{n}_dw"."facts""#)),
                "{all}"
            );
            assert!(
                all.contains(&format!(r#"DROP TABLE "deep_{n}_dw"."facts""#)),
                "{all}"
            );
            assert!(!all.contains("warehouse"), "{all}");
        }
    }

    #[test]
    fn a_move_between_databases_renames_on_mysql_and_sets_schema_on_postgres() {
        let mv = [SchemaChange::SetTableSchema {
            table: "facts".into(),
            from: None,
            to: Some("warehouse".into()),
        }];
        #[cfg(feature = "mysql")]
        {
            let all = render(&crate::sql::MySql, 1, &mv).join("\n");
            assert!(
                all.contains("RENAME TABLE `facts` TO `deep_1_dw`.`facts`"),
                "{all}"
            );
        }
        #[cfg(feature = "postgres")]
        {
            let all = render(&crate::sql::Postgres, 1, &mv).join("\n");
            assert!(
                all.contains(r#"ALTER TABLE "facts" SET SCHEMA "deep_1_dw""#),
                "{all}"
            );
        }
        #[cfg(feature = "sqlite")]
        {
            let d = &crate::sql::Sqlite;
            let err = with_places_for_test(&[("facts", "deep_1_dw")], None, Some(names(1)), || {
                render_changes_split_with_dialect(&mv, &snap(), d).unwrap_err()
            });
            assert!(err.to_lowercase().contains("sqlite"), "{err}");
        }
    }

    /// Outside a run nothing is qualified that the model does not name.
    #[test]
    fn with_no_places_ddl_is_unchanged() {
        let mut dialects: Vec<&dyn Dialect> = Vec::new();
        #[cfg(feature = "mysql")]
        dialects.push(&crate::sql::MySql);
        #[cfg(feature = "postgres")]
        dialects.push(&crate::sql::Postgres);
        #[cfg(feature = "sqlite")]
        dialects.push(&crate::sql::Sqlite);
        for d in dialects {
            let b = render_changes_split_with_dialect(
                &[SchemaChange::CreateTable("notes".into())],
                &snap(),
                d,
            )
            .unwrap();
            let all = b.immediate.join("\n");
            assert!(!all.contains("deep_"), "{all}");
        }
    }

    #[test]
    fn describe_names_logical_and_physical() {
        let p = super::logical(&[&snap()]);
        assert_eq!(
            p.describe().unwrap(),
            "-- schema aliases: warehouse (logical; each tenant's rule names the database)"
        );
    }
}
