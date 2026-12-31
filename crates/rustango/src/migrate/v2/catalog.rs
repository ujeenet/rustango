//! The live catalog reader, one table at a time, on PG, MySQL and SQLite.
//!
//! Every value comes back as SQL text (defaults, expressions) so the
//! normalisers in [`super::norm`] compare it with what a v2 file declares.
//! Catalog SQL is per backend by nature, like `inspectdb`.

use super::norm::{self, Tok};
use super::render::{snapshot, TableRef};
use super::state::ColumnDef;
use super::typemap::{self, TypeFacts};
use crate::core::SqlValue;
use crate::migrate::{diff, MigrateError};
#[cfg(feature = "_dynmodels")]
use crate::sql::routines;
use crate::sql::{raw_execute_tx, raw_query_pool, DialectKind, ExecError, Pool};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTable {
    pub name: String,
    /// `None` on SQLite: no table comments (`probe: none`).
    pub comment: Option<String>,
    pub columns: Vec<LiveColumn>,
    pub indexes: Vec<LiveIndex>,
    pub checks: Vec<LiveCheck>,
    pub fks: Vec<LiveFk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveColumn {
    pub name: String,
    /// The catalog's type text (PG `format_type`, MySQL `COLUMN_TYPE`,
    /// SQLite declared type).
    pub raw_type: String,
    pub nullable: bool,
    /// DEFAULT as SQL text (MySQL literals re-quoted, escapes removed).
    pub default: Option<String>,
    pub generated: Option<LiveGenerated>,
    pub comment: Option<String>,
    /// Identity, serial, AUTO_INCREMENT or a ROWID alias.
    pub auto: bool,
    /// 1-based position in the primary key; `0` when not in it.
    #[cfg_attr(not(feature = "_dynmodels"), allow(dead_code))]
    pub pk: u32,
    /// What the type map reads.
    #[cfg_attr(not(feature = "_dynmodels"), allow(dead_code))]
    pub facts: TypeFacts,
}

impl LiveColumn {
    /// This column as the ORM sees it; `None` when it cannot carry it.
    #[cfg_attr(not(feature = "_dynmodels"), allow(dead_code))]
    pub(crate) fn mapped(&self, kind: DialectKind) -> Option<typemap::Mapped> {
        typemap::field_type_of(kind, &self.raw_type, &self.facts)
    }
}

/// Number the primary index's columns in `columns`, in key order.
fn mark_pk(columns: &mut [LiveColumn], indexes: &[LiveIndex]) {
    let Some(pk) = indexes.iter().find(|ix| ix.primary) else {
        return;
    };
    for (n, key) in (1..).zip(&pk.columns) {
        if let Some(c) = columns.iter_mut().find(|c| &c.name == key) {
            c.pk = n;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveGenerated {
    pub expr: String,
    pub stored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveIndex {
    pub name: String,
    /// Key columns, or the expression text for an expression key.
    pub columns: Vec<String>,
    pub include: Vec<String>,
    pub unique: bool,
    pub primary: bool,
    /// Access method, lowercase. MySQL InnoDB reports `btree` for `USING HASH`.
    pub method: String,
    pub predicate: Option<String>,
    /// PG `indisvalid AND indisready`; always `true` elsewhere.
    pub valid: bool,
    /// Backs a UNIQUE / PRIMARY KEY constraint (PG `conindid`, SQLite origin `u`/`pk`).
    pub constraint: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveCheck {
    /// `None` for an unnamed SQLite CHECK.
    pub name: Option<String>,
    pub expr: String,
    /// PG `convalidated` (`NOT VALID` → false); MySQL `ENFORCED`.
    pub validated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFk {
    /// `None` for an unnamed SQLite FK.
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub ref_table: String,
    /// The parent's schema (MySQL: database); `None` when it is the
    /// connection's own.
    pub ref_schema: Option<String>,
    pub ref_columns: Vec<String>,
    /// SQL token; `RESTRICT` and `NO ACTION` stay distinct here.
    pub on_delete: String,
    pub on_update: String,
    pub validated: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("catalog read: {0}")]
pub struct CatalogError(pub CatalogCause);

/// Why a catalog read failed.
#[derive(Debug, thiserror::Error)]
pub enum CatalogCause {
    /// The database failed or did not answer: a later try may work.
    #[error(transparent)]
    Exec(#[from] ExecError),
    /// What the catalog holds cannot be read.
    #[error("{0}")]
    Unreadable(String),
}

impl CatalogError {
    pub(super) fn unreadable(why: impl Into<String>) -> Self {
        Self(CatalogCause::Unreadable(why.into()))
    }
}

impl From<ExecError> for CatalogError {
    fn from(e: ExecError) -> Self {
        Self(e.into())
    }
}

impl From<norm::TokenizeError> for CatalogError {
    fn from(e: norm::TokenizeError) -> Self {
        Self::unreadable(e.0)
    }
}

impl From<CatalogError> for MigrateError {
    fn from(e: CatalogError) -> Self {
        let text = e.to_string();
        match e.0 {
            CatalogCause::Exec(e) => Self::told(text, e),
            CatalogCause::Unreadable(_) => Self::Validation(text),
        }
    }
}

impl From<&str> for TableRef {
    fn from(t: &str) -> Self {
        Self::own(t)
    }
}

impl From<&String> for TableRef {
    fn from(t: &String) -> Self {
        Self::own(t.as_str())
    }
}

impl From<&TableRef> for TableRef {
    fn from(t: &TableRef) -> Self {
        t.clone()
    }
}

/// Read a table where `at` says: a bare name in the pool's current
/// schema/database, a placed one in its schema; `None` when absent.
///
/// # Errors
/// Driver failures, or SQLite DDL text that does not parse.
pub(crate) async fn read_table(
    pool: &Pool,
    at: impl Into<TableRef>,
) -> Result<Option<LiveTable>, CatalogError> {
    let at = at.into();
    match pool.dialect().kind() {
        DialectKind::Postgres => pg::read(pool, &at).await,
        DialectKind::Mysql => my::read(pool, &at).await,
        DialectKind::Sqlite if at.schema.is_some() => Err(CatalogError::unreadable(format!(
            "SQLite has one schema: `{at}` cannot be read"
        ))),
        DialectKind::Sqlite => lite::read(pool, &at.table).await,
        #[allow(unreachable_patterns)]
        other => Err(CatalogError::unreadable(format!(
            "no catalog reader for {other:?}"
        ))),
    }
}

const SEP: char = '\u{1f}';

fn split(s: Option<String>) -> Vec<String> {
    s.map(|s| s.split(SEP).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn t(s: &str) -> Vec<SqlValue> {
    vec![SqlValue::from(s.to_owned())]
}

mod pg {
    use super::*;

    /// The oid of the schema bound as `$n`. Never `to_regnamespace`, which
    /// reads its text as SQL and folds an unquoted `MyApp` to `myapp`.
    pub(super) fn schema_oid(n: usize) -> String {
        format!("(SELECT n.oid FROM pg_namespace n WHERE n.nspname = ${n})")
    }

    /// The table's oid as a subquery, and its binds: `$1` the table, `$2`
    /// its schema when placed (a schema that does not exist finds nothing).
    pub(super) fn oid(at: &TableRef) -> (String, Vec<SqlValue>) {
        oid_of(at, "'r', 'p'")
    }

    /// The `pg_class` row of `at`, of one of these kinds.
    pub(super) fn oid_of(at: &TableRef, kinds: &str) -> (String, Vec<SqlValue>) {
        let ns = if at.schema.is_some() {
            schema_oid(2)
        } else {
            "current_schema()::regnamespace".to_owned()
        };
        let mut binds = t(&at.table);
        binds.extend(at.schema.as_deref().map(|s| SqlValue::from(s.to_owned())));
        (
            format!(
                "(SELECT c.oid FROM pg_class c WHERE c.relname = $1 \
                 AND c.relnamespace = {ns} AND c.relkind IN ({kinds}))"
            ),
            binds,
        )
    }

    fn action(sql_col: &str) -> String {
        format!(
            "CASE {sql_col} WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
             WHEN 'r' THEN 'RESTRICT' ELSE 'NO ACTION' END"
        )
    }

    pub(super) async fn read(
        pool: &Pool,
        at: &TableRef,
    ) -> Result<Option<LiveTable>, CatalogError> {
        let (oid, binds) = oid(at);
        let t = |_: &str| binds.clone();
        let table = at.table.as_str();
        let head: Vec<(Option<String>,)> = raw_query_pool(
            &format!("SELECT obj_description(o.oid, 'pg_class') FROM (SELECT {oid} AS oid) o WHERE o.oid IS NOT NULL"),
            t(table),
            pool,
        )
        .await?;
        let Some((comment,)) = head.into_iter().next() else {
            return Ok(None);
        };
        let cols: Vec<(String, String, i64, Option<String>, Option<String>, i64, Option<String>, i64, String, i64, i64, i64)> = raw_query_pool(
            &format!(
                "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), \
                 CASE WHEN a.attnotnull THEN 0 ELSE 1 END::int8, \
                 CASE WHEN a.attgenerated = '' THEN pg_get_expr(d.adbin, d.adrelid) END, \
                 CASE WHEN a.attgenerated <> '' THEN pg_get_expr(d.adbin, d.adrelid) END, \
                 CASE WHEN a.attgenerated = 's' THEN 1 ELSE 0 END::int8, \
                 col_description(a.attrelid, a.attnum), \
                 CASE WHEN a.attidentity <> '' OR pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%' THEN 1 ELSE 0 END::int8, \
                 {facts} \
                 FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 {join} \
                 WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                facts = typemap::PG_FACTS,
                join = typemap::PG_FACTS_JOIN,
            ),
            t(table),
            pool,
        )
        .await?;
        let mut columns: Vec<LiveColumn> = cols
            .into_iter()
            .map(
                |(
                    name,
                    raw_type,
                    nullable,
                    default,
                    gen,
                    stored,
                    comment,
                    auto,
                    ty,
                    typmod,
                    dims,
                    user,
                )| LiveColumn {
                    name,
                    raw_type,
                    nullable: nullable == 1,
                    // A serial's nextval is the auto flag, not a declared default.
                    default: default.filter(|_| auto == 0),
                    generated: gen.map(|expr| LiveGenerated {
                        expr,
                        stored: stored == 1,
                    }),
                    comment,
                    auto: auto == 1,
                    pk: 0,
                    facts: typemap::pg_facts(ty, typmod, dims, user),
                },
            )
            .collect();
        let idx: Vec<(String, i64, i64, String, Option<String>, Option<String>, Option<String>, i64, i64)> = raw_query_pool(
            &format!(
                "SELECT ic.relname::text, i.indisunique::int::int8, i.indisprimary::int::int8, am.amname::text, \
                 (SELECT string_agg(pg_get_indexdef(i.indexrelid, k, true), chr(31) ORDER BY k) \
                    FROM generate_series(1, i.indnkeyatts) k), \
                 (SELECT string_agg(pg_get_indexdef(i.indexrelid, k, true), chr(31) ORDER BY k) \
                    FROM generate_series(i.indnkeyatts + 1, i.indnatts) k), \
                 pg_get_expr(i.indpred, i.indrelid), (i.indisvalid AND i.indisready)::int::int8, \
                 EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid \
                    AND k.conrelid = i.indrelid AND k.contype IN ('u', 'p', 'x'))::int::int8 \
                 FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam \
                 WHERE i.indrelid = {oid} ORDER BY 1"
            ),
            t(table),
            pool,
        )
        .await?;
        let indexes: Vec<LiveIndex> = idx
            .into_iter()
            .map(
                |(name, unique, primary, method, keys, include, predicate, valid, constraint)| {
                    LiveIndex {
                        name,
                        columns: split(keys).into_iter().map(|c| unquote_pg(&c)).collect(),
                        include: split(include).into_iter().map(|c| unquote_pg(&c)).collect(),
                        unique: unique == 1,
                        primary: primary == 1,
                        method,
                        predicate,
                        valid: valid == 1,
                        constraint: constraint == 1,
                    }
                },
            )
            .collect();
        let checks: Vec<(String, String, i64)> = raw_query_pool(
            &format!(
                "SELECT conname::text, pg_get_expr(conbin, conrelid), convalidated::int::int8 FROM pg_constraint \
                 WHERE conrelid = {oid} AND contype = 'c' ORDER BY 1"
            ),
            t(table),
            pool,
        )
        .await?;
        let checks = checks
            .into_iter()
            .map(|(name, expr, v)| LiveCheck {
                name: Some(name),
                expr,
                validated: v == 1,
            })
            .collect();
        type FkRow = (
            String,
            Option<String>,
            String,
            Option<String>,
            String,
            String,
            i64,
            Option<String>,
        );
        let fks: Vec<FkRow> = raw_query_pool(
            &format!(
                "SELECT c.conname::text, \
                 (SELECT string_agg(a.attname::text, chr(31) ORDER BY k.ord) FROM unnest(c.conkey) WITH ORDINALITY k(n, ord) \
                    JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n), \
                 r.relname::text, \
                 (SELECT string_agg(a.attname::text, chr(31) ORDER BY k.ord) FROM unnest(c.confkey) WITH ORDINALITY k(n, ord) \
                    JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n), \
                 {}, {}, c.convalidated::int::int8, \
                 CASE WHEN rn.nspname = current_schema() THEN NULL ELSE rn.nspname::text END \
                 FROM pg_constraint c JOIN pg_class r ON r.oid = c.confrelid \
                 JOIN pg_namespace rn ON rn.oid = r.relnamespace \
                 WHERE c.conrelid = {oid} AND c.contype = 'f' ORDER BY 1",
                action("c.confdeltype"),
                action("c.confupdtype")
            ),
            t(table),
            pool,
        )
        .await?;
        let fks = fks
            .into_iter()
            .map(
                |(name, cols, ref_table, ref_cols, on_delete, on_update, v, ref_schema)| LiveFk {
                    name: Some(name),
                    columns: split(cols),
                    ref_table,
                    ref_schema,
                    ref_columns: split(ref_cols),
                    on_delete,
                    on_update,
                    validated: v == 1,
                },
            )
            .collect();
        mark_pk(&mut columns, &indexes);
        Ok(Some(LiveTable {
            name: table.to_owned(),
            comment,
            columns,
            indexes,
            checks,
            fks,
        }))
    }

    fn unquote_pg(s: &str) -> String {
        match s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            Some(inner) => inner.replace("\"\"", "\""),
            None => s.to_owned(),
        }
    }
}

mod my {
    use super::*;
    use crate::sql;

    /// `<prefix>TABLE_SCHEMA = … AND <prefix>TABLE_NAME = ?` for `at`, and
    /// its binds in text order.
    pub(super) fn place(at: &TableRef, prefix: &str) -> (String, Vec<SqlValue>) {
        match &at.schema {
            Some(s) => (
                format!("{prefix}TABLE_SCHEMA = ? AND {prefix}TABLE_NAME = ?"),
                vec![SqlValue::from(s.clone()), SqlValue::from(at.table.clone())],
            ),
            None => (
                format!("{prefix}TABLE_SCHEMA = DATABASE() AND {prefix}TABLE_NAME = ?"),
                t(&at.table),
            ),
        }
    }

    pub(super) async fn read(
        pool: &Pool,
        at: &TableRef,
    ) -> Result<Option<LiveTable>, CatalogError> {
        let (here, binds) = place(at, "");
        let t = |_: &str| binds.clone();
        let table = at.table.as_str();
        // A view is no table, as the PG and SQLite readers see it.
        let head: Vec<(String, String)> = raw_query_pool(
            &format!(
                "SELECT CAST(TABLE_COMMENT AS CHAR), CAST(VERSION() AS CHAR) \
                 FROM information_schema.TABLES WHERE {here} AND {}",
                sql::BASE_TABLE
            ),
            t(table),
            pool,
        )
        .await?;
        let Some((comment, version)) = head.into_iter().next() else {
            return Ok(None);
        };
        // MariaDB has no functional indexes nor unenforced checks, so no
        // `STATISTICS.EXPRESSION` / `TABLE_CONSTRAINTS.ENFORCED` (v1 FK repair reads here).
        let mariadb = crate::sql::mysql::is_mariadb(&version);
        let (expression, enforced) = if mariadb {
            ("NULL", "1")
        } else {
            (
                "CAST(EXPRESSION AS CHAR)",
                "CAST(tc.ENFORCED = 'YES' AS SIGNED)",
            )
        };
        type ColRow = (
            String,
            String,
            String,
            String,
            Option<String>,
            String,
            Option<String>,
            String,
        );
        // MariaDB's JSON is LONGTEXT in `COLUMN_TYPE`; `DATA_TYPE` names it.
        let mut type_sql = String::new();
        sql::MYSQL_DATA_TYPE.write(&mut type_sql);
        let (col_here, col_binds) = place(at, "c.");
        let cols: Vec<ColRow> = raw_query_pool(
            &format!(
                "SELECT CAST(c.COLUMN_NAME AS CHAR), CAST(c.COLUMN_TYPE AS CHAR), \
                 CAST({type_sql} AS CHAR), CAST(c.IS_NULLABLE AS CHAR), \
                 CAST(c.COLUMN_DEFAULT AS CHAR), CAST(c.EXTRA AS CHAR), \
                 CAST(c.GENERATION_EXPRESSION AS CHAR), CAST(c.COLUMN_COMMENT AS CHAR) \
                 FROM information_schema.COLUMNS c WHERE {col_here} ORDER BY c.ORDINAL_POSITION"
            ),
            col_binds,
            pool,
        )
        .await?;
        let mut columns: Vec<LiveColumn> = cols
            .into_iter()
            .map(
                |(name, raw_type, data_type, nullable, default, extra, gen, comment)| {
                    let up = extra.to_ascii_uppercase();
                    let generated = (up.contains("STORED GENERATED")
                        || up.contains("VIRTUAL GENERATED"))
                    .then(|| LiveGenerated {
                        expr: norm::mysql_unescape_catalog(gen.as_deref().unwrap_or_default()),
                        stored: up.contains("STORED"),
                    });
                    LiveColumn {
                        facts: TypeFacts {
                            name: data_type.to_ascii_lowercase(),
                            typmod: -1,
                            ..TypeFacts::default()
                        },
                        pk: 0,
                        name,
                        raw_type: if data_type == "json" {
                            data_type.clone()
                        } else {
                            raw_type
                        },
                        nullable: nullable.eq_ignore_ascii_case("YES"),
                        default: default.filter(|_| generated.is_none()).and_then(|d| {
                            if mariadb {
                                return crate::migrate::inspectdb::mariadb_default_sql(
                                    &d, &data_type,
                                );
                            }
                            Some(norm::mysql_catalog_default_sql(&d, &data_type, &extra))
                        }),
                        generated,
                        comment: Some(comment).filter(|c| !c.is_empty()),
                        auto: up.contains("AUTO_INCREMENT"),
                    }
                },
            )
            .collect();
        let stats: Vec<(String, i64, Option<String>, Option<String>, String)> = raw_query_pool(
            &format!(
                "SELECT CAST(INDEX_NAME AS CHAR), CAST(NON_UNIQUE AS SIGNED), CAST(COLUMN_NAME AS CHAR), \
                 {expression}, CAST(INDEX_TYPE AS CHAR) \
                 FROM information_schema.STATISTICS WHERE {here} ORDER BY INDEX_NAME, SEQ_IN_INDEX"
            ),
            t(table),
            pool,
        )
        .await?;
        let mut indexes: Vec<LiveIndex> = Vec::new();
        for (name, non_unique, col, expr, ty) in stats {
            let key = col.unwrap_or_else(|| {
                norm::mysql_unescape_catalog(expr.as_deref().unwrap_or_default())
            });
            if let Some(ix) = indexes.last_mut().filter(|ix| ix.name == name) {
                ix.columns.push(key);
                continue;
            }
            indexes.push(LiveIndex {
                primary: name == "PRIMARY",
                constraint: non_unique == 0,
                name,
                columns: vec![key],
                include: Vec::new(),
                unique: non_unique == 0,
                method: ty.to_ascii_lowercase(),
                predicate: None,
                valid: true,
            });
        }
        // MariaDB check names are per table, and only it names the table there.
        let same_table = if mariadb {
            "AND cc.TABLE_NAME = tc.TABLE_NAME"
        } else {
            ""
        };
        let checks: Vec<(String, String, i64)> = raw_query_pool(
            &format!(
                "SELECT CAST(tc.CONSTRAINT_NAME AS CHAR), CAST(cc.CHECK_CLAUSE AS CHAR), {enforced} \
                 FROM information_schema.TABLE_CONSTRAINTS tc JOIN information_schema.CHECK_CONSTRAINTS cc \
                   ON cc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND cc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME {same_table} \
                 WHERE {tc} AND tc.CONSTRAINT_TYPE = 'CHECK' ORDER BY 1",
                tc = place(at, "tc.").0
            ),
            t(table),
            pool,
        )
        .await?;
        let checks = checks
            .into_iter()
            .map(|(name, expr, enforced)| LiveCheck {
                name: Some(name),
                expr: norm::mysql_unescape_catalog(&expr),
                validated: enforced == 1,
            })
            .collect();
        type FkRow = (
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
        );
        let fk_rows: Vec<FkRow> = raw_query_pool(
            &format!(
                "SELECT CAST(k.CONSTRAINT_NAME AS CHAR), CAST(k.COLUMN_NAME AS CHAR), \
                 CAST(k.REFERENCED_TABLE_NAME AS CHAR), CAST(k.REFERENCED_COLUMN_NAME AS CHAR), \
                 CAST(r.DELETE_RULE AS CHAR), CAST(r.UPDATE_RULE AS CHAR), \
                 CAST(CASE WHEN k.REFERENCED_TABLE_SCHEMA = DATABASE() THEN NULL \
                   ELSE k.REFERENCED_TABLE_SCHEMA END AS CHAR) \
                 FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
                   ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
                   AND r.TABLE_NAME = k.TABLE_NAME \
                 WHERE {k} AND k.REFERENCED_TABLE_NAME IS NOT NULL \
                 ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
                k = place(at, "k.").0
            ),
            t(table),
            pool,
        )
        .await?;
        let mut fks: Vec<LiveFk> = Vec::new();
        for (name, col, rt, rc, on_delete, on_update, ref_schema) in fk_rows {
            if let Some(fk) = fks
                .last_mut()
                .filter(|f| f.name.as_deref() == Some(name.as_str()))
            {
                fk.columns.push(col);
                fk.ref_columns.push(rc);
                continue;
            }
            fks.push(LiveFk {
                name: Some(name),
                columns: vec![col],
                ref_table: rt,
                ref_schema,
                ref_columns: vec![rc],
                on_delete,
                on_update,
                validated: true,
            });
        }
        mark_pk(&mut columns, &indexes);
        Ok(Some(LiveTable {
            name: table.to_owned(),
            comment: Some(comment).filter(|c| !c.is_empty()),
            columns,
            indexes,
            checks,
            fks,
        }))
    }
}

mod lite {
    use super::*;

    pub(super) async fn read(pool: &Pool, table: &str) -> Result<Option<LiveTable>, CatalogError> {
        let head: Vec<(String,)> = raw_query_pool(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
            t(table),
            pool,
        )
        .await?;
        let Some((create,)) = head.into_iter().next() else {
            return Ok(None);
        };
        let parsed = parse_create_table(&create)?;
        let cols: Vec<(String, String, i64, Option<String>, i64, i64)> = raw_query_pool(
            "SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?) ORDER BY cid",
            t(table),
            pool,
        )
        .await?;
        let pk_count = cols.iter().filter(|c| c.4 > 0).count();
        let autoinc = create.to_ascii_uppercase().contains("AUTOINCREMENT");
        let columns = cols
            .into_iter()
            .map(|(name, raw_type, notnull, default, pk, hidden)| {
                let p = parsed
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&name));
                let generated = (hidden == 2 || hidden == 3).then(|| LiveGenerated {
                    expr: p.and_then(|c| c.generated.clone()).unwrap_or_default(),
                    stored: hidden == 3,
                });
                let rowid = pk == 1 && pk_count == 1 && raw_type.eq_ignore_ascii_case("INTEGER");
                LiveColumn {
                    facts: TypeFacts {
                        name: raw_type.clone(),
                        typmod: -1,
                        ..TypeFacts::default()
                    },
                    pk: u32::try_from(pk).unwrap_or(0),
                    name,
                    raw_type,
                    nullable: notnull == 0 && pk == 0,
                    default,
                    generated,
                    comment: None,
                    auto: rowid || (autoinc && pk == 1),
                }
            })
            .collect();
        let list: Vec<(String, i64, String, i64)> = raw_query_pool(
            "SELECT name, \"unique\", origin, partial FROM pragma_index_list(?) ORDER BY name",
            t(table),
            pool,
        )
        .await?;
        let mut indexes = Vec::new();
        for (name, unique, origin, _partial) in list {
            let keys: Vec<(Option<String>,)> = raw_query_pool(
                "SELECT name FROM pragma_index_xinfo(?) WHERE key = 1 ORDER BY seqno",
                t(&name),
                pool,
            )
            .await?;
            let sql: Vec<(Option<String>,)> = raw_query_pool(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?",
                t(&name),
                pool,
            )
            .await?;
            let parsed_ix = sql
                .into_iter()
                .next()
                .and_then(|(s,)| s)
                .map(|s| parse_create_index(&s))
                .transpose()?;
            let columns = match &parsed_ix {
                Some(p) => p.columns.clone(),
                None => keys.into_iter().map(|(k,)| k.unwrap_or_default()).collect(),
            };
            indexes.push(LiveIndex {
                name,
                columns,
                include: Vec::new(),
                unique: unique == 1,
                primary: origin == "pk",
                method: "btree".to_owned(),
                predicate: parsed_ix.and_then(|p| p.predicate),
                valid: true,
                constraint: origin != "c",
            });
        }
        // A UNIQUE constraint's index is `sqlite_autoindex_*`; its name lives in the DDL.
        for u in &parsed.uniques {
            if let Some(ix) = indexes.iter_mut().find(|ix| {
                ix.constraint
                    && !ix.primary
                    && ix.columns == u.1
                    && ix.name.starts_with("sqlite_autoindex_")
            }) {
                if let Some(n) = &u.0 {
                    ix.name.clone_from(n);
                }
            }
        }
        let checks = parsed
            .checks
            .iter()
            .map(|(name, expr)| LiveCheck {
                name: name.clone(),
                expr: expr.clone(),
                validated: true,
            })
            .collect();
        let fk_rows: Vec<(i64, i64, String, String, Option<String>, String, String)> = raw_query_pool(
            "SELECT id, seq, \"table\", \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list(?) \
             ORDER BY id, seq",
            t(table),
            pool,
        )
        .await?;
        let mut fks: Vec<(i64, LiveFk)> = Vec::new();
        for (id, _seq, rt, from, to, on_update, on_delete) in fk_rows {
            if let Some((_, fk)) = fks.iter_mut().find(|(i, _)| *i == id) {
                fk.columns.push(from);
                fk.ref_columns.push(to.unwrap_or_default());
                continue;
            }
            fks.push((
                id,
                LiveFk {
                    name: None,
                    columns: vec![from],
                    ref_table: rt,
                    ref_schema: None,
                    ref_columns: vec![to.unwrap_or_default()],
                    on_delete,
                    on_update,
                    validated: true,
                },
            ));
        }
        let fks = fks
            .into_iter()
            .map(|(_, mut fk)| {
                fk.name = parsed
                    .fks
                    .iter()
                    .find(|(_, cols)| *cols == fk.columns)
                    .and_then(|(n, _)| n.clone());
                fk
            })
            .collect();
        Ok(Some(LiveTable {
            name: table.to_owned(),
            comment: None,
            columns,
            indexes,
            checks,
            fks,
        }))
    }
}

/// What the SQLite catalog does not report, read back from the stored DDL.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedCreate {
    pub columns: Vec<ParsedColumn>,
    /// Table and column CHECKs, `(name, expr)`.
    pub checks: Vec<(Option<String>, String)>,
    /// `(name, local columns)`.
    pub fks: Vec<(Option<String>, Vec<String>)>,
    pub uniques: Vec<(Option<String>, Vec<String>)>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedColumn {
    pub name: String,
    pub generated: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedIndex {
    pub columns: Vec<String>,
    pub predicate: Option<String>,
}

fn ident(t: &Tok) -> Option<&str> {
    match t {
        Tok::Ident(s) => Some(s),
        _ => None,
    }
}

/// Index of the `)` matching the `(` at `open`.
fn close_of(toks: &[norm::Spanned], open: usize) -> Result<usize, CatalogError> {
    let mut depth = 0i32;
    for (k, s) in toks.iter().enumerate().skip(open) {
        match s.tok {
            Tok::LParen => depth += 1,
            Tok::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Ok(k);
                }
            }
            _ => {}
        }
    }
    Err(CatalogError::unreadable("unbalanced parens in stored DDL"))
}

/// Split `toks[from..to]` on depth-0 commas.
fn elements(toks: &[norm::Spanned], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, from);
    for k in from..to {
        match toks[k].tok {
            Tok::LParen => depth += 1,
            Tok::RParen => depth -= 1,
            Tok::Comma if depth == 0 => {
                out.push((start, k));
                start = k + 1;
            }
            _ => {}
        }
    }
    if start < to {
        out.push((start, to));
    }
    out
}

fn names_in(toks: &[norm::Spanned], open: usize, close: usize) -> Vec<String> {
    toks[open + 1..close]
        .iter()
        .filter_map(|s| ident(&s.tok).map(str::to_owned))
        .collect()
}

/// Parse SQLite's stored `CREATE TABLE` text for names and expressions
/// the PRAGMAs leave out.
///
/// # Errors
/// Text that does not tokenize or has unbalanced parens.
pub fn parse_create_table(sql: &str) -> Result<ParsedCreate, CatalogError> {
    let toks = norm::tokenize(DialectKind::Sqlite, sql)?;
    let open = toks
        .iter()
        .position(|s| s.tok == Tok::LParen)
        .ok_or_else(|| CatalogError::unreadable("no column list"))?;
    let close = close_of(&toks, open)?;
    let body = |a: usize, b: usize| sql[toks[a].end..toks[b].start].trim().to_owned();
    let mut out = ParsedCreate::default();
    for (a, b) in elements(&toks, open + 1, close) {
        let first = toks.get(a).and_then(|s| ident(&s.tok)).unwrap_or_default();
        let table_level = matches!(
            first,
            "constraint" | "check" | "unique" | "primary" | "foreign"
        );
        let mut col = (!table_level).then(|| ParsedColumn {
            name: first.to_owned(),
            generated: None,
        });
        let mut pending: Option<String> = None;
        let mut k = if table_level { a } else { a + 1 };
        while k < b {
            match ident(&toks[k].tok) {
                Some("constraint") => {
                    pending = toks
                        .get(k + 1)
                        .and_then(|s| ident(&s.tok))
                        .map(str::to_owned);
                    k += 2;
                    continue;
                }
                Some("check") if toks.get(k + 1).is_some_and(|s| s.tok == Tok::LParen) => {
                    let c = close_of(&toks, k + 1)?;
                    out.checks.push((pending.take(), body(k + 1, c)));
                    k = c + 1;
                    continue;
                }
                Some("as") if toks.get(k + 1).is_some_and(|s| s.tok == Tok::LParen) => {
                    let c = close_of(&toks, k + 1)?;
                    if let Some(col) = col.as_mut() {
                        col.generated = Some(body(k + 1, c));
                    }
                    k = c + 1;
                    continue;
                }
                Some("unique") => {
                    let cols = if toks.get(k + 1).is_some_and(|s| s.tok == Tok::LParen) {
                        let c = close_of(&toks, k + 1)?;
                        let n = names_in(&toks, k + 1, c);
                        k = c;
                        n
                    } else {
                        col.as_ref()
                            .map(|c| vec![c.name.clone()])
                            .unwrap_or_default()
                    };
                    out.uniques.push((pending.take(), cols));
                }
                Some("foreign") => {
                    // FOREIGN KEY (cols) REFERENCES ...
                    if let Some(o) = (k..b).find(|&j| toks[j].tok == Tok::LParen) {
                        let c = close_of(&toks, o)?;
                        out.fks.push((pending.take(), names_in(&toks, o, c)));
                        k = c;
                    }
                }
                Some("references") if col.is_some() => {
                    let name = col.as_ref().map(|c| c.name.clone()).unwrap_or_default();
                    out.fks.push((pending.take(), vec![name]));
                }
                Some("primary") => {
                    pending = None;
                }
                _ => {}
            }
            k += 1;
        }
        if let Some(col) = col {
            out.columns.push(col);
        }
    }
    Ok(out)
}

/// Parse SQLite's stored `CREATE INDEX` text: key texts and the predicate.
///
/// # Errors
/// Text that does not tokenize or has unbalanced parens.
pub fn parse_create_index(sql: &str) -> Result<ParsedIndex, CatalogError> {
    let toks = norm::tokenize(DialectKind::Sqlite, sql)?;
    let open = toks
        .iter()
        .position(|s| s.tok == Tok::LParen)
        .ok_or_else(|| CatalogError::unreadable("no key list"))?;
    let close = close_of(&toks, open)?;
    let columns = elements(&toks, open + 1, close)
        .into_iter()
        .map(|(a, b)| {
            if b == a + 1 {
                ident(&toks[a].tok)
                    .map_or_else(|| sql[toks[a].start..toks[a].end].to_owned(), str::to_owned)
            } else {
                sql[toks[a].start..toks[b - 1].end].to_owned()
            }
        })
        .collect();
    let predicate = toks
        .get(close + 1)
        .filter(|s| ident(&s.tok) == Some("where"))
        .map(|s| sql[s.end..].trim().to_owned());
    Ok(ParsedIndex { columns, predicate })
}

/// What an expression is, for the server round-trip.
pub(crate) enum ExprKind<'a> {
    Default { column: &'a ColumnDef },
    Check,
    Predicate { columns: &'a [String] },
    Generated { column: &'a ColumnDef },
}

/// Whether `declared` works as `c`'s DEFAULT here (2.6): a scratch temp
/// table and one default row, in a transaction rolled back on a pinned
/// connection closed afterwards. `Err` carries the server's message.
pub(crate) async fn default_runs(pool: &Pool, c: &ColumnDef, declared: &str) -> Result<(), String> {
    let d = pool.dialect();
    let name = d.quote_ident("_rgo_v2_default");
    let ty = diff::sql_type_with_dialect(&snapshot(c), d);
    let not_null = if c.nullable { "" } else { " NOT NULL" };
    let (temp, tail) = match d.kind() {
        DialectKind::Postgres => ("TEMP", " ON COMMIT DROP"),
        DialectKind::Mysql => ("TEMPORARY", ""),
        _ => ("TEMP", ""),
    };
    let create = format!(
        "CREATE {temp} TABLE {name} ({} {ty} DEFAULT {declared}{not_null}){tail}",
        d.quote_ident(&c.column)
    );
    let insert = format!("INSERT INTO {name}{}", d.default_values_clause());
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    conn.close_on_drop();
    let mut tx = conn.begin().await.map_err(|e| e.to_string())?;
    raw_execute_tx(&create, Vec::new(), &mut tx)
        .await
        .map_err(|e| e.to_string())?;
    raw_execute_tx(&insert, Vec::new(), &mut tx)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// The server's own spelling of `declared`, read back from a scratch temp
/// table on one pinned connection that is closed afterwards (MySQL temp
/// tables are session state and survive ROLLBACK). `None` on SQLite, which
/// stores the text as written.
pub(crate) async fn roundtrip(
    pool: &Pool,
    live: &LiveTable,
    kind: &ExprKind<'_>,
    declared: &str,
) -> Result<Option<String>, CatalogError> {
    use crate::sql::raw_query_tx;
    let d = pool.dialect();
    let k = d.kind();
    if !matches!(k, DialectKind::Postgres | DialectKind::Mysql) {
        return Ok(None);
    }
    let sql_type = |c: &ColumnDef| diff::sql_type_with_dialect(&snapshot(c), d);
    let name = "_rgo_v2_canon";
    let mut cols: Vec<String> = live
        .columns
        .iter()
        .filter(|c| !matches!(kind, ExprKind::Default { column } if column.column == c.name))
        .map(|c| format!("{} {}", d.quote_ident(&c.name), c.raw_type))
        .collect();
    match kind {
        ExprKind::Default { column } => cols.push(format!(
            "{} {} DEFAULT {declared}",
            d.quote_ident(&column.column),
            sql_type(column)
        )),
        ExprKind::Generated { column } => cols.push(format!(
            "{} {} GENERATED ALWAYS AS ({declared}) STORED",
            d.quote_ident("_rgo_g"),
            sql_type(column)
        )),
        ExprKind::Check => cols.push(format!(
            "CONSTRAINT {} CHECK ({declared})",
            d.quote_ident("_rgo_c")
        )),
        ExprKind::Predicate { .. } => {}
    }
    let (temp, tail) = if k == DialectKind::Postgres {
        ("TEMP", " ON COMMIT DROP")
    } else {
        ("TEMPORARY", "")
    };
    let create = format!(
        "CREATE {temp} TABLE {} ({}){tail}",
        d.quote_ident(name),
        cols.join(", ")
    );
    let mut conn = pool.acquire().await?;
    conn.close_on_drop();
    let mut tx = conn.begin().await?;
    raw_execute_tx(&create, Vec::new(), &mut tx).await?;
    let out: Option<String> = if k == DialectKind::Postgres {
        let reg = SqlValue::from(format!("pg_temp.{name}"));
        let attr = "SELECT pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d JOIN pg_attribute a \
                    ON a.attrelid = d.adrelid AND a.attnum = d.adnum \
                    WHERE d.adrelid = to_regclass($1) AND a.attname = $2";
        match kind {
            ExprKind::Default { column } => raw_query_tx::<(String,)>(
                attr,
                vec![reg, SqlValue::from(column.column.clone())],
                &mut tx,
            )
            .await?
            .pop()
            .map(|r| r.0),
            ExprKind::Generated { .. } => raw_query_tx::<(String,)>(
                attr,
                vec![reg, SqlValue::from("_rgo_g".to_owned())],
                &mut tx,
            )
            .await?
            .pop()
            .map(|r| r.0),
            ExprKind::Check => raw_query_tx::<(String,)>(
                "SELECT pg_get_expr(conbin, conrelid) FROM pg_constraint \
                 WHERE conrelid = to_regclass($1) AND conname = '_rgo_c'",
                vec![reg],
                &mut tx,
            )
            .await?
            .pop()
            .map(|r| r.0),
            ExprKind::Predicate { columns } => {
                let keys = columns
                    .iter()
                    .map(|c| d.quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                raw_execute_tx(
                    &format!(
                        "CREATE INDEX _rgo_i ON {} ({keys}) WHERE {declared}",
                        d.quote_ident(name)
                    ),
                    Vec::new(),
                    &mut tx,
                )
                .await?;
                raw_query_tx::<(String,)>("SELECT pg_get_expr(i.indpred, i.indrelid) FROM pg_index i WHERE i.indrelid = to_regclass($1)", vec![reg], &mut tx)
                .await?
                .pop()
                .map(|r| r.0)
            }
        }
    } else {
        let show: Vec<(String, String)> = raw_query_tx(
            &format!("SHOW CREATE TABLE {}", d.quote_ident(name)),
            Vec::new(),
            &mut tx,
        )
        .await?;
        let ddl = show.into_iter().next().map(|r| r.1).unwrap_or_default();
        match kind {
            ExprKind::Check => body_after(&ddl, "CONSTRAINT `_rgo_c` CHECK ("),
            ExprKind::Generated { .. } => ddl
                .find("`_rgo_g`")
                .and_then(|at| body_after(&ddl[at..], "GENERATED ALWAYS AS (")),
            // MySQL's default printer is close to its input; the pure form covers it.
            ExprKind::Default { .. } | ExprKind::Predicate { .. } => None,
        }
    };
    let _ = tx.rollback().await;
    Ok(out)
}

/// The balanced-paren body that follows `marker` (which ends in `(`).
fn body_after(s: &str, marker: &str) -> Option<String> {
    let start = s.find(marker)? + marker.len();
    let mut depth = 1i32;
    let mut in_str = false;
    let b = s.as_bytes();
    let mut i = start;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_str = false;
            }
        } else if c == b'\'' {
            in_str = true;
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(s[start..i].to_owned());
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_create_table_parser_reads_what_pragmas_drop() {
        let p = parse_create_table(
            "CREATE TABLE \"p\" (\"id\" INTEGER PRIMARY KEY, \"i\" bigint DEFAULT 0 CHECK (i > -1), \
             \"g\" bigint GENERATED ALWAYS AS (i*2) STORED, gv AS (i + (1)), \
             \"o\" bigint CONSTRAINT p_o_fk REFERENCES o(id) ON DELETE CASCADE, \
             CONSTRAINT \"p_i_pos\" CHECK (\"i\" >= 0), CONSTRAINT p_s_uq UNIQUE (i, g), \
             CONSTRAINT p_fk2 FOREIGN KEY (i, g) REFERENCES q(a, b))",
        )
        .unwrap();
        assert_eq!(
            p.checks,
            vec![
                (None, "i > -1".to_owned()),
                (Some("p_i_pos".into()), "\"i\" >= 0".into())
            ]
        );
        assert_eq!(p.columns[2].generated.as_deref(), Some("i*2"));
        assert_eq!(p.columns[3].generated.as_deref(), Some("i + (1)"));
        assert_eq!(
            p.fks,
            vec![
                (Some("p_o_fk".into()), vec!["o".into()]),
                (Some("p_fk2".into()), vec!["i".into(), "g".into()])
            ]
        );
        assert_eq!(
            p.uniques,
            vec![(Some("p_s_uq".into()), vec!["i".into(), "g".into()])]
        );
        let ix = parse_create_index(
            "CREATE UNIQUE INDEX \"x\" ON \"p\" (\"i\", lower(s)) WHERE i > 5 AND (g < 2)",
        )
        .unwrap();
        assert_eq!(ix.columns, vec!["i".to_owned(), "lower(s)".to_owned()]);
        assert_eq!(ix.predicate.as_deref(), Some("i > 5 AND (g < 2)"));
    }
}

/// Rows in `table` as the catalog estimates them (PG `reltuples`, MySQL
/// `TABLE_ROWS`, SQLite `COUNT(*)`), for row estimates and long-move
/// warnings. `None` when the catalog does not know.
///
/// # Errors
/// Driver failures.
pub(crate) async fn estimate_rows(pool: &Pool, at: &TableRef) -> Result<Option<i64>, CatalogError> {
    Ok(match pool.dialect().kind() {
        DialectKind::Postgres => {
            let rows: Vec<(Option<i64>,)> = raw_query_pool(
                "SELECT CAST(reltuples AS BIGINT) FROM pg_class WHERE oid = to_regclass($1)",
                vec![SqlValue::from(at.quoted(pool.dialect()))],
                pool,
            )
            .await?;
            rows.into_iter()
                .next()
                .and_then(|r| r.0)
                .filter(|n| *n >= 0)
        }
        DialectKind::Mysql => {
            let (here, binds) = my::place(at, "");
            let rows: Vec<(Option<i64>,)> = raw_query_pool(
                &format!(
                    "SELECT CAST(TABLE_ROWS AS SIGNED) FROM information_schema.TABLES WHERE {here}"
                ),
                binds,
                pool,
            )
            .await?;
            rows.into_iter().next().and_then(|r| r.0)
        }
        DialectKind::Sqlite => {
            // Unlike the PG and MySQL catalogs, `COUNT(*)` fails on a missing
            // table, and a preview meets tables an earlier pending file makes.
            if !table_exists(pool, at).await.map_err(ExecError::Driver)? {
                return Ok(None);
            }
            let sql = format!("SELECT COUNT(*) FROM {}", at.quoted(pool.dialect()));
            let rows: Vec<(i64,)> = raw_query_pool(&sql, Vec::new(), pool).await?;
            rows.into_iter().next().map(|r| r.0)
        }
    })
}

/// Whether a table is where `at` says.
///
/// # Errors
/// Driver failures.
pub(crate) async fn table_exists(pool: &Pool, at: &TableRef) -> Result<bool, sqlx::Error> {
    match &at.schema {
        None => crate::migrate::try_table_exists_here(pool, &at.table).await,
        Some(s) => crate::migrate::runner::try_table_exists_in(pool, s, &at.table).await,
    }
}

/// Which of `names` are taken in schema (MySQL: database) `schema`, where
/// they must be unique: PG relations (tables, indexes, sequences), MySQL
/// tables and CHECK and FK constraint names. SQLite: none.
///
/// # Errors
/// Driver failures.
pub(crate) async fn taken_in(
    pool: &Pool,
    schema: &str,
    names: &[String],
) -> Result<Vec<String>, CatalogError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let d = pool.dialect();
    let mut binds = vec![SqlValue::from(schema.to_owned())];
    let mut list = String::new();
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            list.push_str(", ");
        }
        binds.push(SqlValue::from(n.clone()));
        d.push_placeholder(&mut list, i + 2);
    }
    let sql = match d.kind() {
        // A table's row type takes its name in `pg_type` too.
        DialectKind::Postgres => format!(
            "SELECT c.relname::text FROM pg_class c WHERE c.relnamespace = {ns} \
             AND c.relname IN ({list}) \
             UNION SELECT t.typname::text FROM pg_type t \
             WHERE t.typnamespace = {ns} AND t.typname IN ({list}) ORDER BY 1",
            ns = pg::schema_oid(1)
        ),
        DialectKind::Mysql => {
            // Two IN lists: the names bind twice, in text order.
            let more: Vec<SqlValue> = binds[1..].to_vec();
            binds.push(SqlValue::from(schema.to_owned()));
            binds.extend(more);
            format!(
                "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME IN ({list}) \
                 UNION SELECT CAST(CONSTRAINT_NAME AS CHAR) FROM information_schema.TABLE_CONSTRAINTS \
                 WHERE CONSTRAINT_SCHEMA = ? AND CONSTRAINT_TYPE IN ('CHECK', 'FOREIGN KEY') \
                 AND CONSTRAINT_NAME IN ({list}) ORDER BY 1"
            )
        }
        _ => return Ok(Vec::new()),
    };
    let rows: Vec<(String,)> = raw_query_pool(&sql, binds, pool).await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// PG: the extensions installed in the database, each with its schema.
///
/// # Errors
/// Driver failures.
pub(crate) async fn extensions(pool: &Pool) -> Result<Vec<(String, String)>, CatalogError> {
    let sql = "SELECT e.extname::text, n.nspname::text FROM pg_catalog.pg_extension e \
               JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace ORDER BY 1";
    Ok(raw_query_pool(sql, Vec::new(), pool).await?)
}

/// MySQL: the triggers on `at`, which `RENAME TABLE` cannot take into
/// another database. Empty elsewhere.
///
/// # Errors
/// Driver failures.
pub(crate) async fn triggers_on(pool: &Pool, at: &TableRef) -> Result<Vec<String>, CatalogError> {
    if pool.dialect().kind() != DialectKind::Mysql {
        return Ok(Vec::new());
    }
    let (schema, mut binds) = match &at.schema {
        Some(s) => ("?", vec![SqlValue::from(s.clone())]),
        None => ("DATABASE()", Vec::new()),
    };
    binds.push(SqlValue::from(at.table.clone()));
    let sql = format!(
        "SELECT CAST(TRIGGER_NAME AS CHAR) FROM information_schema.TRIGGERS \
         WHERE EVENT_OBJECT_SCHEMA = {schema} AND EVENT_OBJECT_TABLE = ? ORDER BY 1"
    );
    let rows: Vec<(String,)> = raw_query_pool(&sql, binds, pool).await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Every trigger on `at`, by name.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn all_triggers_on(
    pool: &Pool,
    at: &TableRef,
) -> Result<Vec<String>, CatalogError> {
    let (sql, binds) = match pool.dialect().kind() {
        DialectKind::Postgres => {
            let (oid, binds) = pg::oid(at);
            let sql = format!(
                "SELECT tgname::text FROM pg_trigger \
                 WHERE tgrelid = {oid} AND NOT tgisinternal AND tgenabled <> 'D' ORDER BY 1"
            );
            (sql, binds)
        }
        DialectKind::Mysql => return triggers_on(pool, at).await,
        DialectKind::Sqlite => (
            "SELECT name FROM sqlite_master WHERE type = 'trigger' \
             AND lower(tbl_name) = lower(?) ORDER BY 1"
                .to_owned(),
            vec![SqlValue::from(at.table.clone())],
        ),
    };
    let rows: Vec<(String,)> = raw_query_pool(&sql, binds, pool).await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Whether PostgreSQL's function `name` in the current schema is one rustango
/// wrote; `None` when there is none.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn own_function(pool: &Pool, name: &str) -> Result<Option<bool>, CatalogError> {
    if pool.dialect().kind() != DialectKind::Postgres {
        return Ok(None);
    }
    let sql = "SELECT COALESCE(obj_description(oid, 'pg_proc') = $2, false) FROM pg_proc \
               WHERE proname::text = $1 AND pronamespace = current_schema()::regnamespace";
    let binds = vec![
        SqlValue::from(name.to_owned()),
        SqlValue::from(routines::OWN_FUNCTION.to_owned()),
    ];
    let rows: Vec<(bool,)> = raw_query_pool(sql, binds, pool).await?;
    Ok((!rows.is_empty()).then(|| rows.iter().all(|r| r.0)))
}

/// The arguments of each PostgreSQL function `name` that rustango wrote, and
/// whether it can be replaced by one `like` this.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn own_functions(
    pool: &Pool,
    name: &str,
    like: Option<&crate::sql::routines::Signature>,
) -> Result<Vec<(String, bool)>, CatalogError> {
    let sql = "SELECT pg_get_function_identity_arguments(oid), \
                      COALESCE(oid = to_regprocedure($3)::oid \
                          AND COALESCE(array_to_string(proargnames, ','), '') = $4 \
                          AND prorettype = to_regtype($5)::oid, false) \
               FROM pg_proc \
               WHERE proname::text = $1 AND pronamespace = current_schema()::regnamespace \
                 AND obj_description(oid, 'pg_proc') = $2";
    let (call, names, gives) = like.map_or(("", "", ""), |s| (&s.call, &s.names, s.gives));
    let own = routines::OWN_FUNCTION;
    let binds = [name, own, call, names, gives].map(|t| SqlValue::from(t.to_owned()));
    raw_query_pool(sql, binds.to_vec(), pool)
        .await
        .map_err(Into::into)
}

/// Whether the name at `at` is a view.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn is_view(pool: &Pool, at: &TableRef) -> Result<bool, CatalogError> {
    let (sql, binds) = match pool.dialect().kind() {
        DialectKind::Postgres => {
            let (oid, binds) = pg::oid_of(at, "'v'");
            let sql = format!("SELECT relname::text FROM pg_class WHERE oid = {oid}");
            (sql, binds)
        }
        DialectKind::Mysql => {
            let (schema, mut binds) = match &at.schema {
                Some(s) => ("?", vec![SqlValue::from(s.clone())]),
                None => ("DATABASE()", Vec::new()),
            };
            binds.push(SqlValue::from(at.table.clone()));
            let sql = format!(
                "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.VIEWS \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = ?"
            );
            (sql, binds)
        }
        _ => (
            "SELECT name FROM sqlite_master WHERE type = 'view' AND lower(name) = lower(?)"
                .to_owned(),
            t(&at.table),
        ),
    };
    let found: Vec<(String,)> = raw_query_pool(&sql, binds, pool).await?;
    Ok(!found.is_empty())
}

/// A foreign key whose `ON DELETE` takes or sets the child's rows. Of a key of
/// several columns, the first.
#[cfg(feature = "_dynmodels")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeleteLink {
    pub(crate) child: String,
    pub(crate) column: String,
    pub(crate) parent: String,
    pub(crate) key: String,
    /// `SET NULL` or `SET DEFAULT`, not `CASCADE`.
    pub(crate) sets: bool,
}

/// Every [`DeleteLink`] in `schema`, or in the connection's own, in one query.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn delete_links<'c, E: crate::sql::SqlExecutor<'c>>(
    exec: E,
    schema: Option<&str>,
) -> Result<Vec<DeleteLink>, ExecError> {
    let binds = schema.map(t).unwrap_or_default();
    let own = |named: &'static str, current: &'static str| match schema {
        Some(_) => named,
        None => current,
    };
    let sql = match exec.dialect().kind() {
        // A partition repeats the keys of its table.
        DialectKind::Postgres => format!(
            "SELECT c.relname::text, a.attname::text, p.relname::text, b.attname::text, \
             (k.confdeltype <> 'c')::int::int8 FROM pg_constraint k \
             JOIN pg_class c ON c.oid = k.conrelid JOIN pg_class p ON p.oid = k.confrelid \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.conkey[1] \
             JOIN pg_attribute b ON b.attrelid = p.oid AND b.attnum = k.confkey[1] \
             WHERE k.contype = 'f' AND k.confdeltype IN ('c', 'n', 'd') AND k.conparentid = 0 \
             AND c.relnamespace = {ns} AND p.relnamespace = c.relnamespace ORDER BY 1, 2",
            ns = match schema {
                Some(_) => pg::schema_oid(1),
                None => "current_schema()::regnamespace".to_owned(),
            }
        ),
        DialectKind::Mysql => format!(
            "SELECT CAST(k.TABLE_NAME AS CHAR), CAST(k.COLUMN_NAME AS CHAR), \
             CAST(k.REFERENCED_TABLE_NAME AS CHAR), CAST(k.REFERENCED_COLUMN_NAME AS CHAR), \
             CAST(CASE WHEN r.DELETE_RULE = 'CASCADE' THEN 0 ELSE 1 END AS SIGNED) \
             FROM information_schema.REFERENTIAL_CONSTRAINTS r \
             JOIN information_schema.KEY_COLUMN_USAGE k ON k.CONSTRAINT_SCHEMA = r.CONSTRAINT_SCHEMA \
             AND k.CONSTRAINT_NAME = r.CONSTRAINT_NAME AND k.TABLE_NAME = r.TABLE_NAME \
             WHERE r.CONSTRAINT_SCHEMA = {db} AND k.ORDINAL_POSITION = 1 \
             AND k.REFERENCED_TABLE_SCHEMA = k.TABLE_SCHEMA \
             AND r.DELETE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT') ORDER BY 1, 2",
            db = own("?", "DATABASE()")
        ),
        // It names a table in any case, and leaves out a key it takes as known.
        DialectKind::Sqlite => "SELECT m.name, f.\"from\", p.name, \
             COALESCE(f.\"to\", (SELECT i.name FROM pragma_table_info(p.name) i WHERE i.pk = 1)), \
             CASE f.on_delete WHEN 'CASCADE' THEN 0 ELSE 1 END \
             FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
             JOIN sqlite_master p ON p.type = 'table' AND lower(p.name) = lower(f.\"table\") \
             WHERE m.type = 'table' AND f.seq = 0 \
             AND f.on_delete IN ('CASCADE', 'SET NULL', 'SET DEFAULT') ORDER BY 1, 2"
            .to_owned(),
        #[allow(unreachable_patterns)]
        _ => return Ok(Vec::new()),
    };
    let binds = match exec.dialect().kind() {
        DialectKind::Sqlite => Vec::new(),
        _ => binds,
    };
    let rows: Vec<(String, String, String, String, i64)> =
        crate::sql::raw_query_on(&sql, binds, exec).await?;
    let link = |(child, column, parent, key, sets)| DeleteLink {
        child,
        column,
        parent,
        key,
        sets: sets != 0,
    };
    Ok(rows.into_iter().map(link).collect())
}

/// What reads or points at a table, by name.
#[cfg(feature = "_dynmodels")]
#[derive(Debug, Default)]
pub(crate) struct UsedBy {
    pub(crate) views: Vec<String>,
    /// Other tables with a foreign key to it.
    pub(crate) tables: Vec<String>,
}

/// The views and tables that use the table at `at`, in its own schema or
/// database (PG: in any schema).
///
/// # Errors
/// Driver failures.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn used_by(pool: &Pool, at: &TableRef) -> Result<UsedBy, CatalogError> {
    let names = |rows: Vec<(String,)>| rows.into_iter().map(|r| r.0).collect();
    Ok(match pool.dialect().kind() {
        DialectKind::Postgres => {
            let (oid, binds) = pg::oid(at);
            let views = format!(
                "SELECT DISTINCT v.relname::text FROM pg_depend d \
                 JOIN pg_rewrite r ON r.oid = d.objid JOIN pg_class v ON v.oid = r.ev_class \
                 WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass \
                 AND d.refobjid = {oid} AND v.oid <> d.refobjid ORDER BY 1"
            );
            let tables = format!(
                "SELECT DISTINCT c.relname::text FROM pg_constraint k \
                 JOIN pg_class c ON c.oid = k.conrelid \
                 WHERE k.contype = 'f' AND k.confrelid = {oid} AND k.conrelid <> k.confrelid ORDER BY 1"
            );
            UsedBy {
                views: names(raw_query_pool(&views, binds.clone(), pool).await?),
                tables: names(raw_query_pool(&tables, binds, pool).await?),
            }
        }
        DialectKind::Mysql => {
            let (schema, mut binds) = match &at.schema {
                Some(s) => ("?", vec![SqlValue::from(s.clone())]),
                None => ("DATABASE()", Vec::new()),
            };
            let views = format!(
                "SELECT CAST(TABLE_NAME AS CHAR), CAST(VIEW_DEFINITION AS CHAR) \
                 FROM information_schema.VIEWS WHERE TABLE_SCHEMA = {schema} ORDER BY 1"
            );
            let views: Vec<(String, Option<String>)> =
                raw_query_pool(&views, binds.clone(), pool).await?;
            // The server stores every name in a view quoted.
            let quoted = format!("`{}`", at.table.to_lowercase());
            let reads =
                |sql: Option<String>| sql.is_some_and(|sql| sql.to_lowercase().contains(&quoted));
            let tables = format!(
                "SELECT DISTINCT CAST(TABLE_NAME AS CHAR) FROM information_schema.KEY_COLUMN_USAGE \
                 WHERE REFERENCED_TABLE_SCHEMA = {schema} AND REFERENCED_TABLE_NAME = ? \
                 AND TABLE_NAME <> REFERENCED_TABLE_NAME ORDER BY 1"
            );
            binds.push(SqlValue::from(at.table.clone()));
            UsedBy {
                views: views
                    .into_iter()
                    .filter_map(|(name, sql)| reads(sql).then_some(name))
                    .collect(),
                tables: names(raw_query_pool(&tables, binds, pool).await?),
            }
        }
        DialectKind::Sqlite => {
            let views: Vec<(String, String)> = raw_query_pool(
                "SELECT name, sql FROM sqlite_master WHERE type = 'view' ORDER BY 1",
                Vec::new(),
                pool,
            )
            .await?;
            let reads = |sql: &str| match norm::tokenize(DialectKind::Sqlite, sql) {
                Ok(toks) => toks
                    .iter()
                    .filter_map(|t| ident(&t.tok))
                    .any(|n| n.eq_ignore_ascii_case(&at.table)),
                // A view it cannot read counts as one that uses the table.
                Err(_) => true,
            };
            let tables = "SELECT DISTINCT m.name FROM sqlite_master m, \
                          pragma_foreign_key_list(m.name) f WHERE m.type = 'table' \
                          AND lower(f.\"table\") = lower(?) AND lower(m.name) <> lower(f.\"table\") \
                          ORDER BY 1";
            UsedBy {
                views: views
                    .into_iter()
                    .filter_map(|(name, sql)| reads(&sql).then_some(name))
                    .collect(),
                tables: names(raw_query_pool(tables, t(&at.table), pool).await?),
            }
        }
        #[allow(unreachable_patterns)]
        other => {
            return Err(CatalogError::unreadable(format!(
                "no catalog reader for {other:?}"
            )))
        }
    })
}
