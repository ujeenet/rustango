//! `manage inspectdb`: print `#[derive(Model)]` source for every
//! table in a live database, so you can adopt rustango against
//! existing data.
//!
//! Introspection works on all three backends:
//!   - **PostgreSQL**: `information_schema`. `--schema` picks the PG
//!     schema, default `public`.
//!   - **MySQL 8+**: the same `information_schema` tables, where
//!     `--schema` is the database name. Auto-increment comes from
//!     `EXTRA = 'auto_increment'`.
//!   - **SQLite**: `sqlite_master` plus `PRAGMA table_info` and
//!     `PRAGMA foreign_key_list`. `--schema` is ignored, since a
//!     file has one namespace.
//!
//! ## What it covers
//!
//! - Tables, and views marked `#[rustango(view)]` so the migration
//!   runner never creates or drops them. The view's SQL goes in a
//!   fenced ```sql doc comment above the struct.
//! - The standard column types of each backend.
//! - PRIMARY KEY → `#[rustango(primary_key)]`
//! - NOT NULL → a plain field; nullable → `Option<T>`
//! - `varchar(N)` → `#[rustango(max_length = N)]`
//! - Any auto-increment spelling → an `Auto<T>` PK
//! - FK references → `#[rustango(fk = "<target_table>")]`
//!
//! ## What it skips
//!
//! - Materialized views and foreign tables. Plain views are covered.
//! - Composite primary keys. It marks the first PK column only, so
//!   fix that up by hand.
//! - CHECK constraints, triggers, sequences, generated columns.
//! - Custom enum types, which become `String` with a `// TODO`.
//! - Indexes. Run `manage makemigrations` afterwards to pick them up.
//!
//! ## Usage
//!
//! ```sh
//! cargo run -- inspectdb
//! cargo run -- inspectdb --table users
//! cargo run -- inspectdb --schema reporting          # PG / MySQL only
//! cargo run -- inspectdb > src/legacy/models.rs
//! ```

use std::io::Write;

use crate::sql::{DialectKind, Pool};

use super::error::MigrateError;

/// Parsed args for the `inspectdb` verb.
#[derive(Debug)]
pub(super) struct InspectdbArgs {
    /// Schema name to scan. PG default `"public"`. On MySQL it's the
    /// database name (defaults to the connection's current DB when
    /// unset). Ignored on SQLite.
    pub schema: String,
    /// When `Some(name)`, only emit that one table.
    pub table: Option<String>,
    /// Crate name for the emitted `use ...` lines. Defaults to
    /// `"rustango"`.
    ///
    /// Set it when the target project depends on a renamed crate, so
    /// the emitted source compiles there. Pass the name exactly as
    /// that project's `Cargo.toml` spells it.
    pub crate_root: String,
}

impl Default for InspectdbArgs {
    fn default() -> Self {
        Self {
            schema: String::new(),
            table: None,
            crate_root: "rustango".to_owned(),
        }
    }
}

/// Parse `[--schema <name>] [--table <name>] [--crate <name>]` into
/// `InspectdbArgs`.
pub(super) fn parse_inspectdb_args(args: &[String]) -> Result<InspectdbArgs, MigrateError> {
    let mut out = InspectdbArgs {
        schema: "public".to_owned(),
        table: None,
        crate_root: "rustango".to_owned(),
    };
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        match a.as_str() {
            "--schema" => {
                let v = iter.next().ok_or_else(|| {
                    MigrateError::Validation("`--schema` requires a value".into())
                })?;
                out.schema = v.clone();
            }
            "--table" => {
                let v = iter
                    .next()
                    .ok_or_else(|| MigrateError::Validation("`--table` requires a value".into()))?;
                out.table = Some(v.clone());
            }
            "--crate" => {
                // Lets a project that renames the dependency get
                // `use <crate>::...` lines that compile there.
                let v = iter
                    .next()
                    .ok_or_else(|| MigrateError::Validation("`--crate` requires a value".into()))?;
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err(MigrateError::Validation(
                        "`--crate <name>` must not be empty".into(),
                    ));
                }
                out.crate_root = trimmed.to_owned();
            }
            "--help" | "-h" => {
                return Err(MigrateError::Validation(
                    "USAGE: manage inspectdb [--schema <name>] [--table <name>] \
                     [--crate <name>]"
                        .into(),
                ));
            }
            other => {
                return Err(MigrateError::Validation(format!(
                    "unknown flag `{other}` for inspectdb (try --help)"
                )));
            }
        }
    }
    Ok(out)
}

/// Read the live schema through a [`crate::sql::Pool`] and write
/// Rust source. Covers views as well as tables; a view's model gets
/// `#[rustango(view)]` so the migration runner leaves it alone.
pub(super) async fn inspectdb_cmd<W: Write>(
    pool: &Pool,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    let parsed = parse_inspectdb_args(args)?;
    let dialect_name = pool.dialect().kind();
    let tables = list_tables(pool, &parsed.schema, parsed.table.as_deref()).await?;
    let views = list_views(pool, &parsed.schema, parsed.table.as_deref()).await?;
    if tables.is_empty() && views.is_empty() {
        let label = if dialect_name == DialectKind::Sqlite {
            "<database file>".to_owned()
        } else {
            parsed.schema.clone()
        };
        writeln!(
            w,
            "// no tables or views found in `{}`",
            escape_for_comment(&label)
        )?;
        return Ok(());
    }
    write_header(w, &parsed.schema, dialect_name, &parsed.crate_root)?;
    for table in &tables {
        let columns = list_columns(pool, &parsed.schema, table).await?;
        let pk_columns = list_pk_columns(pool, &parsed.schema, table).await?;
        let fks = list_fks(pool, &parsed.schema, table).await?;
        write_model_with_dialect(w, table, &columns, &pk_columns, &fks, dialect_name)?;
        writeln!(w)?;
    }
    for view in &views {
        let columns = list_columns(pool, &parsed.schema, view).await?;
        let definition = view_definition(pool, &parsed.schema, view).await?;
        write_view_model_with_dialect(w, view, &columns, definition.as_deref(), dialect_name)?;
        writeln!(w)?;
    }
    Ok(())
}

fn write_header<W: Write>(
    w: &mut W,
    schema: &str,
    dialect: DialectKind,
    crate_root: &str,
) -> std::io::Result<()> {
    let schema_label = if dialect == DialectKind::Sqlite {
        "<sqlite file>".to_owned()
    } else {
        schema.to_owned()
    };
    writeln!(
        w,
        "//! Auto-emitted by `manage inspectdb` — review before committing.\n\
         //!\n\
         //! Source: `{}` dialect `{}`\n\
         //!\n\
         //! Edits you may need to make:\n\
         //! - Composite primary keys aren't supported by `#[derive(Model)]`;\n\
         //!   inspectdb picks the first PK column. Tighten as needed.\n\
         //! - Custom enum types map to `String` — wrap in a typed enum +\n\
         //!   `From<String>` if you want compile-time safety.\n\
         //! - CHECK constraints, triggers, generated columns, and indexes\n\
         //!   aren't reflected. After editing, run `manage makemigrations`\n\
         //!   to lock in the rest.\n",
        escape_for_comment(&schema_label),
        dialect,
    )?;
    writeln!(w, "use {crate_root}::sql::Auto;")?;
    writeln!(w, "use {crate_root}::Model;\n")?;
    Ok(())
}

/// One column, in a shape every backend's introspection normalises
/// its native metadata into.
#[derive(Debug, Clone)]
pub(super) struct ColumnRow {
    pub name: String,
    /// The backend's own type token: `udt_name` on PG, `data_type`
    /// (or `bool` / `<type> unsigned` from `column_type`) on MySQL, the
    /// declared type on SQLite.
    ///
    /// SQLite returns the declaration verbatim, such as
    /// `VARCHAR(80)`, so match it case-insensitively and strip the
    /// parentheses.
    pub udt_name: String,
    pub nullable: bool,
    pub max_length: Option<i32>,
    /// The default as a SQL expression, PG casts included.
    pub default: Option<String>,
    /// `true` when the column auto-increments. Each backend signals
    /// this differently: `is_identity` or `nextval(...)` on PG,
    /// `EXTRA = 'auto_increment'` on MySQL, `INTEGER PRIMARY KEY` or
    /// `AUTOINCREMENT` on SQLite.
    pub is_auto: bool,
}

// ====================================================================
// Per-dialect introspection
// ====================================================================

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(super) async fn list_tables(
    pool: &Pool,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => list_tables_pg(pg, schema, only).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => list_tables_my(my, schema, only).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => list_tables_sqlite(sq, only).await,
    }
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(super) async fn list_columns(
    pool: &Pool,
    schema: &str,
    table: &str,
) -> Result<Vec<ColumnRow>, MigrateError> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => list_columns_pg(pg, schema, table).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => list_columns_my(my, schema, table).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => list_columns_sqlite(sq, table).await,
    }
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(super) async fn list_pk_columns(
    pool: &Pool,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, MigrateError> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => list_pk_columns_pg(pg, schema, table).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => list_pk_columns_my(my, schema, table).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => list_pk_columns_sqlite(sq, table).await,
    }
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(super) async fn list_fks(
    pool: &Pool,
    schema: &str,
    table: &str,
) -> Result<Vec<(String, String)>, MigrateError> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => list_fks_pg(pg, schema, table).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => list_fks_my(my, schema, table).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => list_fks_sqlite(sq, table).await,
    }
}

/// `(table, column)` in key order of the live index a `CREATE INDEX name ON
/// table` collides with: names are per schema on PG and SQLite, per table on MySQL.
#[cfg_attr(
    not(all(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(super) async fn index_columns(
    pool: &Pool,
    schema: &str,
    table: &str,
    name: &str,
) -> Result<Vec<(String, String)>, MigrateError> {
    let rows: Vec<(String, String)> = match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => {
            crate::sql::audited::query_as(
                "SELECT t.relname::text, a.attname::text FROM pg_index x \
                JOIN pg_class i ON i.oid = x.indexrelid \
                JOIN pg_class t ON t.oid = x.indrelid \
                JOIN pg_namespace n ON n.oid = i.relnamespace \
                CROSS JOIN LATERAL unnest(x.indkey) WITH ORDINALITY AS k(attnum, ord) \
                JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum \
                WHERE n.nspname = $1 AND i.relname = $2 AND k.ord <= x.indnkeyatts \
                ORDER BY k.ord",
            )
            .bind(schema)
            .bind(name)
            .fetch_all(pg)
            .await
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            crate::sql::audited::query_as(
                "SELECT CAST(TABLE_NAME AS CHAR), CAST(COLUMN_NAME AS CHAR) \
                FROM information_schema.STATISTICS \
                WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND INDEX_NAME = ? \
                ORDER BY SEQ_IN_INDEX",
            )
            .bind(table)
            .bind(name)
            .fetch_all(my)
            .await
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => {
            crate::sql::audited::query_as(
                "SELECT m.tbl_name, i.name FROM sqlite_master m, pragma_index_info(m.name) i \
                WHERE m.type = 'index' AND m.name = ? ORDER BY i.seqno",
            )
            .bind(name)
            .fetch_all(sq)
            .await
        }
    }
    .map_err(MigrateError::Driver)?;
    Ok(rows)
}

/// Whether index `name` exists, whatever it is on: an expression key has no
/// column for [`index_columns`] to read.
#[cfg_attr(
    not(all(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(super) async fn index_exists(
    pool: &Pool,
    schema: &str,
    table: &str,
    name: &str,
) -> Result<bool, MigrateError> {
    let n: i64 =
        match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(pg) => crate::sql::audited::query_scalar(
                "SELECT COUNT(*) FROM pg_class i JOIN pg_namespace n ON n.oid = i.relnamespace \
                 WHERE i.relkind IN ('i', 'I') AND n.nspname = $1 AND i.relname = $2",
            )
            .bind(schema)
            .bind(name)
            .fetch_one(pg)
            .await,
            #[cfg(feature = "mysql")]
            Pool::Mysql(my) => {
                crate::sql::audited::query_scalar(
                    "SELECT COUNT(*) FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND INDEX_NAME = ?",
                )
                .bind(table)
                .bind(name)
                .fetch_one(my)
                .await
            }
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(sq) => {
                crate::sql::audited::query_scalar(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
                )
                .bind(name)
                .fetch_one(sq)
                .await
            }
        }
        .map_err(MigrateError::Driver)?;
    Ok(n > 0)
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
async fn list_views(
    pool: &Pool,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => list_views_pg(pg, schema, only).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => list_views_my(my, schema, only).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => list_views_sqlite(sq, only).await,
    }
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
async fn view_definition(
    pool: &Pool,
    schema: &str,
    view: &str,
) -> Result<Option<String>, MigrateError> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => view_definition_pg(pg, schema, view).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => view_definition_my(my, schema, view).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => view_definition_sqlite(sq, view).await,
    }
}

// -------------------------------------------------------------- Postgres

#[cfg(feature = "postgres")]
async fn list_tables_pg(
    pool: &sqlx::PgPool,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    let sql = if only.is_some() {
        r#"SELECT table_name FROM information_schema.tables
           WHERE table_schema = $1 AND table_type = 'BASE TABLE' AND table_name = $2
           ORDER BY table_name"#
    } else {
        r#"SELECT table_name FROM information_schema.tables
           WHERE table_schema = $1 AND table_type = 'BASE TABLE'
           ORDER BY table_name"#
    };
    let mut q = crate::sql::audited::query(sql).bind(schema);
    if let Some(t) = only {
        q = q.bind(t);
    }
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("table_name").unwrap_or_default())
        .collect())
}

#[cfg(feature = "postgres")]
async fn list_columns_pg(
    pool: &sqlx::PgPool,
    schema: &str,
    table: &str,
) -> Result<Vec<ColumnRow>, MigrateError> {
    use sqlx::Row as _;
    let rows = crate::sql::audited::query(
        r#"SELECT column_name, udt_name, is_nullable, character_maximum_length, column_default,
                  COALESCE(is_identity, 'NO') AS is_identity
           FROM information_schema.columns
           WHERE table_schema = $1 AND table_name = $2
           ORDER BY ordinal_position"#,
    )
    .bind(schema)
    .bind(table)
    .fetch_all(pool)
    .await
    .map_err(MigrateError::Driver)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let name: String = r.try_get("column_name").unwrap_or_default();
        let udt_name: String = r.try_get("udt_name").unwrap_or_default();
        let nullable: String = r.try_get("is_nullable").unwrap_or_else(|_| "NO".into());
        let max_length: Option<i32> = r.try_get("character_maximum_length").ok().flatten();
        let default: Option<String> = r.try_get("column_default").ok().flatten();
        let is_identity: String = r.try_get("is_identity").unwrap_or_else(|_| "NO".into());
        let is_auto = is_identity == "YES"
            || default
                .as_deref()
                .is_some_and(|d| d.starts_with("nextval("));
        out.push(ColumnRow {
            name,
            udt_name,
            nullable: nullable == "YES",
            max_length,
            default,
            is_auto,
        });
    }
    Ok(out)
}

#[cfg(feature = "postgres")]
async fn list_pk_columns_pg(
    pool: &sqlx::PgPool,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    // pg_catalog: information_schema hides constraints from a SELECT-only role.
    let rows = crate::sql::audited::query(
        r#"SELECT a.attname::text AS column_name
           FROM pg_index x
           JOIN pg_class t ON t.oid = x.indrelid
           JOIN pg_namespace n ON n.oid = t.relnamespace
           CROSS JOIN LATERAL unnest(x.indkey) WITH ORDINALITY AS k(attnum, ord)
           JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum
           WHERE x.indisprimary AND n.nspname = $1 AND t.relname = $2
           ORDER BY k.ord"#,
    )
    .bind(schema)
    .bind(table)
    .fetch_all(pool)
    .await
    .map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("column_name").unwrap_or_default())
        .collect())
}

#[cfg(feature = "postgres")]
async fn list_fks_pg(
    pool: &sqlx::PgPool,
    schema: &str,
    table: &str,
) -> Result<Vec<(String, String)>, MigrateError> {
    use sqlx::Row as _;
    let rows = crate::sql::audited::query(
        r#"SELECT kcu.column_name AS local_column, ccu.table_name AS foreign_table
           FROM information_schema.table_constraints tc
           JOIN information_schema.key_column_usage kcu
             ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema
           JOIN information_schema.constraint_column_usage ccu
             ON ccu.constraint_name = tc.constraint_name AND ccu.table_schema = tc.table_schema
           WHERE tc.constraint_type = 'FOREIGN KEY'
             AND tc.table_schema = $1 AND tc.table_name = $2
           ORDER BY kcu.ordinal_position"#,
    )
    .bind(schema)
    .bind(table)
    .fetch_all(pool)
    .await
    .map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.try_get::<String, _>("local_column").unwrap_or_default(),
                r.try_get::<String, _>("foreign_table").unwrap_or_default(),
            )
        })
        .collect())
}

#[cfg(feature = "postgres")]
async fn list_views_pg(
    pool: &sqlx::PgPool,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    let sql = if only.is_some() {
        r#"SELECT table_name FROM information_schema.views
           WHERE table_schema = $1 AND table_name = $2
           ORDER BY table_name"#
    } else {
        r#"SELECT table_name FROM information_schema.views
           WHERE table_schema = $1
           ORDER BY table_name"#
    };
    let mut q = crate::sql::audited::query(sql).bind(schema);
    if let Some(v) = only {
        q = q.bind(v);
    }
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("table_name").unwrap_or_default())
        .collect())
}

#[cfg(feature = "postgres")]
async fn view_definition_pg(
    pool: &sqlx::PgPool,
    schema: &str,
    view: &str,
) -> Result<Option<String>, MigrateError> {
    let def: Option<String> = crate::sql::audited::query_scalar(
        r#"SELECT view_definition FROM information_schema.views
           WHERE table_schema = $1 AND table_name = $2"#,
    )
    .bind(schema)
    .bind(view)
    .fetch_optional(pool)
    .await
    .map_err(MigrateError::Driver)?;
    Ok(def)
}

// -------------------------------------------------------------- MySQL

#[cfg(feature = "mysql")]
async fn list_tables_my(
    pool: &sqlx::MySqlPool,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    // On MySQL `--schema` is the database name, so the PG default
    // `"public"` means nothing here: fall back to `DATABASE()`.
    //
    // **Every string column needs `CAST(... AS CHAR)`.** MySQL 8
    // reports `information_schema` strings as VARBINARY, and sqlx
    // refuses to decode those as `String`.
    let use_default = schema == "public" || schema.is_empty();
    let sql = match (only, use_default) {
        (Some(_), true) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.tables
               WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' AND TABLE_NAME = ?
               ORDER BY TABLE_NAME"#
        }
        (Some(_), false) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.tables
               WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE' AND TABLE_NAME = ?
               ORDER BY TABLE_NAME"#
        }
        (None, true) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.tables
               WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'
               ORDER BY TABLE_NAME"#
        }
        (None, false) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.tables
               WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE'
               ORDER BY TABLE_NAME"#
        }
    };
    let mut q = crate::sql::audited::query(&sql);
    if !use_default {
        q = q.bind(schema);
    }
    if let Some(t) = only {
        q = q.bind(t);
    }
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("TABLE_NAME").unwrap_or_default())
        .collect())
}

#[cfg(feature = "mysql")]
async fn list_columns_my(
    pool: &sqlx::MySqlPool,
    schema: &str,
    table: &str,
) -> Result<Vec<ColumnRow>, MigrateError> {
    use sqlx::Row as _;
    // See `list_tables_my` for why every string column is `CAST AS CHAR`.
    let use_default = schema == "public" || schema.is_empty();
    let schema_filter = if use_default { "DATABASE()" } else { "?" };
    // MariaDB's JSON is LONGTEXT plus a `json_valid` CHECK named for the column.
    let mut data_type = String::new();
    crate::sql::ByServer {
        mysql: "DATA_TYPE",
        mariadb: "IF(EXISTS (SELECT 1 FROM information_schema.CHECK_CONSTRAINTS k \
         WHERE k.CONSTRAINT_SCHEMA = columns.TABLE_SCHEMA AND k.TABLE_NAME = columns.TABLE_NAME \
         AND k.CHECK_CLAUSE = CONCAT('json_valid(`', columns.COLUMN_NAME, '`)')), 'json', DATA_TYPE)",
    }
    .write(&mut data_type);
    let sql = format!(
        r#"SELECT CAST(COLUMN_NAME AS CHAR)    AS COLUMN_NAME,
                  CAST({data_type} AS CHAR)      AS DATA_TYPE,
                  CAST(COLUMN_TYPE AS CHAR)    AS COLUMN_TYPE,
                  CAST(IS_NULLABLE AS CHAR)    AS IS_NULLABLE,
                  CAST(CHARACTER_MAXIMUM_LENGTH AS SIGNED) AS CHARACTER_MAXIMUM_LENGTH,
                  CAST(COLUMN_DEFAULT AS CHAR) AS COLUMN_DEFAULT,
                  CAST(EXTRA AS CHAR)          AS EXTRA,
                  CAST(VERSION() LIKE '%MariaDB%' AS SIGNED) AS IS_MARIADB
           FROM information_schema.columns
           WHERE TABLE_SCHEMA = {schema_filter} AND TABLE_NAME = ?
           ORDER BY ORDINAL_POSITION"#
    );
    let mut q = crate::sql::audited::query(&sql);
    if !use_default {
        q = q.bind(schema);
    }
    q = q.bind(table);
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let name: String = r.try_get("COLUMN_NAME").unwrap_or_default();
        let data_type: String = r.try_get("DATA_TYPE").unwrap_or_default();
        let column_type: String = r.try_get("COLUMN_TYPE").unwrap_or_default();
        let nullable: String = r.try_get("IS_NULLABLE").unwrap_or_else(|_| "NO".into());
        // Cast to SIGNED: MariaDB reports it unsigned. Real lengths fit an i32.
        let max_length: Option<i32> = r
            .try_get::<Option<i64>, _>("CHARACTER_MAXIMUM_LENGTH")
            .ok()
            .flatten()
            .map(|n| i32::try_from(n).unwrap_or(i32::MAX));
        let default: Option<String> = r.try_get("COLUMN_DEFAULT").ok().flatten();
        let extra: String = r.try_get("EXTRA").unwrap_or_default();
        let is_auto = extra.eq_ignore_ascii_case("auto_increment");
        let mariadb = r.try_get::<i64, _>("IS_MARIADB").is_ok_and(|v| v == 1);
        let default = default.and_then(|d| {
            if mariadb {
                mariadb_default_sql(&d, &data_type)
            } else {
                Some(mysql_default_sql(&d, &data_type, &extra))
            }
        });
        out.push(ColumnRow {
            name,
            udt_name: mysql_udt(&data_type, &column_type),
            nullable: nullable.eq_ignore_ascii_case("YES"),
            max_length,
            default,
            is_auto,
        });
    }
    Ok(out)
}

#[cfg(feature = "mysql")]
async fn list_pk_columns_my(
    pool: &sqlx::MySqlPool,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    // See `list_tables_my` for why every string column is `CAST AS CHAR`.
    let use_default = schema == "public" || schema.is_empty();
    let sql = if use_default {
        r#"SELECT CAST(kcu.COLUMN_NAME AS CHAR) AS COLUMN_NAME
           FROM information_schema.TABLE_CONSTRAINTS tc
           JOIN information_schema.KEY_COLUMN_USAGE kcu
             ON tc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME
            AND tc.TABLE_SCHEMA = kcu.TABLE_SCHEMA
            AND tc.TABLE_NAME = kcu.TABLE_NAME
           WHERE tc.CONSTRAINT_TYPE = 'PRIMARY KEY'
             AND tc.TABLE_SCHEMA = DATABASE() AND tc.TABLE_NAME = ?
           ORDER BY kcu.ORDINAL_POSITION"#
    } else {
        r#"SELECT CAST(kcu.COLUMN_NAME AS CHAR) AS COLUMN_NAME
           FROM information_schema.TABLE_CONSTRAINTS tc
           JOIN information_schema.KEY_COLUMN_USAGE kcu
             ON tc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME
            AND tc.TABLE_SCHEMA = kcu.TABLE_SCHEMA
            AND tc.TABLE_NAME = kcu.TABLE_NAME
           WHERE tc.CONSTRAINT_TYPE = 'PRIMARY KEY'
             AND tc.TABLE_SCHEMA = ? AND tc.TABLE_NAME = ?
           ORDER BY kcu.ORDINAL_POSITION"#
    };
    let mut q = crate::sql::audited::query(&sql);
    if !use_default {
        q = q.bind(schema);
    }
    q = q.bind(table);
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("COLUMN_NAME").unwrap_or_default())
        .collect())
}

#[cfg(feature = "mysql")]
async fn list_fks_my(
    pool: &sqlx::MySqlPool,
    schema: &str,
    table: &str,
) -> Result<Vec<(String, String)>, MigrateError> {
    use sqlx::Row as _;
    // See `list_tables_my` for why every string column is `CAST AS CHAR`.
    let use_default = schema == "public" || schema.is_empty();
    let sql = if use_default {
        r#"SELECT CAST(COLUMN_NAME AS CHAR)            AS COLUMN_NAME,
                  CAST(REFERENCED_TABLE_NAME AS CHAR)  AS REFERENCED_TABLE_NAME
           FROM information_schema.KEY_COLUMN_USAGE
           WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL
           ORDER BY ORDINAL_POSITION"#
    } else {
        r#"SELECT CAST(COLUMN_NAME AS CHAR)            AS COLUMN_NAME,
                  CAST(REFERENCED_TABLE_NAME AS CHAR)  AS REFERENCED_TABLE_NAME
           FROM information_schema.KEY_COLUMN_USAGE
           WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL
           ORDER BY ORDINAL_POSITION"#
    };
    let mut q = crate::sql::audited::query(&sql);
    if !use_default {
        q = q.bind(schema);
    }
    q = q.bind(table);
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.try_get::<String, _>("COLUMN_NAME").unwrap_or_default(),
                r.try_get::<String, _>("REFERENCED_TABLE_NAME")
                    .unwrap_or_default(),
            )
        })
        .collect())
}

#[cfg(feature = "mysql")]
async fn list_views_my(
    pool: &sqlx::MySqlPool,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    // See `list_tables_my` for why every string column is `CAST AS CHAR`.
    let use_default = schema == "public" || schema.is_empty();
    let sql = match (only, use_default) {
        (Some(_), true) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.views
               WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?
               ORDER BY TABLE_NAME"#
        }
        (Some(_), false) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.views
               WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
               ORDER BY TABLE_NAME"#
        }
        (None, true) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.views
               WHERE TABLE_SCHEMA = DATABASE()
               ORDER BY TABLE_NAME"#
        }
        (None, false) => {
            r#"SELECT CAST(TABLE_NAME AS CHAR) AS TABLE_NAME FROM information_schema.views
               WHERE TABLE_SCHEMA = ?
               ORDER BY TABLE_NAME"#
        }
    };
    let mut q = crate::sql::audited::query(&sql);
    if !use_default {
        q = q.bind(schema);
    }
    if let Some(v) = only {
        q = q.bind(v);
    }
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("TABLE_NAME").unwrap_or_default())
        .collect())
}

#[cfg(feature = "mysql")]
async fn view_definition_my(
    pool: &sqlx::MySqlPool,
    schema: &str,
    view: &str,
) -> Result<Option<String>, MigrateError> {
    let use_default = schema == "public" || schema.is_empty();
    let sql = if use_default {
        r#"SELECT CAST(VIEW_DEFINITION AS CHAR) AS VIEW_DEFINITION
           FROM information_schema.views
           WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?"#
    } else {
        r#"SELECT CAST(VIEW_DEFINITION AS CHAR) AS VIEW_DEFINITION
           FROM information_schema.views
           WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?"#
    };
    let mut q = crate::sql::audited::query_scalar::<_, Option<String>>(sql);
    if !use_default {
        q = q.bind(schema);
    }
    q = q.bind(view);
    let row = q.fetch_optional(pool).await.map_err(MigrateError::Driver)?;
    Ok(row.flatten())
}

// -------------------------------------------------------------- SQLite

#[cfg(feature = "sqlite")]
async fn list_tables_sqlite(
    pool: &sqlx::SqlitePool,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    let sql = if only.is_some() {
        // Skip `sqlite_%`: those are SQLite's own tables.
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name = ? ORDER BY name"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
    };
    let mut q = crate::sql::audited::query(&sql);
    if let Some(t) = only {
        q = q.bind(t);
    }
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("name").unwrap_or_default())
        .collect())
}

#[cfg(feature = "sqlite")]
async fn list_columns_sqlite(
    pool: &sqlx::SqlitePool,
    table: &str,
) -> Result<Vec<ColumnRow>, MigrateError> {
    use sqlx::Row as _;
    // PRAGMA takes no placeholders, so the table name is spliced in
    // and must be quoted. `PRAGMA table_info` gives nullability,
    // default and the PK flag; `sqlite_master` gives the declared
    // type and whether AUTOINCREMENT is set.
    let pragma = format!("PRAGMA table_info({})", crate::sql::quote_with(table, '"'));
    let rows = crate::sql::audited::query(&pragma)
        .fetch_all(pool)
        .await
        .map_err(MigrateError::Driver)?;
    // PRAGMA does not report AUTOINCREMENT, so read the stored
    // CREATE TABLE text instead.
    let create_sql: Option<String> = crate::sql::audited::query_scalar::<_, String>(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(table)
    .fetch_optional(pool)
    .await
    .map_err(MigrateError::Driver)?;
    let has_autoincrement = create_sql
        .as_deref()
        .is_some_and(|s| s.to_ascii_uppercase().contains("AUTOINCREMENT"));
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let name: String = r.try_get("name").unwrap_or_default();
        let declared_ty: String = r.try_get("type").unwrap_or_default();
        let notnull: i64 = r.try_get("notnull").unwrap_or(0);
        let default: Option<String> = r.try_get("dflt_value").ok().flatten();
        let pk_flag: i64 = r.try_get("pk").unwrap_or(0);
        // An `INTEGER PRIMARY KEY` column is a ROWID alias, so it
        // auto-increments already. `AUTOINCREMENT` is the stricter,
        // gap-free form. Either counts.
        let upper = declared_ty.to_ascii_uppercase();
        let is_int_pk = pk_flag > 0 && (upper == "INTEGER" || upper.starts_with("INT"));
        let is_auto = (is_int_pk && pk_flag == 1) || (has_autoincrement && pk_flag == 1);
        // Strip `VARCHAR(80)` parens for max_length detection.
        let (base_ty, max_length) = parse_sqlite_type(&declared_ty);
        out.push(ColumnRow {
            name,
            udt_name: base_ty.to_owned(),
            nullable: notnull == 0 && pk_flag == 0,
            max_length,
            default,
            is_auto,
        });
    }
    Ok(out)
}

#[cfg(feature = "sqlite")]
async fn list_pk_columns_sqlite(
    pool: &sqlx::SqlitePool,
    table: &str,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    let pragma = format!("PRAGMA table_info({})", crate::sql::quote_with(table, '"'));
    let rows = crate::sql::audited::query(&pragma)
        .fetch_all(pool)
        .await
        .map_err(MigrateError::Driver)?;
    let mut pk_pairs: Vec<(i64, String)> = rows
        .into_iter()
        .filter_map(|r| {
            let pk: i64 = r.try_get("pk").ok()?;
            if pk > 0 {
                let name: String = r.try_get("name").ok()?;
                Some((pk, name))
            } else {
                None
            }
        })
        .collect();
    // `pk` is the column's position in the key, so sort by it to
    // get the composite order right.
    pk_pairs.sort_by_key(|(ord, _)| *ord);
    Ok(pk_pairs.into_iter().map(|(_, n)| n).collect())
}

#[cfg(feature = "sqlite")]
async fn list_fks_sqlite(
    pool: &sqlx::SqlitePool,
    table: &str,
) -> Result<Vec<(String, String)>, MigrateError> {
    use sqlx::Row as _;
    let pragma = format!(
        "PRAGMA foreign_key_list({})",
        crate::sql::quote_with(table, '"')
    );
    let rows = crate::sql::audited::query(&pragma)
        .fetch_all(pool)
        .await
        .map_err(MigrateError::Driver)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let local: String = r.try_get("from").unwrap_or_default();
        let target: String = r.try_get("table").unwrap_or_default();
        out.push((local, target));
    }
    Ok(out)
}

#[cfg(feature = "sqlite")]
async fn list_views_sqlite(
    pool: &sqlx::SqlitePool,
    only: Option<&str>,
) -> Result<Vec<String>, MigrateError> {
    use sqlx::Row as _;
    let sql = if only.is_some() {
        "SELECT name FROM sqlite_master WHERE type = 'view' AND name NOT LIKE 'sqlite_%' AND name = ? ORDER BY name"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'view' AND name NOT LIKE 'sqlite_%' ORDER BY name"
    };
    let mut q = crate::sql::audited::query(&sql);
    if let Some(v) = only {
        q = q.bind(v);
    }
    let rows = q.fetch_all(pool).await.map_err(MigrateError::Driver)?;
    Ok(rows
        .into_iter()
        .map(|r| r.try_get::<String, _>("name").unwrap_or_default())
        .collect())
}

#[cfg(feature = "sqlite")]
async fn view_definition_sqlite(
    pool: &sqlx::SqlitePool,
    view: &str,
) -> Result<Option<String>, MigrateError> {
    let def: Option<String> = crate::sql::audited::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'view' AND name = ?",
    )
    .bind(view)
    .fetch_optional(pool)
    .await
    .map_err(MigrateError::Driver)?
    .flatten();
    Ok(def)
}

/// Parse a SQLite declared type like `VARCHAR(80)` → `("varchar", Some(80))`,
/// `INTEGER` → `("INTEGER", None)`. Whitespace-tolerant.
#[cfg(feature = "sqlite")]
fn parse_sqlite_type(s: &str) -> (&str, Option<i32>) {
    let s = s.trim();
    if let Some(open) = s.find('(') {
        if let Some(close) = s[open..].find(')') {
            let inner = s[open + 1..open + close].trim();
            // Take the first numeric token (handles `DECIMAL(10,2)` too).
            let first = inner.split(',').next().unwrap_or(inner).trim();
            if let Ok(n) = first.parse::<i32>() {
                return (s[..open].trim(), Some(n));
            }
        }
    }
    (s, None)
}

// ====================================================================
// Type mapping per backend
// ====================================================================

/// Map a Postgres `udt_name` to a `(rust_type, notes)` tuple.
pub(super) fn pg_type_to_rust(udt_name: &str) -> (&'static str, Option<&'static str>) {
    match udt_name {
        "bool" => ("bool", None),
        "int2" => ("i16", None),
        "int4" => ("i32", None),
        "int8" => ("i64", None),
        "float4" => ("f32", None),
        "float8" => ("f64", None),
        "numeric" => (
            "rust_decimal::Decimal",
            Some("// TODO: numeric → Decimal requires the `rust_decimal` dep"),
        ),
        "varchar" | "bpchar" | "text" | "citext" => ("String", None),
        "uuid" => ("uuid::Uuid", None),
        "jsonb" => ("serde_json::Value", None),
        "json" => (
            "serde_json::Value",
            Some("// TODO: `json` has no `=` or `@>`, and filters bind jsonb; ALTER the column TYPE jsonb"),
        ),
        "timestamptz" => ("chrono::DateTime<chrono::Utc>", None),
        "timestamp" => (
            "chrono::NaiveDateTime",
            Some("// TODO: `timestamp` (no tz) — prefer `timestamptz` if the column is a real point-in-time"),
        ),
        "date" => ("chrono::NaiveDate", None),
        "time" => ("chrono::NaiveTime", None),
        "bytea" => (
            "Vec<u8>",
            Some("// TODO: `bytea` is not a first-class rustango FieldType yet"),
        ),
        _ => (
            "String",
            Some(
                "// TODO: unknown PG type — falling back to String. \
                 Map to a real Rust type before persisting.",
            ),
        ),
    }
}

/// The MySQL type token [`mysql_type_to_rust`] maps: `bool` for
/// `tinyint(1)`, `<type> unsigned` for an unsigned integer.
#[cfg(any(feature = "mysql", test))]
fn mysql_udt(data_type: &str, column_type: &str) -> String {
    let column_type = column_type.to_ascii_lowercase();
    if column_type.starts_with("tinyint(1)") {
        "bool".to_owned()
    } else if column_type.contains("unsigned") {
        format!("{data_type} unsigned")
    } else {
        data_type.to_owned()
    }
}

/// A MySQL `COLUMN_DEFAULT` as SQL, read as the v2 catalog reads it, without
/// the `_utf8mb4` introducer MySQL adds to each string in an expression.
#[cfg(any(feature = "mysql", test))]
pub(crate) fn mysql_default_sql(default: &str, data_type: &str, extra: &str) -> String {
    let sql = super::v2::norm::mysql_catalog_default_sql(default, data_type, extra);
    drop_utf8mb4_introducers(&sql)
}

/// `_utf8mb4'x'` as `'x'`: the connection charset's introducer, which only
/// MySQL parses. Other charsets change the value, so they stay.
#[cfg(any(feature = "mysql", test))]
fn drop_utf8mb4_introducers(sql: &str) -> String {
    use super::v2::norm::{tokenize, Tok};
    let Ok(toks) = tokenize(crate::sql::DialectKind::Mysql, sql) else {
        return sql.to_owned();
    };
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for w in toks.windows(2) {
        if matches!(&w[0].tok, Tok::Ident(id) if id == "_utf8mb4")
            && matches!(w[1].tok, Tok::Str(_))
        {
            out.push_str(&sql[at..w[0].start]);
            at = w[1].start;
        }
    }
    out.push_str(&sql[at..]);
    out
}

/// A MariaDB `COLUMN_DEFAULT` as SQL: literals come quoted, no default is
/// `NULL`, and an expression is bare with no `DEFAULT_GENERATED` flag.
#[cfg(any(feature = "mysql", test))]
fn mariadb_default_sql(default: &str, data_type: &str) -> Option<String> {
    if default == "NULL" {
        return None;
    }
    if default.starts_with('\'') {
        return Some(default.to_owned());
    }
    let upper = default.to_ascii_uppercase();
    if upper.starts_with("CURRENT_TIMESTAMP") {
        let bare = upper.strip_suffix("()").unwrap_or(&upper);
        return Some(bare.to_owned());
    }
    // MariaDB does not escape an expression the way MySQL does.
    if default.contains('(') {
        return Some(format!("({default})"));
    }
    Some(mysql_default_sql(default, data_type, ""))
}

/// Map a MySQL type token (see [`mysql_udt`]) to a `(rust_type, notes)` tuple.
pub(super) fn mysql_type_to_rust(data_type: &str) -> (&'static str, Option<&'static str>) {
    const UNSIGNED: &str = "// TODO: unsigned column mapped to a signed type; sqlx decodes \
                            it only into an unsigned one, which rustango lacks";
    let t = data_type.to_ascii_lowercase();
    match t.as_str() {
        "bool" | "boolean" => ("bool", None),
        "tinyint" | "smallint" => ("i16", None),
        "mediumint" | "int" | "integer" => ("i32", None),
        "bigint" => ("i64", None),
        "tinyint unsigned" | "smallint unsigned" => ("i32", Some(UNSIGNED)),
        "mediumint unsigned" | "int unsigned" | "integer unsigned" | "bigint unsigned" => {
            ("i64", Some(UNSIGNED))
        }
        "float" => ("f32", None),
        "double" | "real" => ("f64", None),
        "decimal" | "numeric" => (
            "rust_decimal::Decimal",
            Some("// TODO: decimal → Decimal requires the `rust_decimal` dep"),
        ),
        "varchar" | "char" | "text" | "longtext" | "mediumtext" | "tinytext" => ("String", None),
        "json" => ("serde_json::Value", None),
        "datetime" | "timestamp" => ("chrono::DateTime<chrono::Utc>", None),
        "date" => ("chrono::NaiveDate", None),
        "time" => ("chrono::NaiveTime", None),
        "binary" | "varbinary" | "blob" | "longblob" | "mediumblob" | "tinyblob" => (
            "Vec<u8>",
            Some("// TODO: binary types are not first-class rustango FieldType yet"),
        ),
        // A deprecated unsigned `decimal` / `double` maps as the signed type.
        _ if t.ends_with(" unsigned") => mysql_type_to_rust(t.trim_end_matches(" unsigned")),
        _ => (
            "String",
            Some(
                "// TODO: unknown MySQL type — falling back to String. \
                 Map to a real Rust type before persisting.",
            ),
        ),
    }
}

/// Map a SQLite declared type to a `(rust_type, notes)` pair. Match
/// is case-insensitive with parens stripped. SQLite's type affinity
/// makes declared types loose, so this follows common conventions.
pub(super) fn sqlite_type_to_rust(declared: &str) -> (&'static str, Option<&'static str>) {
    let upper = declared.trim().to_ascii_uppercase();
    if upper.contains("INT") {
        return ("i64", None);
    }
    if upper.contains("CHAR")
        || upper.contains("CLOB")
        || upper.contains("TEXT")
        || upper.is_empty()
    {
        return ("String", None);
    }
    if upper.contains("BLOB") {
        return (
            "Vec<u8>",
            Some("// TODO: BLOB columns are not first-class rustango FieldType yet"),
        );
    }
    if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        return ("f64", None);
    }
    if upper.contains("BOOL") {
        return ("bool", None);
    }
    if upper.contains("DATETIME") || upper.contains("TIMESTAMP") {
        return ("chrono::DateTime<chrono::Utc>", None);
    }
    if upper == "DATE" {
        return ("chrono::NaiveDate", None);
    }
    if upper.contains("DECIMAL") || upper.contains("NUMERIC") {
        return (
            "rust_decimal::Decimal",
            Some("// TODO: decimal → Decimal requires the `rust_decimal` dep"),
        );
    }
    (
        "String",
        Some(
            "// TODO: unknown SQLite-declared type — falling back to String. \
             Adjust if the column stores non-text data.",
        ),
    )
}

/// Backend-aware type dispatch used by the emit pass.
fn dialect_type_to_rust(dialect: DialectKind, udt: &str) -> (&'static str, Option<&'static str>) {
    match dialect {
        DialectKind::Postgres => pg_type_to_rust(udt),
        DialectKind::Mysql => mysql_type_to_rust(udt),
        DialectKind::Sqlite => sqlite_type_to_rust(udt),
    }
}

// ====================================================================
// Emit
// ====================================================================

/// PascalCase the table name into a Rust type identifier; any character
/// an identifier cannot hold starts a new word.
pub(super) fn table_to_struct_name(table: &str) -> String {
    let mut out = String::with_capacity(table.len());
    let mut next_upper = true;
    for c in table.chars() {
        if !c.is_alphanumeric() {
            next_upper = true;
            continue;
        }
        if next_upper {
            out.extend(c.to_uppercase());
            next_upper = false;
        } else {
            out.push(c);
        }
    }
    if out.is_empty() {
        out.push_str("Unnamed");
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'T');
    } else if matches!(out.as_str(), "Self" | "Model" | "Auto") {
        // `Model` / `Auto` would shadow the header's imports.
        out.push('_');
    }
    out
}

/// A field name per column; one that `sanitize_field_name` gave an
/// earlier column takes the first free `_N` suffix.
fn field_names(columns: &[ColumnRow]) -> Vec<String> {
    let mut used = std::collections::HashSet::new();
    columns
        .iter()
        .map(|col| {
            let base = sanitize_field_name(&col.name);
            let mut name = base.clone();
            let mut n = 2;
            while !used.insert(name.clone()) {
                name = format!("{}_{n}", base.trim_start_matches("r#"));
                n += 1;
            }
            name
        })
        .collect()
}

/// `s` as a Rust string literal, for the attribute values inspectdb writes.
fn rust_str(s: &str) -> String {
    format!("{s:?}")
}

/// `default` minus the casts PostgreSQL appends (`'{}'::jsonb`), cut only
/// outside quotes and parentheses so `'a::b'` survives.
fn strip_pg_cast(default: &str) -> &str {
    let (mut depth, mut quoted, mut cut) = (0_i32, false, None);
    let bytes = default.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth -= 1,
            b':' if !quoted && depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                cut.get_or_insert(i);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    default[..cut.unwrap_or(default.len())].trim()
}

/// Emit one `#[derive(Model)]` block for a table.
#[cfg(test)]
fn write_model<W: Write>(
    w: &mut W,
    table: &str,
    columns: &[ColumnRow],
    pk_columns: &[String],
    fks: &[(String, String)],
) -> std::io::Result<()> {
    write_model_with_dialect(w, table, columns, pk_columns, fks, DialectKind::Postgres)
}

/// Emit one `#[derive(Model)]` block for a SQL view. The struct gets
/// `#[rustango(view)]`, so the migration runner never creates or
/// drops it. When `definition` is present it goes in a fenced doc
/// comment above the struct.
///
/// No PK or FK attributes are emitted: the view's own query already
/// constrains those. Add `#[rustango(primary_key)]` by hand if you
/// want one column to act as the ORM-side identity.
fn write_view_model_with_dialect<W: Write>(
    w: &mut W,
    view: &str,
    columns: &[ColumnRow],
    definition: Option<&str>,
    dialect: DialectKind,
) -> std::io::Result<()> {
    let struct_name = table_to_struct_name(view);
    // A quoted identifier may hold a newline, which would end the comment.
    let view_doc = escape_for_comment(view);
    writeln!(w, "/// Auto-emitted from view `{view_doc}` by `inspectdb`.")?;
    writeln!(w, "///")?;
    writeln!(
        w,
        "/// This struct is backed by a SQL **view** — `#[rustango(view)]` tells the"
    )?;
    writeln!(
        w,
        "/// migration runner to skip `CREATE TABLE` / `DROP TABLE` against it."
    )?;
    if let Some(def) = definition {
        let trimmed = def.trim();
        if !trimmed.is_empty() {
            writeln!(w, "///")?;
            writeln!(w, "/// ```sql")?;
            for line in trimmed.lines() {
                writeln!(w, "/// {}", escape_for_comment(line))?;
            }
            writeln!(w, "/// ```")?;
        }
    }
    writeln!(w, "#[derive(Model, Debug, Clone)]")?;
    writeln!(w, "#[rustango(table = {}, view)]", rust_str(view))?;
    writeln!(w, "pub struct {struct_name} {{")?;
    for (col, name) in columns.iter().zip(field_names(columns)) {
        emit_field_as(w, col, &name, None, &[], dialect)?;
    }
    writeln!(w, "}}")?;
    Ok(())
}

fn write_model_with_dialect<W: Write>(
    w: &mut W,
    table: &str,
    columns: &[ColumnRow],
    pk_columns: &[String],
    fks: &[(String, String)],
    dialect: DialectKind,
) -> std::io::Result<()> {
    let struct_name = table_to_struct_name(table);
    writeln!(
        w,
        "/// Auto-emitted from `{}` by `inspectdb`.",
        escape_for_comment(table)
    )?;
    if pk_columns.len() > 1 {
        writeln!(
            w,
            "/// NOTE: composite primary key — `inspectdb` picked `{}`. Adjust as needed.",
            escape_for_comment(pk_columns.first().map(String::as_str).unwrap_or("(none)"))
        )?;
    }
    writeln!(w, "#[derive(Model, Debug, Clone)]")?;
    writeln!(w, "#[rustango(table = {})]", rust_str(table))?;
    writeln!(w, "pub struct {struct_name} {{")?;
    let pk_first = pk_columns.first().cloned();
    for (col, name) in columns.iter().zip(field_names(columns)) {
        emit_field_as(w, col, &name, pk_first.as_deref(), fks, dialect)?;
    }
    writeln!(w, "}}")?;
    Ok(())
}

/// [`emit_field_as`] under the column's own sanitized name.
#[cfg(test)]
fn emit_field<W: Write>(
    w: &mut W,
    col: &ColumnRow,
    pk_column: Option<&str>,
    fks: &[(String, String)],
    dialect: DialectKind,
) -> std::io::Result<()> {
    emit_field_as(
        w,
        col,
        &sanitize_field_name(&col.name),
        pk_column,
        fks,
        dialect,
    )
}

fn emit_field_as<W: Write>(
    w: &mut W,
    col: &ColumnRow,
    field_name: &str,
    pk_column: Option<&str>,
    fks: &[(String, String)],
    dialect: DialectKind,
) -> std::io::Result<()> {
    let (rust_ty, todo_note) = dialect_type_to_rust(dialect, &col.udt_name);
    let is_pk = pk_column == Some(col.name.as_str());
    let fk_target = fks
        .iter()
        .find(|(local, _)| local == &col.name)
        .map(|(_, target)| target.as_str());

    let mut attrs: Vec<String> = Vec::new();
    if field_name.trim_start_matches("r#") != col.name {
        attrs.push(format!("column = {}", rust_str(&col.name)));
    }
    if is_pk {
        attrs.push("primary_key".into());
    }
    if let Some(target) = fk_target {
        attrs.push(format!("fk = {}", rust_str(target)));
    }
    if let Some(max) = col.max_length {
        let lower = col.udt_name.to_ascii_lowercase();
        if lower == "varchar" || lower == "bpchar" || lower == "char" {
            attrs.push(format!("max_length = {max}"));
        }
    }
    if !col.is_auto {
        if let Some(default) = &col.default {
            let cleaned = strip_pg_cast(default);
            if !cleaned.is_empty() {
                attrs.push(format!("default = {}", rust_str(cleaned)));
            }
        }
    }

    let final_ty = if col.is_auto && is_pk {
        format!("Auto<{rust_ty}>")
    } else if col.nullable {
        format!("Option<{rust_ty}>")
    } else {
        rust_ty.to_owned()
    };

    if let Some(note) = todo_note {
        writeln!(w, "    {note}")?;
    }
    if !attrs.is_empty() {
        writeln!(w, "    #[rustango({})]", attrs.join(", "))?;
    }
    writeln!(w, "    pub {field_name}: {final_ty},")?;
    Ok(())
}

/// A field identifier for column `name`: lower-cased, other characters
/// as `_`, a leading digit prefixed; `emit_field` adds `column = ".."`
/// when it differs. The derive refuses a column like `Order-Date`
/// there, naming it, instead of failing to parse the field.
fn sanitize_field_name(name: &str) -> String {
    const RUST_KEYWORDS: &[&str] = &[
        "as", "break", "const", "continue", "else", "enum", "extern", "false", "fn", "for", "if",
        "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
        "static", "struct", "trait", "true", "type", "unsafe", "use", "where", "while", "async",
        "await", "dyn", "abstract", "become", "box", "do", "final", "macro", "override", "priv",
        "typeof", "unsized", "virtual", "yield", "try",
    ];
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if s.chars().all(|c| c == '_') {
        s.push_str("field");
    }
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, '_');
    }
    if matches!(s.as_str(), "self" | "super" | "crate") {
        // No raw form exists for these.
        s.push('_');
    } else if RUST_KEYWORDS.contains(&s.as_str()) {
        s.insert_str(0, "r#");
    }
    s
}

fn escape_for_comment(s: &str) -> String {
    s.replace(['\n', '\r'], " ").replace("*/", "* /")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_defaults_to_public_schema() {
        let a = parse_inspectdb_args(&[]).unwrap();
        assert_eq!(a.schema, "public");
        assert!(a.table.is_none());
        assert_eq!(a.crate_root, "rustango");
    }

    #[test]
    fn parse_args_picks_up_schema_and_table() {
        let a = parse_inspectdb_args(&[
            "--schema".into(),
            "reporting".into(),
            "--table".into(),
            "events".into(),
        ])
        .unwrap();
        assert_eq!(a.schema, "reporting");
        assert_eq!(a.table.as_deref(), Some("events"));
    }

    #[test]
    fn parse_args_picks_up_crate_root() {
        let a = parse_inspectdb_args(&["--crate".into(), "rustango_orm".into()]).unwrap();
        assert_eq!(a.crate_root, "rustango_orm");

        // Any identifier is accepted, trimmed but otherwise passed
        // through, so a renamed dependency works.
        let renamed = parse_inspectdb_args(&["--crate".into(), "  orm  ".into()]).unwrap();
        assert_eq!(renamed.crate_root, "orm");
    }

    #[test]
    fn parse_args_rejects_missing_value() {
        assert!(parse_inspectdb_args(&["--schema".into()]).is_err());
        assert!(parse_inspectdb_args(&["--table".into()]).is_err());
        // `--crate` with no value fails the same way.
        assert!(parse_inspectdb_args(&["--crate".into()]).is_err());
    }

    #[test]
    fn parse_args_rejects_empty_crate_root() {
        // An empty name would emit `use ::sql::Auto;`, which does not
        // compile, so reject it at parse time.
        let err = parse_inspectdb_args(&["--crate".into(), "".into()])
            .err()
            .expect("empty crate name must error");
        assert!(format!("{err}").contains("must not be empty"));
    }

    #[test]
    fn header_emits_default_crate_root_bit_identically() {
        let mut buf = Vec::<u8>::new();
        write_header(&mut buf, "public", DialectKind::Postgres, "rustango").unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("use rustango::sql::Auto;"));
        assert!(out.contains("use rustango::Model;"));
        assert!(!out.contains("rustango_orm"));
    }

    #[test]
    fn header_threads_renamed_crate_root_into_use_statements() {
        let mut buf = Vec::<u8>::new();
        write_header(&mut buf, "public", DialectKind::Postgres, "rustango_orm").unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("use rustango_orm::sql::Auto;"));
        assert!(out.contains("use rustango_orm::Model;"));
        // No bare `rustango::` may survive, or the emitted source
        // fails to build against the renamed crate alone.
        assert!(!out.contains("use rustango::"));
    }

    #[test]
    fn parse_args_rejects_unknown_flag() {
        let err = parse_inspectdb_args(&["--bogus".into()]).unwrap_err();
        assert!(format!("{err}").contains("--bogus"));
    }

    #[test]
    fn pg_type_to_rust_covers_common_types() {
        assert_eq!(pg_type_to_rust("int8").0, "i64");
        assert_eq!(pg_type_to_rust("int4").0, "i32");
        assert_eq!(pg_type_to_rust("varchar").0, "String");
        assert_eq!(pg_type_to_rust("uuid").0, "uuid::Uuid");
        assert_eq!(
            pg_type_to_rust("timestamptz").0,
            "chrono::DateTime<chrono::Utc>"
        );
        assert_eq!(pg_type_to_rust("jsonb").0, "serde_json::Value");
        assert_eq!(pg_type_to_rust("bool").0, "bool");
    }

    /// Plain `json` decodes as Value but cannot be filtered like jsonb.
    #[test]
    fn pg_json_column_gets_a_jsonb_note() {
        assert_eq!(pg_type_to_rust("jsonb").1, None);
        let (ty, note) = pg_type_to_rust("json");
        assert_eq!(ty, "serde_json::Value");
        assert!(note.is_some_and(|n| n.contains("jsonb")), "{note:?}");
    }

    #[test]
    fn pg_type_to_rust_unknown_falls_back_to_string_with_note() {
        let (ty, note) = pg_type_to_rust("hstore");
        assert_eq!(ty, "String");
        assert!(note.is_some_and(|n| n.contains("TODO")));
    }

    #[test]
    fn mysql_type_to_rust_covers_common_types() {
        assert_eq!(mysql_type_to_rust("bigint").0, "i64");
        assert_eq!(mysql_type_to_rust("INT").0, "i32");
        assert_eq!(mysql_type_to_rust("VARCHAR").0, "String");
        assert_eq!(mysql_type_to_rust("json").0, "serde_json::Value");
        assert_eq!(
            mysql_type_to_rust("DATETIME").0,
            "chrono::DateTime<chrono::Utc>"
        );
        assert_eq!(mysql_type_to_rust("BOOLEAN").0, "bool");
        assert_eq!(mysql_type_to_rust("tinyint").0, "i16");
    }

    /// Only `tinyint(1)` is a bool; unsigned ints widen.
    #[test]
    fn mysql_column_type_picks_bool_and_unsigned() {
        let ty = |d: &str, c: &str| mysql_type_to_rust(&mysql_udt(d, c));
        assert_eq!(ty("tinyint", "tinyint(1)").0, "bool");
        assert_eq!(ty("tinyint", "tinyint").0, "i16");
        assert_eq!(
            ty("int", "int unsigned"),
            ("i64", ty("int", "int unsigned").1)
        );
        assert!(
            ty("int", "int unsigned").1.is_some(),
            "unsigned carries a TODO"
        );
        assert_eq!(ty("smallint", "smallint unsigned").0, "i32");
        assert_eq!(ty("int", "int").0, "i32");
        assert_eq!(ty("double", "double unsigned").0, "f64");
    }

    /// MySQL literals are quoted, expressions parenthesised.
    #[test]
    fn mysql_default_becomes_sql() {
        assert_eq!(mysql_default_sql("pending", "varchar", ""), "'pending'");
        assert_eq!(mysql_default_sql(r"it's \x", "varchar", ""), r"'it''s \\x'");
        assert_eq!(mysql_default_sql("0", "tinyint", ""), "0");
        assert_eq!(
            mysql_default_sql("uuid()", "char", "DEFAULT_GENERATED"),
            "(uuid())"
        );
        assert_eq!(
            mysql_default_sql("CURRENT_TIMESTAMP", "datetime", "DEFAULT_GENERATED"),
            "CURRENT_TIMESTAMP"
        );
    }

    /// An expression default comes back as SQL that parses: the catalog's
    /// escapes undone, the `_utf8mb4` introducer dropped, others kept.
    #[test]
    fn mysql_expression_default_drops_catalog_escapes() {
        let expr = |raw: &str| mysql_default_sql(raw, "json", "DEFAULT_GENERATED");
        assert_eq!(expr(r"_utf8mb4\'{}\'"), "('{}')");
        assert_eq!(expr(r"_UTF8MB4\'[]\'"), "('[]')");
        assert_eq!(expr(r"_latin1\'{}\'"), "(_latin1'{}')");
        assert_eq!(
            expr(r"concat(_utf8mb4\'_utf8mb4\\\'x\',_utf8mb4\'y\')"),
            r"(concat('_utf8mb4\'x','y'))"
        );
    }

    #[test]
    fn mariadb_default_becomes_sql() {
        assert_eq!(
            mariadb_default_sql("'pending'", "varchar").as_deref(),
            Some("'pending'")
        );
        assert_eq!(mariadb_default_sql("NULL", "date"), None);
        assert_eq!(mariadb_default_sql("3", "tinyint").as_deref(), Some("3"));
        assert_eq!(
            mariadb_default_sql("uuid()", "char").as_deref(),
            Some("(uuid())")
        );
        assert_eq!(
            mariadb_default_sql("current_timestamp()", "datetime").as_deref(),
            Some("CURRENT_TIMESTAMP")
        );
        assert_eq!(
            mariadb_default_sql("current_timestamp(6)", "datetime").as_deref(),
            Some("CURRENT_TIMESTAMP(6)")
        );
    }

    /// Only a top-level PG cast is cut.
    #[test]
    fn strip_pg_cast_keeps_quoted_and_nested_colons() {
        assert_eq!(strip_pg_cast(r#"'{"a":1}'::jsonb"#), r#"'{"a":1}'"#);
        assert_eq!(strip_pg_cast("'a::b'::text"), "'a::b'");
        assert_eq!(strip_pg_cast("'it''s'::character varying"), "'it''s'");
        assert_eq!(
            strip_pg_cast("(now() + '1 day'::interval)"),
            "(now() + '1 day'::interval)"
        );
        assert_eq!(strip_pg_cast("now()"), "now()");
    }

    /// Attribute values are Rust literals, so quotes cannot end them.
    #[test]
    fn emit_field_escapes_default_for_rust() {
        let mut buf: Vec<u8> = Vec::new();
        let col = ColumnRow {
            name: "meta".into(),
            udt_name: "jsonb".into(),
            nullable: false,
            max_length: None,
            default: Some(r#"'{"a":"\"}'::jsonb"#.into()),
            is_auto: false,
        };
        emit_field(&mut buf, &col, None, &[], DialectKind::Postgres).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(
            out.contains(r#"default = "'{\"a\":\"\\\"}'""#),
            "got: {out}"
        );
    }

    #[test]
    fn sqlite_type_to_rust_handles_affinity_rules() {
        assert_eq!(sqlite_type_to_rust("INTEGER").0, "i64");
        assert_eq!(sqlite_type_to_rust("BIGINT").0, "i64");
        assert_eq!(sqlite_type_to_rust("TEXT").0, "String");
        assert_eq!(sqlite_type_to_rust("VARCHAR").0, "String");
        assert_eq!(sqlite_type_to_rust("REAL").0, "f64");
        assert_eq!(sqlite_type_to_rust("BLOB").0, "Vec<u8>");
        assert_eq!(sqlite_type_to_rust("BOOLEAN").0, "bool");
        assert_eq!(
            sqlite_type_to_rust("DATETIME").0,
            "chrono::DateTime<chrono::Utc>"
        );
        assert_eq!(sqlite_type_to_rust("").0, "String");
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn parse_sqlite_type_strips_parens_for_max_length() {
        assert_eq!(parse_sqlite_type("VARCHAR(80)"), ("VARCHAR", Some(80)));
        assert_eq!(parse_sqlite_type("INTEGER"), ("INTEGER", None));
        assert_eq!(parse_sqlite_type("DECIMAL(10,2)"), ("DECIMAL", Some(10)));
        assert_eq!(parse_sqlite_type(" CHAR (32) "), ("CHAR", Some(32)));
    }

    #[test]
    fn field_names_never_repeat() {
        let col = |name: &str| ColumnRow {
            name: name.into(),
            udt_name: "text".into(),
            nullable: false,
            max_length: None,
            default: None,
            is_auto: false,
        };
        let cols = [
            col("Name"),
            col("name"),
            col("name_2"),
            col("type"),
            col("TYPE"),
        ];
        let mut buf: Vec<u8> = Vec::new();
        write_model(&mut buf, "people", &cols, &[], &[]).unwrap();
        let out = String::from_utf8(buf).unwrap();
        let fields: Vec<&str> = out
            .lines()
            .filter_map(|l| l.strip_prefix("    pub ")?.split(':').next())
            .collect();
        assert_eq!(
            fields,
            ["name", "name_2", "name_2_2", "r#type", "type_2"],
            "{out}"
        );
        assert!(out.contains(r#"column = "TYPE""#), "{out}");
    }

    #[test]
    fn table_to_struct_name_pascalcases() {
        assert_eq!(table_to_struct_name("user"), "User");
        assert_eq!(table_to_struct_name("user_profile"), "UserProfile");
        assert_eq!(table_to_struct_name("audit_log_entry"), "AuditLogEntry");
        assert_eq!(table_to_struct_name(""), "Unnamed");
        assert_eq!(table_to_struct_name("Order-Items"), "OrderItems");
        assert_eq!(table_to_struct_name("order.items$2"), "OrderItems2");
        assert_eq!(table_to_struct_name("2fa_codes"), "T2faCodes");
        assert_eq!(table_to_struct_name("self"), "Self_");
        assert_eq!(table_to_struct_name("model"), "Model_");
        assert_eq!(table_to_struct_name("auto"), "Auto_");
    }

    #[test]
    fn sanitize_field_name_wraps_keywords() {
        assert_eq!(sanitize_field_name("type"), "r#type");
        assert_eq!(sanitize_field_name("match"), "r#match");
        assert_eq!(sanitize_field_name("normal"), "normal");
    }

    /// Any column name becomes an identifier.
    #[test]
    fn sanitize_field_name_makes_identifiers() {
        assert_eq!(sanitize_field_name("Order-Date"), "order_date");
        assert_eq!(sanitize_field_name("2fa_code"), "_2fa_code");
        assert_eq!(sanitize_field_name("self"), "self_");
        assert_eq!(sanitize_field_name("Self"), "self_");
        assert_eq!(sanitize_field_name("-"), "_field");
        assert_eq!(sanitize_field_name("Type"), "r#type");
    }

    #[test]
    fn emit_field_chooses_correct_wrapper_per_state() {
        let mut buf: Vec<u8> = Vec::new();
        let cols = [
            ColumnRow {
                name: "id".into(),
                udt_name: "int8".into(),
                nullable: false,
                max_length: None,
                default: Some("nextval('users_id_seq')".into()),
                is_auto: true,
            },
            ColumnRow {
                name: "name".into(),
                udt_name: "varchar".into(),
                nullable: false,
                max_length: Some(80),
                default: None,
                is_auto: false,
            },
            ColumnRow {
                name: "bio".into(),
                udt_name: "text".into(),
                nullable: true,
                max_length: None,
                default: None,
                is_auto: false,
            },
        ];
        for col in &cols {
            emit_field(&mut buf, col, Some("id"), &[], DialectKind::Postgres).unwrap();
        }
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("pub id: Auto<i64>"), "got: {out}");
        assert!(out.contains("pub name: String"), "got: {out}");
        assert!(out.contains("pub bio: Option<String>"), "got: {out}");
        assert!(out.contains("max_length = 80"));
        assert!(out.contains("primary_key"));
    }

    #[test]
    fn emit_field_attaches_fk_attribute() {
        let mut buf: Vec<u8> = Vec::new();
        let col = ColumnRow {
            name: "author_id".into(),
            udt_name: "int8".into(),
            nullable: false,
            max_length: None,
            default: None,
            is_auto: false,
        };
        emit_field(
            &mut buf,
            &col,
            Some("id"),
            &[("author_id".into(), "users".into())],
            DialectKind::Postgres,
        )
        .unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains(r#"fk = "users""#), "got: {out}");
        assert!(out.contains("pub author_id: i64"), "got: {out}");
    }

    #[test]
    fn write_model_handles_composite_pk_with_warning() {
        let mut buf: Vec<u8> = Vec::new();
        let cols = vec![
            ColumnRow {
                name: "user_id".into(),
                udt_name: "int8".into(),
                nullable: false,
                max_length: None,
                default: None,
                is_auto: false,
            },
            ColumnRow {
                name: "role_id".into(),
                udt_name: "int8".into(),
                nullable: false,
                max_length: None,
                default: None,
                is_auto: false,
            },
        ];
        let pk = vec!["user_id".to_owned(), "role_id".to_owned()];
        write_model(&mut buf, "user_roles", &cols, &pk, &[]).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(
            out.contains("composite primary key"),
            "expected composite-PK warning, got: {out}"
        );
        assert!(out.contains("pub struct UserRoles"));
    }

    /// A newline in a table, PK or view name cannot end the `///` line.
    #[test]
    fn doc_comments_escape_identifier_newlines() {
        let col = |name: &str| ColumnRow {
            name: name.into(),
            udt_name: "int8".into(),
            nullable: false,
            max_length: None,
            default: None,
            is_auto: false,
        };
        let evil = "t\npub fn injected() {}\r\n//";
        let pk = vec![evil.to_owned(), "b".to_owned()];
        let mut buf: Vec<u8> = Vec::new();
        write_model(&mut buf, evil, &[col("a"), col("b")], &pk, &[]).unwrap();
        write_view_model_with_dialect(&mut buf, evil, &[col("a")], None, DialectKind::Postgres)
            .unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(
            !out.lines().any(|l| l.starts_with("pub fn injected")),
            "{out}"
        );
        assert!(!out.contains('\r'), "{out}");
    }

    #[test]
    fn emit_field_strips_typecast_from_default() {
        let mut buf: Vec<u8> = Vec::new();
        let col = ColumnRow {
            name: "status".into(),
            udt_name: "varchar".into(),
            nullable: false,
            max_length: Some(20),
            default: Some("'pending'::character varying".into()),
            is_auto: false,
        };
        emit_field(&mut buf, &col, None, &[], DialectKind::Postgres).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(
            out.contains(r#"default = "'pending'""#),
            "expected stripped default, got: {out}"
        );
        assert!(
            !out.contains("character varying"),
            "typecast leaked through: {out}"
        );
    }

    #[test]
    fn emit_field_drops_nextval_default_when_auto() {
        let mut buf: Vec<u8> = Vec::new();
        let col = ColumnRow {
            name: "id".into(),
            udt_name: "int8".into(),
            nullable: false,
            max_length: None,
            default: Some("nextval('foo_id_seq')".into()),
            is_auto: true,
        };
        emit_field(&mut buf, &col, Some("id"), &[], DialectKind::Postgres).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(
            !out.contains("default ="),
            "nextval default should not surface, got: {out}"
        );
        assert!(out.contains("Auto<i64>"));
    }

    #[test]
    fn escape_for_comment_strips_dangerous_sequences() {
        assert_eq!(escape_for_comment("foo\nbar"), "foo bar");
        assert_eq!(escape_for_comment("a*/b"), "a* /b");
    }
}
