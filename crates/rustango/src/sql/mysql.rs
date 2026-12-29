//! The MySQL 8.4+ dialect: backtick-quoted identifiers, `?`
//! placeholders, `BIGINT AUTO_INCREMENT` for an `Auto<T>` PK, `1` and
//! `0` for booleans, and `GET_LOCK` for advisory locks. MySQL has no
//! `RETURNING`.
//!
//! An operator with no MySQL translation gets
//! [`SqlError::OpNotSupportedInDialect`] from the writers.

use std::borrow::Cow;

use crate::core::{
    AggregateQuery, BulkInsertQuery, BulkUpdateQuery, ConflictClause, CountQuery, DeleteQuery,
    FieldSchema, FieldType, InsertQuery, ModelSchema, SelectQuery, SqlValue, UpdateQuery,
};

use super::dialect::{datetime_bucket_mask, ListBind};
#[cfg(feature = "tenancy")]
use super::server::Login;
use super::server::{AdminRight, Collation, DatabaseName, ServerAccount};
use super::writers::{
    write_aggregate, write_bulk_insert, write_count, write_delete, write_insert,
    write_insert_select, write_select, write_update, Sql,
};
use super::{CompiledStatement, Dialect, DialectKind, SqlError, TableTarget};
use crate::core::{DateKind, WeekStart};
use crate::query::DateTimeKind;

/// The insert id a skipped `DoNothing` insert reports. No auto-increment
/// column reaches it: a signed BIGINT stops at 2^63 - 1.
const SKIPPED_INSERT_ID: u64 = u64::MAX;

/// Whether a `DoNothing` insert skipped the row. The affected count cannot
/// say: a skip reports one row too.
#[cfg(feature = "mysql")]
pub(crate) fn skipped_insert(done: &sqlx::mysql::MySqlQueryResult) -> bool {
    done.last_insert_id() == SKIPPED_INSERT_ID
}

/// The scale of a model's `DECIMAL(65, 28)` column: `rust_decimal`'s 28
/// fractional digits.
const DECIMAL_SCALE: usize = 28;

/// A decimal MySQL sent as text. It pads to the column's scale, so the 28
/// zeros of a model column (or a SUM over one) are dropped; a narrower
/// declared scale, such as `DECIMAL(10, 2)`, is kept.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) fn decimal_from_text(text: &str) -> Result<rust_decimal::Decimal, rust_decimal::Error> {
    let d: rust_decimal::Decimal = text.trim().parse()?;
    let scale = text
        .split_once('.')
        .map_or(0, |(_, frac)| frac.trim().len());
    Ok(if scale >= DECIMAL_SCALE {
        d.normalize()
    } else {
        d
    })
}

/// SQL that MySQL and MariaDB spell differently, picked by the server
/// itself: MySQL 8 runs `/*!80000 …*/`, which MariaDB skips, and MariaDB
/// runs `/*M! …*/`, which MySQL skips. Both sides bind the same
/// placeholders in the same order.
#[derive(Clone, Copy)]
pub(crate) struct ByServer<'a> {
    pub mysql: &'a str,
    pub mariadb: &'a str,
}

impl ByServer<'_> {
    pub(crate) fn write(self, sql: &mut String) {
        debug_assert!(!self.mysql.contains("*/") && !self.mariadb.contains("*/"));
        sql.push_str("/*!80000 ");
        sql.push_str(self.mysql);
        sql.push_str(" */ /*M! ");
        sql.push_str(self.mariadb);
        sql.push_str(" */");
    }
}

/// `DATA_TYPE` of `information_schema.columns` aliased `c`, with MariaDB's
/// JSON (LONGTEXT plus a `json_valid` CHECK named for the column) as `json`.
pub(crate) const DATA_TYPE: ByServer<'static> = ByServer {
    mysql: "c.DATA_TYPE",
    mariadb: "IF(EXISTS (SELECT 1 FROM information_schema.CHECK_CONSTRAINTS k \
         WHERE k.CONSTRAINT_SCHEMA = c.TABLE_SCHEMA AND k.TABLE_NAME = c.TABLE_NAME \
         AND k.CHECK_CLAUSE = CONCAT('json_valid(`', c.COLUMN_NAME, '`)')), 'json', c.DATA_TYPE)",
};

/// `sql` as one server reads it: its own `/*!80000 …*/` or `/*M! …*/`
/// text unwrapped, the other's dropped. `None` for any other comment,
/// which this cannot read.
pub(crate) fn resolve_by_server(sql: &str, mariadb: bool) -> Option<String> {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find("/*") {
        out.push_str(&rest[..at]);
        let block = &rest[at..];
        let (mine, body) = if let Some(b) = block.strip_prefix("/*!80000") {
            (!mariadb, b)
        } else if let Some(b) = block.strip_prefix("/*M!") {
            if b.starts_with(|c: char| c.is_ascii_digit()) {
                return None;
            }
            (mariadb, b)
        } else {
            return None;
        };
        let end = body.find("*/")?;
        if mine {
            out.push_str(&body[..end]);
        }
        rest = &body[end + 2..];
    }
    out.push_str(rest);
    Some(out)
}

/// The `MySQL` 8.4+ dialect. Stateless; construct with `MySql`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MySql;

/// The singleton [`MySql`] dialect, which
/// [`crate::sql::Pool::dialect`] hands back for a MySQL pool.
#[cfg(feature = "mysql")]
pub static DIALECT: &MySql = &MySql;

/// `FROM` the rows of an `information_schema` view for the bound `table` or
/// `db.table`, its only bind and the first in the statement. A join, because
/// MySQL compares the pair to a subquery only after reading every table on
/// the server.
macro_rules! named_table {
    ($alias:literal, $view:literal) => {
        named_table!($alias, $view, "")
    };
    ($alias:literal, $view:literal, $side:literal) => {
        concat!(
            "FROM (SELECT ? AS n) q JOIN information_schema.",
            $view,
            " ",
            $alias,
            " ON ",
            $alias,
            ".",
            $side,
            "TABLE_SCHEMA = IF(LOCATE('.', q.n) > 0, \
             SUBSTRING_INDEX(q.n, '.', 1), DATABASE()) AND ",
            $alias,
            ".",
            $side,
            "TABLE_NAME = SUBSTRING_INDEX(q.n, '.', -1)"
        )
    };
}

/// The columns and joins of [`Dialect::moved_foreign_keys_sql`]; its
/// `WHERE` scope goes between this and [`moved_fks_match`].
macro_rules! moved_fks_select {
    () => {
        "SELECT CAST(NULLIF(k.TABLE_SCHEMA, DATABASE()) AS CHAR), CAST(k.TABLE_NAME AS CHAR), \
         CAST(k.CONSTRAINT_NAME AS CHAR), CAST(k.COLUMN_NAME AS CHAR), \
         CAST(NULLIF(k.REFERENCED_TABLE_SCHEMA, DATABASE()) AS CHAR), \
         CAST(k.REFERENCED_TABLE_NAME AS CHAR), \
         CAST(k.REFERENCED_COLUMN_NAME AS CHAR), CAST(r.DELETE_RULE AS CHAR), \
         CAST(r.UPDATE_RULE AS CHAR), '', '', CAST(NULL AS CHAR) \
         FROM information_schema.KEY_COLUMN_USAGE k \
         JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
         ON r.CONSTRAINT_SCHEMA = k.TABLE_SCHEMA AND r.TABLE_NAME = k.TABLE_NAME \
         AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME "
    };
}

/// The bound `(table, column, schema)` match, after the scope.
macro_rules! moved_fks_match {
    () => {
        "AND EXISTS (SELECT 1 FROM information_schema.KEY_COLUMN_USAGE m \
         JOIN (SELECT IF(LOCATE('.', q.n) > 0, SUBSTRING_INDEX(q.n, '.', 1), DATABASE()) AS d, \
         SUBSTRING_INDEX(q.n, '.', -1) AS t, q.c FROM (SELECT ? AS n, ? AS c, ? AS s) q) p \
         WHERE m.TABLE_SCHEMA = k.TABLE_SCHEMA AND m.TABLE_NAME = k.TABLE_NAME \
         AND m.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
         AND ((m.TABLE_SCHEMA = p.d AND m.TABLE_NAME = p.t AND m.COLUMN_NAME = p.c) \
         OR (m.REFERENCED_TABLE_SCHEMA = p.d AND m.REFERENCED_TABLE_NAME = p.t \
         AND m.REFERENCED_COLUMN_NAME = p.c))) \
         ORDER BY k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"
    };
}

impl MySql {
    /// `user`@`host`, both identifier-quoted.
    /// `(DATABASE(), 'a', …)`: the connection's database and `siblings`,
    /// as literals, so the catalog reads only those and no bind moves.
    fn within_databases(&self, siblings: &[&str]) -> String {
        let mut out = String::from("(DATABASE()");
        for s in siblings {
            out.push_str(", ");
            out.push_str(&self.quote_literal(s));
        }
        out.push(')');
        out
    }

    #[cfg(feature = "tenancy")]
    pub(super) fn account(&self, login: &Login) -> String {
        self.grantee(&login.account())
    }

    /// `user`@`host`, both identifier-quoted; no host is `%`.
    #[cfg(feature = "tenancy")]
    pub(super) fn grantee(&self, account: &ServerAccount) -> String {
        format!(
            "{}@{}",
            self.quote_ident(&account.user),
            self.quote_ident(account.host.as_deref().unwrap_or("%"))
        )
    }
}

#[cfg(feature = "mysql")]
impl MySql {
    /// The INSERT without `RETURNING`; the id comes from the reply, so an
    /// INSERT naming no column is still a write.
    pub(crate) fn compile_insert_auto_id(
        &self,
        query: Cow<'_, InsertQuery>,
    ) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::with_capacity(self, query.values.len());
        super::writers::write_insert_rows(&mut b, query)?;
        b.finish()
    }
}

impl super::dialect::sealed::Sealed for MySql {}

impl Dialect for MySql {
    fn kind(&self) -> DialectKind {
        DialectKind::Mysql
    }

    fn binds_pg_only_values(&self) -> bool {
        false
    }

    fn list_bind(&self, first: &crate::core::SqlValue) -> Option<ListBind> {
        use crate::core::SqlValue as V;
        matches!(
            first,
            V::I16(_) | V::I32(_) | V::I64(_) | V::String(_) | V::Bool(_) | V::Uuid(_)
        )
        .then_some(ListBind::Json)
    }

    /// The optimizer reads a JSON list as a table: it cannot join it with a
    /// range on the index's next column, nor read one value in index order.
    /// 128 stays under `eq_range_index_dive_limit` (200) and, as the limit for
    /// all lists of a statement, keeps their combinations few.
    fn short_in_list(&self, len: usize, used: usize) -> Option<usize> {
        const MOST: usize = 128;
        [1, 4, 16, 64, MOST]
            .into_iter()
            .find(|n| *n >= len)
            .filter(|n| used + n <= MOST)
    }

    // Strings come back through `JSON_UNQUOTE`, which is coercible like a
    // literal: the column's own collation decides the match, as for `IN (?, ?)`.
    fn write_in_json(
        &self,
        sql: &mut String,
        placeholder: &str,
        numeric: bool,
        negated: bool,
        _lhs: Option<FieldType>,
    ) {
        sql.push_str(if negated { " NOT IN" } else { " IN" });
        sql.push_str(if numeric {
            " (SELECT rg_in.v FROM JSON_TABLE("
        } else {
            " (SELECT JSON_UNQUOTE(rg_in.v) FROM JSON_TABLE("
        });
        sql.push_str(placeholder);
        sql.push_str(if numeric {
            ", '$[*]' COLUMNS (v BIGINT PATH '$')) AS rg_in)"
        } else {
            ", '$[*]' COLUMNS (v JSON PATH '$')) AS rg_in)"
        });
    }

    fn default_values_clause(&self) -> &'static str {
        " () VALUES ()"
    }

    /// MySQL has no `NULLS FIRST` or `NULLS LAST`, so the writer
    /// sorts on `<col> IS NULL` first instead.
    fn supports_nulls_order(&self) -> bool {
        false
    }

    /// MySQL spells the random function `RAND()`.
    fn random_fn(&self) -> &'static str {
        "RAND"
    }

    fn date_bucket_sql(&self, kind: DateKind, col: &str, offset_secs: i32) -> String {
        let col = match offset_secs {
            0 => col.to_owned(),
            n => format!("({col} + INTERVAL {n} SECOND)"),
        };
        // No `DATE_FORMAT`: MariaDB takes it in no generated column. No
        // `MAKEDATE`: it reads the year 50 as 2050.
        let day = |rest: String| format!("DATE(CONCAT(LPAD(YEAR({col}), 4, '0'), {rest}))");
        match kind {
            DateKind::Year => day("'-01-01'".to_owned()),
            DateKind::Quarter => day(format!("'-', LPAD(QUARTER({col}) * 3 - 2, 2, '0'), '-01'")),
            DateKind::Month => day(format!("'-', LPAD(MONTH({col}), 2, '0'), '-01'")),
            DateKind::Week(WeekStart::Monday) => {
                format!("(DATE({col}) - INTERVAL WEEKDAY({col}) DAY)")
            }
            DateKind::Week(WeekStart::Sunday) => {
                format!("(DATE({col}) - INTERVAL (DAYOFWEEK({col}) - 1) DAY)")
            }
            DateKind::Day => format!("DATE({col})"),
        }
    }

    /// CAST back so the decoder sees a DATETIME.
    fn datetime_bucket_sql(&self, kind: DateTimeKind, col: &str, _utc: bool) -> String {
        let fmt = datetime_bucket_mask(kind, "%i", "%s");
        format!("CAST(DATE_FORMAT({col}, '{fmt}') AS DATETIME)")
    }

    /// MySQL rejects an `OFFSET` with no `LIMIT`, so pair it with
    /// the largest `u64` and the limit does nothing.
    fn offset_without_limit_clause(&self) -> Option<&'static str> {
        Some(" LIMIT 18446744073709551615")
    }

    /// A materialized derived table also lifts error 1093, so the
    /// subquery of an UPDATE/DELETE may read the target table.
    fn in_subquery_limit_needs_derived_table(&self) -> bool {
        true
    }

    fn plain_reads_see_snapshot(&self) -> bool {
        true
    }

    /// MySQL quotes with backticks, and an embedded backtick is
    /// doubled, so any name comes out valid.
    fn push_quoted_ident(&self, out: &mut String, name: &str) {
        super::dialect::push_quoted_with(out, name, '`');
    }

    /// MySQL reads `\` as an escape inside a string literal under the
    /// default `sql_mode`, so it is doubled along with `'`.
    /// On a `NO_BACKSLASH_ESCAPES` server the `\` is stored doubled.
    fn quote_literal(&self, text: &str) -> String {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
    }

    /// utf8mb4: older MariaDB defaults to latin1. Without `collation` the
    /// server picks utf8mb4's default, which ignores `collation_server`.
    fn create_database_sql(
        &self,
        db: &DatabaseName,
        collation: Option<&Collation>,
    ) -> Option<String> {
        let collate = collation.map_or_else(String::new, |c| format!(" COLLATE {}", c.as_str()));
        Some(format!(
            "CREATE DATABASE {} CHARACTER SET utf8mb4{collate}",
            self.quote_ident(db.as_str())
        ))
    }

    fn drop_database_sql(&self, db: &DatabaseName) -> Option<String> {
        Some(format!(
            "DROP DATABASE IF EXISTS {}",
            self.quote_ident(db.as_str())
        ))
    }

    fn collation_exists_sql(&self, collation: &Collation) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            "SELECT count(*) FROM information_schema.COLLATIONS WHERE COLLATION_NAME = ?"
                .to_owned(),
            [collation.as_str().to_owned()],
        ))
    }

    /// `TEMPORARY` drops only temp tables, so a real one is never hit.
    fn drop_temp_tables_sql(&self, tables: &[&str]) -> Vec<String> {
        if tables.is_empty() {
            return Vec::new();
        }
        let names: Vec<String> = tables.iter().map(|t| self.quote_ident(t)).collect();
        vec![format!(
            "DROP TEMPORARY TABLE IF EXISTS {}",
            names.join(", ")
        )]
    }

    /// `information_schema` lists no temp table, only the real ones.
    fn real_table_exists_sql(&self, table: &str) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            "SELECT count(*) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?"
                .to_owned(),
            [table.to_owned()],
        ))
    }

    fn database_exists_sql(&self, db: &DatabaseName) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            "SELECT count(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?".to_owned(),
            [db.as_str().to_owned()],
        ))
    }

    #[cfg(feature = "tenancy")]
    #[allow(private_interfaces)]
    fn logins(&self) -> Option<&dyn super::logins::LoginEmitter> {
        Some(self)
    }

    fn server_version_sql(&self) -> Option<&'static str> {
        Some("SELECT VERSION()")
    }

    /// `@@server_uuid`; MariaDB has none, so host, port and server id.
    fn database_identity_sql(&self, version: &str, db: Option<&str>) -> Option<CompiledStatement> {
        let key = if is_mariadb(version) {
            "CONCAT(@@hostname, ':', @@port, ':', @@server_id)"
        } else {
            "@@server_uuid"
        };
        let (name, params) = match db {
            Some(db) => {
                let v = db.to_owned();
                ("?", vec![v.clone(), v])
            }
            None => ("DATABASE()", Vec::new()),
        };
        Some(CompiledStatement::with_text(
            format!(
                "SELECT CAST({key} AS CHAR), \
                 CAST(IF(@@lower_case_table_names = 0, {name}, LOWER({name})) AS CHAR)"
            ),
            params,
        ))
    }

    /// Rows of (`PRIVILEGE_TYPE`, `IS_GRANTABLE`): the current account's
    /// global privileges. MariaDB has the same view.
    fn login_privileges_sql(&self) -> Option<&'static str> {
        Some(
            "SELECT PRIVILEGE_TYPE, IS_GRANTABLE FROM information_schema.USER_PRIVILEGES \
             WHERE GRANTEE = CONCAT('''', SUBSTRING_INDEX(CURRENT_USER(), '@', 1), \
             '''@''', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '''')",
        )
    }

    /// MySQL folds active roles' rights into the user's line; MariaDB
    /// lists each role, nested ones too.
    fn login_grants_sql(&self) -> Option<&'static str> {
        Some("SHOW GRANTS")
    }

    fn binlog_routine_trust_sql(&self) -> Option<&'static str> {
        Some(
            "SELECT CAST(@@GLOBAL.log_bin AS SIGNED), \
             CAST(@@GLOBAL.log_bin_trust_function_creators AS SIGNED)",
        )
    }

    /// `user@host`; the host follows the last `@`.
    fn current_account_sql(&self) -> Option<&'static str> {
        Some("SELECT CAST(CURRENT_USER() AS CHAR)")
    }

    fn grant_admin_rights_sql(
        &self,
        account: &ServerAccount,
        _database: Option<&str>,
        rights: &[AdminRight],
    ) -> Vec<String> {
        let to = format!(
            "{}@{}",
            self.quote_literal(&account.user),
            self.quote_literal(account.host.as_deref().unwrap_or("%"))
        );
        let mut privs = Vec::new();
        if rights.contains(&AdminRight::CreateDatabase) {
            privs.push("CREATE, DROP");
        }
        if rights.contains(&AdminRight::CreateLogin) {
            privs.push("CREATE USER");
        }
        let mut out = Vec::new();
        if !privs.is_empty() {
            out.push(format!("GRANT {} ON *.* TO {to}", privs.join(", ")));
        }
        // GRANT ALL ON db.* needs every database privilege grantable.
        if rights.contains(&AdminRight::Grant) {
            out.push(format!(
                "GRANT ALL PRIVILEGES ON *.* TO {to} WITH GRANT OPTION"
            ));
        }
        out
    }

    /// sqlx appends to the server's `sql_mode`, so a server-wide
    /// `NO_BACKSLASH_ESCAPES` would make [`Self::quote_literal`] wrong.
    fn admin_session_sql(&self) -> Option<&'static str> {
        Some(
            "SET SESSION sql_mode = TRIM(BOTH ',' FROM REPLACE(\
             CONCAT(',', @@SESSION.sql_mode, ','), ',NO_BACKSLASH_ESCAPES,', ','))",
        )
    }

    /// MySQL writes a column comment inline, after the rest of the
    /// column definition.
    fn write_inline_column_comment(&self, comment: &str) -> Option<String> {
        Some(format!(" COMMENT {}", self.quote_literal(comment)))
    }

    /// MariaDB refuses `NULL` / `NOT NULL` on a generated column.
    fn write_generated_column(&self, sql: &mut String, expr: &str, nullable: bool) {
        sql.push_str(" GENERATED ALWAYS AS (");
        sql.push_str(expr);
        sql.push_str(") STORED");
        if !nullable {
            sql.push(' ');
            ByServer {
                mysql: "NOT NULL",
                mariadb: "",
            }
            .write(sql);
        }
    }

    /// MySQL writes a table comment as a `COMMENT='…'` trailer after
    /// the closing paren.
    fn write_inline_table_comment(&self, comment: &str) -> Option<String> {
        Some(format!(" COMMENT={}", self.quote_literal(comment)))
    }

    fn alter_table_comment_statement(
        &self,
        table: TableTarget<'_>,
        comment: &str,
    ) -> Option<String> {
        Some(format!(
            "ALTER TABLE {}{}",
            table.quoted(self),
            self.write_inline_table_comment(comment)?
        ))
    }

    // `?` placeholders are the trait default.

    fn serial_type(&self, field_type: FieldType) -> &'static str {
        match field_type {
            FieldType::I32 => "INT AUTO_INCREMENT",
            _ => "BIGINT AUTO_INCREMENT",
        }
    }

    fn cast_aggregate_to_int(&self, expr: &str) -> String {
        // `CAST(.. AS SIGNED)` turns a sum past BIGINT into the largest one;
        // `DIV` fails, as PostgreSQL does. `ROUND` keeps the cast's rounding.
        format!("(ROUND({expr}) DIV 1)")
    }

    fn cast_aggregate_to_float(&self, expr: &str) -> String {
        // MySQL has no `DOUBLE PRECISION`; it is `DOUBLE`.
        format!("CAST({expr} AS DOUBLE)")
    }

    /// MySQL's CAST targets differ from the ANSI names: integers
    /// cast to `SIGNED`, floats to `FLOAT` or `DOUBLE`, booleans to
    /// `UNSIGNED`, strings to `CHAR`, and timestamps to `DATETIME(6)`
    /// (bare `DATETIME` / `TIME` drop the microseconds).
    ///
    /// UUID has no CAST target, so it returns `None`; cast a
    /// string-shaped value to `CHAR` yourself.
    fn cast_type(&self, ty: FieldType) -> Option<&'static str> {
        Some(match ty {
            FieldType::I16 | FieldType::I32 | FieldType::I64 => "SIGNED",
            FieldType::F32 => "FLOAT",
            FieldType::F64 => "DOUBLE",
            FieldType::Bool => "UNSIGNED",
            FieldType::String => "CHAR",
            FieldType::DateTime => "DATETIME(6)",
            FieldType::Date => "DATE",
            FieldType::Time => "TIME(6)",
            FieldType::Decimal => "DECIMAL(65, 28)",
            FieldType::Binary => "BINARY",
            FieldType::Json => "JSON",
            // UUID has no target, and the array, range and other
            // Postgres-only types have nothing to cast to.
            FieldType::Uuid
            | FieldType::Array(_)
            | FieldType::Range(_)
            | FieldType::HStore
            | FieldType::Vector(_)
            | FieldType::Geometry(_) => return None,
        })
    }

    /// InnoDB caps a key at 3072 bytes (1071); utf8mb4 counts 4 per char.
    fn index_key_size(&self, cols: &[(FieldType, Option<u32>)]) -> Option<(u32, u32)> {
        let bytes = cols
            .iter()
            .map(|(ty, len)| match (ty, len) {
                (FieldType::String, Some(n)) => n.saturating_mul(4),
                (FieldType::Uuid, _) => 36 * 4,
                (FieldType::Decimal, _) => 30,
                // LONGTEXT / LONGBLOB / JSON take no key without a prefix (ERROR 1170 / 3152).
                (FieldType::String, None) | (FieldType::Binary | FieldType::Json, _) => u32::MAX,
                // Every other key-able type here is at most 8 bytes.
                _ => 8,
            })
            .fold(0u32, u32::saturating_add);
        Some((bytes, 3072))
    }

    /// MySQL's column types differ from the Postgres ones in
    /// several ways:
    /// - no `BOOLEAN`; it is an alias for `TINYINT(1)`
    /// - no `TIMESTAMPTZ`; `DATETIME(6)` holds microseconds but no
    ///   timezone, and sqlx binds a `DateTime<Utc>` into it correctly
    /// - no `JSONB`; `JSON` validates on write and stores binary
    /// - no `UUID`; `CHAR(36)` is the usual form
    /// - `VARCHAR` needs a length, so an unbounded `String` becomes
    ///   `LONGTEXT`; `TEXT` caps at 64 KiB where PG/SQLite have no cap
    /// - no `DOUBLE PRECISION`; `DOUBLE`, and `REAL` is an alias for
    ///   `FLOAT`
    fn column_type(&self, ty: FieldType, max_length: Option<u32>) -> String {
        match ty {
            FieldType::I16 => "SMALLINT".into(),
            FieldType::I32 => "INT".into(),
            FieldType::I64 => "BIGINT".into(),
            FieldType::F32 => "FLOAT".into(),
            FieldType::F64 => "DOUBLE".into(),
            FieldType::Bool => "TINYINT(1)".into(),
            FieldType::String => match max_length {
                Some(n) => format!("VARCHAR({n})"),
                None => "LONGTEXT".into(),
            },
            FieldType::DateTime => "DATETIME(6)".into(),
            FieldType::Date => "DATE".into(),
            FieldType::Uuid => "CHAR(36)".into(),
            FieldType::Json => "JSON".into(),
            // A bare `DECIMAL` is `(10, 0)`, which has no fraction.
            // `rust_decimal` holds 29 integer and 28 fractional digits;
            // `(65, 28)` stores all of them.
            FieldType::Decimal => format!("DECIMAL(65, {DECIMAL_SCALE})"),
            // `BLOB` caps at 64 KiB, too small here; `LONGBLOB` at
            // 4 GiB.
            FieldType::Binary => "LONGBLOB".into(),
            // Microsecond precision, to match `DATETIME(6)` above.
            FieldType::Time => "TIME(6)".into(),
            // These are all Postgres-only types with no MySQL
            // equivalent, so the column is TEXT and the bind and
            // decode paths reject them.
            FieldType::Array(_) => "TEXT".into(),
            // Ditto for PG range columns.
            FieldType::Range(_) => "TEXT".into(),
            // Ditto for PG hstore columns.
            FieldType::HStore => "TEXT".into(),
            // Ditto for pgvector `vector` columns.
            FieldType::Vector(_) => "TEXT".into(),
            // Ditto for PostGIS `geometry` columns.
            FieldType::Geometry(_) => "TEXT".into(),
        }
    }

    fn decimal_type(&self, spec: crate::core::DecimalSpec) -> String {
        format!("DECIMAL({}, {})", spec.max_digits(), spec.decimal_places())
    }

    // Case-insensitive only, as PG citext. The server picks: MySQL 8 runs
    // `/*!80000`, MariaDB 10.10+ only `/*M!101000`; older ones keep the
    // charset default `general_ci`, which also ignores accents and spaces.
    fn ci_text_type(&self, max_length: Option<u32>) -> String {
        const CI: &str = "CHARACTER SET utf8mb4 /*!80000 COLLATE utf8mb4_0900_as_ci */ \
                          /*M!101000 COLLATE utf8mb4_uca1400_nopad_as_ci */";
        match max_length {
            Some(n) => format!("VARCHAR({n}) {CI}"),
            None => format!("LONGTEXT {CI}"),
        }
    }

    // Not `_bin`: MySQL flags those columns BINARY and sqlx refuses `String`.
    fn cs_text_type(&self, max_length: u32) -> String {
        format!(
            "VARCHAR({max_length}) CHARACTER SET utf8mb4 /*!80000 COLLATE utf8mb4_0900_as_cs */ \
             /*M!101000 COLLATE utf8mb4_uca1400_as_cs */"
        )
    }

    // None where `cs_text_type` gets no collation (MariaDB before 10.10),
    // or every run would restate the column.
    fn ci_columns_sql(&self, table: &str) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            concat!(
                "SELECT CAST(COLUMN_NAME AS CHAR) ",
                named_table!("c", "COLUMNS"),
                " WHERE RIGHT(COLLATION_NAME, 3) = '_ci' \
                  AND EXISTS (SELECT 1 FROM information_schema.COLLATIONS WHERE COLLATION_NAME \
                  IN ('utf8mb4_0900_as_cs', 'utf8mb4_uca1400_as_cs'))"
            )
            .to_owned(),
            [table.to_owned()],
        ))
    }

    fn own_schema_sql(&self) -> Option<&'static str> {
        Some("SELECT DATABASE()")
    }

    fn column_types_sql(&self) -> &'static str {
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            let mut sql = "SELECT CAST(c.COLUMN_NAME AS CHAR), CAST(".to_owned();
            DATA_TYPE.write(&mut sql);
            sql.push_str(
                " AS CHAR) FROM information_schema.columns c \
                 WHERE c.TABLE_SCHEMA = DATABASE() AND c.TABLE_NAME = ?",
            );
            sql
        });
        &SQL
    }

    fn index_names_sql(&self) -> &'static str {
        "SELECT DISTINCT CAST(INDEX_NAME AS CHAR) FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?"
    }

    fn ignore_foreign_keys_sql(&self) -> Option<&'static str> {
        Some("SET FOREIGN_KEY_CHECKS = 0")
    }

    fn default_schemas_sql(&self) -> Option<&'static str> {
        Some("SELECT DATABASE()")
    }

    // Columns inherit it, and a `_ci` one makes `=` and `unique` ignore
    // case and accents, unlike PG and SQLite.
    fn default_collation_sql(&self) -> Option<&'static str> {
        Some(
            "SELECT CAST(DEFAULT_COLLATION_NAME AS CHAR) FROM information_schema.SCHEMATA \
             WHERE SCHEMA_NAME = DATABASE()",
        )
    }

    /// `CURRENT_TIMESTAMP` follows the session time zone, which a URL may set.
    fn utc_now_sql(&self) -> String {
        "UTC_TIMESTAMP(6)".to_owned()
    }

    fn utc_now_plus_secs_sql(&self, secs: &str) -> String {
        format!("DATE_ADD({}, INTERVAL ({secs}) SECOND)", self.utc_now_sql())
    }

    // CONVERT_TZ returns NULL for a named zone when the server's time
    // zone tables are not loaded.
    fn named_time_zone_sql(&self) -> Option<&'static str> {
        Some("SELECT CAST(CONVERT_TZ('2000-01-01 00:00:00', '+00:00', 'UTC') AS CHAR)")
    }

    /// `ALTER COLUMN … SET DEFAULT` takes only a literal or `(expr)`;
    /// `CURRENT_TIMESTAMP(6)` and the like need `MODIFY COLUMN`.
    fn alter_default_clause(&self, default: Option<&str>, nullable: bool) -> Option<String> {
        match default {
            // `DROP DEFAULT` on a nullable column is error 1364.
            None if nullable => Some("SET DEFAULT NULL".to_owned()),
            None => Some("DROP DEFAULT".to_owned()),
            Some(text) => super::is_plain_literal(text).then(|| format!("SET DEFAULT {text}")),
        }
    }

    /// Translate Postgres-native `DEFAULT` expressions to MySQL
    /// spelling.
    ///
    /// - `now()` becomes `(UTC_TIMESTAMP(6))`, the 8.0.13+ expression form:
    ///   `CURRENT_TIMESTAMP` follows the session time zone on `DATETIME`.
    /// - `gen_random_uuid()` becomes the 8.0.13+ expression `(UUID())`, which
    ///   is a v1 (time and host based), not the v4 PG and SQLite give.
    /// - `'<lit>'::<type>` becomes `'<lit>'`.
    /// - A JSON, TEXT or BLOB column takes no literal default, only
    ///   MySQL 8.0.13+'s `DEFAULT (<expr>)` form, so those get
    ///   wrapped in parens. `max_length` is what tells an unbounded
    ///   `String`, which is LONGTEXT, from a `VARCHAR(n)`, which keeps
    ///   its literal default.
    /// - Everything else passes through.
    fn translate_default_expr(&self, expr: &str, ty: &str, max_length: Option<u32>) -> String {
        let mut out = expr.trim().to_owned();
        match out.as_str() {
            "now()" | "NOW()" | "current_timestamp" | "CURRENT_TIMESTAMP" => {
                return format!("({})", self.utc_now_sql());
            }
            e if super::dialect::is_uuid_expr(e) => return "(UUID())".to_owned(),
            _ => {
                if let Some(idx) = out.rfind("::") {
                    let suffix = &out[idx + 2..];
                    if !suffix.is_empty()
                        && suffix
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        out.truncate(idx);
                    }
                }
            }
        }
        let renders_as_lob = ty.eq_ignore_ascii_case("json")
            || ty.eq_ignore_ascii_case("binary")
            || (ty.eq_ignore_ascii_case("string") && max_length.is_none());
        if renders_as_lob {
            // Already an expression; do not wrap it twice.
            if !(out.starts_with('(') && out.ends_with(')')) {
                out = format!("({out})");
            }
        }
        out
    }

    /// MySQL takes `USING BTREE` and `USING HASH`, the latter only
    /// on the MEMORY engine. Any other method is Postgres-only, so
    /// drop the clause and let MySQL build a btree.
    fn index_method_clause(&self, method: &str) -> String {
        match method {
            "hash" => " USING HASH".to_owned(),
            // Anything else, including "btree", needs no clause:
            // MySQL's default is already a btree.
            _ => String::new(),
        }
    }

    /// MySQL has no `CREATE INDEX IF NOT EXISTS`. The migration
    /// ledger already stops a re-run, so nothing is lost.
    fn supports_create_index_if_not_exists(&self) -> bool {
        false
    }

    /// MySQL has no `CREATE INDEX … WHERE <expr>`. The migration
    /// writer drops the WHERE clause and warns, so the index is
    /// still created, just without the filter. If you need a real
    /// partial unique index, check it in the application or add a
    /// CHECK constraint over a generated column.
    fn supports_partial_index(&self) -> bool {
        false
    }

    /// InnoDB parses `SET DEFAULT` and refuses the parent delete (1451).
    fn supports_on_delete_set_default(&self) -> bool {
        false
    }

    /// MySQL spells this `DROP CHECK`, MariaDB `DROP CONSTRAINT`, and
    /// neither takes `IF EXISTS` there.
    ///
    /// **So this is not idempotent.** Dropping a constraint that is
    /// already gone is an error, where the Postgres form does
    /// nothing.
    fn drop_check_constraint_sql(&self, table: TableTarget<'_>, name: &str) -> Option<String> {
        let mut sql = format!("ALTER TABLE {} DROP ", table.quoted(self));
        ByServer {
            mysql: "CHECK",
            mariadb: "CONSTRAINT",
        }
        .write(&mut sql);
        sql.push(' ');
        sql.push_str(&self.quote_ident(name));
        Some(sql)
    }

    /// MySQL spells this `DROP FOREIGN KEY` and takes no
    /// `IF EXISTS`, so it is not idempotent either.
    fn drop_foreign_key_sql(&self, table: TableTarget<'_>, name: &str) -> Option<String> {
        Some(format!(
            "ALTER TABLE {} DROP FOREIGN KEY {}",
            table.quoted(self),
            self.quote_ident(name)
        ))
    }

    /// No deferred FKs: the hint drops checks for one statement only, so
    /// no session state leaks back into the pool (a `SET` would).
    /// `foreign_key_checks` is per session or per statement, never per transaction.
    fn defer_foreign_keys_sql(&self) -> Option<&'static str> {
        None
    }

    /// MariaDB ignores the `SET_VAR` hint and takes `SET STATEMENT` instead.
    fn clear_tables_sql(&self, tables: &[TableTarget<'_>]) -> Vec<String> {
        tables
            .iter()
            .map(|t| {
                let mut sql = String::new();
                ByServer {
                    mysql: "",
                    mariadb: "SET STATEMENT foreign_key_checks=0 FOR",
                }
                .write(&mut sql);
                sql.push_str(" DELETE /*+ SET_VAR(foreign_key_checks=0) */ FROM ");
                sql.push_str(&t.quoted(self));
                sql
            })
            .collect()
    }

    /// `db.table` for a table in another database; the catalog queries
    /// split it, and read `DATABASE()` when there is no dot.
    fn catalog_table(&self, table: TableTarget<'_>) -> String {
        match table.schema() {
            Some(s) => format!("{s}.{}", table.table()),
            None => table.table().to_owned(),
        }
    }

    /// A child in the connection's database or, with `siblings`, in one of
    /// them: a sibling's FK to a table here counts. Unpinned reads the
    /// whole server's catalog (about 60 ms with 3000 FKs), so it never is.
    fn referencing_tables_sql(&self, siblings: &[&str]) -> Option<Cow<'static, str>> {
        if siblings.is_empty() {
            return Some(Cow::Borrowed(
                "SELECT DISTINCT CAST(NULL AS CHAR), CAST(TABLE_NAME AS CHAR) \
                 FROM information_schema.KEY_COLUMN_USAGE \
                 WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_SCHEMA = DATABASE() \
                 AND REFERENCED_TABLE_NAME = ?",
            ));
        }
        let within = self.within_databases(siblings);
        Some(Cow::Owned(format!(
            concat!(
                "SELECT DISTINCT CAST(NULLIF(k.TABLE_SCHEMA, DATABASE()) AS CHAR), \
                 CAST(k.TABLE_NAME AS CHAR) ",
                named_table!("k", "KEY_COLUMN_USAGE", "REFERENCED_"),
                " WHERE k.TABLE_SCHEMA IN {}"
            ),
            within
        )))
    }

    /// `CAST AS CHAR`: information_schema columns decode as binary otherwise.
    fn foreign_key_names_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(k.CONSTRAINT_NAME AS CHAR) ",
            named_table!("k", "KEY_COLUMN_USAGE"),
            " WHERE k.COLUMN_NAME = ? \
             AND k.REFERENCED_TABLE_NAME IS NOT NULL AND NOT EXISTS (\
             SELECT 1 FROM information_schema.KEY_COLUMN_USAGE o \
             WHERE o.TABLE_SCHEMA = k.TABLE_SCHEMA AND o.TABLE_NAME = k.TABLE_NAME \
             AND o.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND o.ORDINAL_POSITION > 1)"
        ))
    }

    /// The derived table binds each parameter once, in text order. It sits
    /// inside the `EXISTS`: MariaDB 11.4 rejects an outer derived table there.
    /// The table may be `db.table`; an FK from or to another database (a
    /// sibling) is found too, and names that database.
    fn moved_foreign_keys_sql(&self, siblings: &[&str]) -> Option<Cow<'static, str>> {
        if siblings.is_empty() {
            return Some(Cow::Borrowed(concat!(
                moved_fks_select!(),
                "WHERE k.TABLE_SCHEMA = DATABASE() AND k.REFERENCED_TABLE_SCHEMA = DATABASE() ",
                moved_fks_match!()
            )));
        }
        let within = self.within_databases(siblings);
        Some(Cow::Owned(format!(
            "{}WHERE k.TABLE_SCHEMA IN {within} AND k.REFERENCED_TABLE_SCHEMA IN {within} {}",
            moved_fks_select!(),
            moved_fks_match!()
        )))
    }

    fn foreign_key_columns_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(CONSTRAINT_NAME AS CHAR), CAST(COLUMN_NAME AS CHAR), \
             CAST(REFERENCED_TABLE_NAME AS CHAR) ",
            named_table!("c", "KEY_COLUMN_USAGE"),
            " WHERE REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION"
        ))
    }

    fn sole_leading_column_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(s.COLUMN_NAME AS CHAR) ",
            named_table!("s", "STATISTICS"),
            " WHERE s.INDEX_NAME = ? \
             AND s.SEQ_IN_INDEX = 1 AND NOT EXISTS (\
             SELECT 1 FROM information_schema.STATISTICS o \
             WHERE o.TABLE_SCHEMA = s.TABLE_SCHEMA AND o.TABLE_NAME = s.TABLE_NAME \
             AND o.COLUMN_NAME = s.COLUMN_NAME AND o.SEQ_IN_INDEX = 1 \
             AND o.INDEX_NAME <> s.INDEX_NAME \
             AND o.SUB_PART IS NULL AND o.INDEX_TYPE = 'BTREE')"
        ))
    }

    /// Each FK column must sit at its position in the index, unprefixed.
    fn composite_fks_needing_index_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(k.CONSTRAINT_NAME AS CHAR) ",
            named_table!("k", "KEY_COLUMN_USAGE"),
            " WHERE k.REFERENCED_TABLE_NAME IS NOT NULL AND k.ORDINAL_POSITION = 2 \
             AND NOT EXISTS (SELECT 1 FROM information_schema.KEY_COLUMN_USAGE f \
             WHERE f.TABLE_SCHEMA = k.TABLE_SCHEMA AND f.TABLE_NAME = k.TABLE_NAME \
             AND f.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND NOT EXISTS (\
             SELECT 1 FROM information_schema.STATISTICS s \
             WHERE s.TABLE_SCHEMA = f.TABLE_SCHEMA AND s.TABLE_NAME = f.TABLE_NAME \
             AND s.INDEX_NAME = ? AND s.SEQ_IN_INDEX = f.ORDINAL_POSITION \
             AND s.COLUMN_NAME = f.COLUMN_NAME AND s.SUB_PART IS NULL)) \
             AND NOT EXISTS (SELECT 1 FROM information_schema.STATISTICS j \
             WHERE j.TABLE_SCHEMA = k.TABLE_SCHEMA AND j.TABLE_NAME = k.TABLE_NAME \
             AND j.INDEX_NAME <> ? AND j.SEQ_IN_INDEX = 1 \
             AND NOT EXISTS (SELECT 1 FROM information_schema.KEY_COLUMN_USAGE f \
             WHERE f.TABLE_SCHEMA = k.TABLE_SCHEMA AND f.TABLE_NAME = k.TABLE_NAME \
             AND f.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND NOT EXISTS (\
             SELECT 1 FROM information_schema.STATISTICS s \
             WHERE s.TABLE_SCHEMA = j.TABLE_SCHEMA AND s.TABLE_NAME = j.TABLE_NAME \
             AND s.INDEX_NAME = j.INDEX_NAME AND s.SEQ_IN_INDEX = f.ORDINAL_POSITION \
             AND s.COLUMN_NAME = f.COLUMN_NAME AND s.SUB_PART IS NULL \
             AND s.INDEX_TYPE = 'BTREE')))"
        ))
    }

    fn modifies_whole_column(&self) -> bool {
        true
    }

    fn check_blocks_column_rename(&self) -> bool {
        true
    }

    // sqlx decodes any MySQL integer as `i64`, so the junction need not widen.
    fn fk_needs_same_int_width(&self) -> bool {
        true
    }

    /// `PRIMARY` and multi-column indexes are left out.
    fn unique_index_names_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(s.INDEX_NAME AS CHAR) ",
            named_table!("s", "STATISTICS"),
            " WHERE s.COLUMN_NAME = ? \
             AND s.NON_UNIQUE = 0 AND s.INDEX_NAME <> 'PRIMARY' AND NOT EXISTS (\
             SELECT 1 FROM information_schema.STATISTICS o \
             WHERE o.TABLE_SCHEMA = s.TABLE_SCHEMA AND o.TABLE_NAME = s.TABLE_NAME \
             AND o.INDEX_NAME = s.INDEX_NAME AND o.SEQ_IN_INDEX > 1)"
        ))
    }

    fn unique_columns_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(s.COLUMN_NAME AS CHAR) ",
            named_table!("s", "STATISTICS"),
            " WHERE s.NON_UNIQUE = 0 \
             AND s.INDEX_NAME <> 'PRIMARY' AND s.COLUMN_NAME IS NOT NULL \
             AND s.SUB_PART IS NULL AND NOT EXISTS (\
             SELECT 1 FROM information_schema.STATISTICS o \
             WHERE o.TABLE_SCHEMA = s.TABLE_SCHEMA AND o.TABLE_NAME = s.TABLE_NAME \
             AND o.INDEX_NAME = s.INDEX_NAME AND o.SEQ_IN_INDEX > 1)"
        ))
    }

    fn fk_delete_actions_sql(&self) -> Option<&'static str> {
        Some(concat!(
            "SELECT CAST(k.COLUMN_NAME AS CHAR), CAST(r.DELETE_RULE AS CHAR) ",
            named_table!("k", "KEY_COLUMN_USAGE"),
            " JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
             ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
             AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.REFERENCED_TABLE_NAME IS NOT NULL AND NOT EXISTS (\
             SELECT 1 FROM information_schema.KEY_COLUMN_USAGE o \
             WHERE o.TABLE_SCHEMA = k.TABLE_SCHEMA AND o.TABLE_NAME = k.TABLE_NAME \
             AND o.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND o.ORDINAL_POSITION > 1)"
        ))
    }

    fn foreign_key_index_sql(&self) -> Option<&'static str> {
        Some(
            "SELECT CAST(s.COLUMN_NAME AS CHAR) FROM information_schema.STATISTICS s \
             WHERE s.TABLE_SCHEMA = DATABASE() AND s.TABLE_NAME = ? AND s.INDEX_NAME = ? \
             AND NOT EXISTS (SELECT 1 FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.STATISTICS f ON f.TABLE_SCHEMA = k.TABLE_SCHEMA \
             AND f.TABLE_NAME = k.TABLE_NAME AND f.INDEX_NAME = s.INDEX_NAME AND f.SEQ_IN_INDEX = 1 \
             WHERE k.TABLE_SCHEMA = s.TABLE_SCHEMA AND k.TABLE_NAME = s.TABLE_NAME \
             AND k.REFERENCED_TABLE_NAME IS NOT NULL AND k.ORDINAL_POSITION = 1 \
             AND k.COLUMN_NAME = f.COLUMN_NAME AND k.CONSTRAINT_NAME <> s.INDEX_NAME) \
             ORDER BY s.SEQ_IN_INDEX",
        )
    }

    fn drop_unique_index_sql(&self, table: TableTarget<'_>, name: &str) -> Option<String> {
        Some(format!(
            "ALTER TABLE {} DROP INDEX {}",
            table.quoted(self),
            self.quote_ident(name)
        ))
    }

    /// MySQL has no `ON CONFLICT`, so this writes
    /// `ON DUPLICATE KEY UPDATE <col> = <col>`: a no-op assignment
    /// that satisfies its need for at least one. Any of the conflict
    /// columns will do, so it uses the first.
    fn insert_on_conflict_skip(&self, conflict_cols: &[&str]) -> String {
        if conflict_cols.is_empty() {
            return String::new();
        }
        let pivot = conflict_cols[0];
        format!("ON DUPLICATE KEY UPDATE {pivot} = {pivot}")
    }

    /// MySQL's `BOOLEAN` is an alias for `TINYINT(1)`, so emit `1`
    /// and `0` to match how the value is stored.
    fn bool_literal(&self, b: bool) -> &'static str {
        if b {
            "1"
        } else {
            "0"
        }
    }

    // MySQL handles every operator in the IR, through the `write_*`
    // methods below, so the `true` default is right.

    fn write_ilike(&self, sql: &mut String, qualified_col: &str, placeholder: &str, negated: bool) {
        // MySQL has no `ILIKE`. A `_ci` collation would already make
        // `LIKE` case-insensitive, but lowercasing both sides makes
        // it so whatever the column's collation.
        sql.push_str("LOWER(");
        sql.push_str(qualified_col);
        sql.push_str(if negated {
            ") NOT LIKE LOWER("
        } else {
            ") LIKE LOWER("
        });
        sql.push_str(placeholder);
        sql.push(')');
    }

    /// MySQL's `REGEXP` is case-sensitive and has no insensitive
    /// form; the column's collation decides. As with ILIKE, the
    /// insensitive variants lowercase both sides instead.
    /// The default collation folds case and accents: compare the bytes.
    fn exact_text_eq(&self, col: &str, rhs: &str) -> String {
        format!("{col} = CAST({rhs} AS BINARY)")
    }

    /// Bytes are not in the order of the column's collation.
    fn exact_text_hides_index(&self) -> bool {
        true
    }

    /// The case flag rides in the pattern: REGEXP alone follows the column
    /// collation, and lowering the pattern turns `\D` into `\d`.
    /// ICU (MySQL) and PCRE (MariaDB) both read `(?i)` / `(?-i)`.
    fn write_regex(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        case_sensitive: bool,
        negated: bool,
    ) {
        sql.push_str(qualified_col);
        sql.push_str(if negated { " NOT REGEXP " } else { " REGEXP " });
        sql.push_str(if case_sensitive {
            "CONCAT('(?-i)', "
        } else {
            "CONCAT('(?i)', "
        });
        sql.push_str(placeholder);
        sql.push(')');
    }

    /// LIKE follows the column collation, case-insensitive by default.
    fn write_like_typed(
        &self,
        sql: &mut String,
        qualified_col: &str,
        ty: Option<FieldType>,
        placeholder: &str,
        negated: bool,
    ) {
        sql.push_str(&self.like_operand(qualified_col, ty));
        sql.push_str(if negated { " NOT LIKE " } else { " LIKE " });
        sql.push_str(placeholder);
        sql.push_str(" COLLATE utf8mb4_bin");
    }

    /// MySQL has no trigram operators; its `FULLTEXT` similarity is
    /// a different shape. Reject the query here rather than let the
    /// driver fail on it later.
    fn write_trigram_similar(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
        word: bool,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: if word {
                "trigram_word_similar (%>) — pg_trgm is Postgres-only"
            } else {
                "trigram_similar (%) — pg_trgm is Postgres-only"
            },
            dialect: "mysql",
        })
    }

    /// MySQL's full-text search is `MATCH(col) AGAINST(?)`, which
    /// means something different from the Postgres shape, so this is
    /// not translated. Write a raw predicate instead.
    fn write_search(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: "search (__search) — full-text search shape is Postgres-only; \
                 use MySQL `MATCH … AGAINST` via a raw predicate",
            dialect: "mysql",
        })
    }

    /// MySQL has no array type, so reject every array operator.
    fn write_array_op(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
        _op: &'static str,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: "array operators (@>, <@, &&) — PG ArrayField is Postgres-only; \
                 use JSON columns + JSON-shape operators on MySQL",
            dialect: "mysql",
        })
    }

    /// MySQL has no range type, so reject every range operator.
    fn write_range_op(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
        _op: &'static str,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: "range operators (@>, <@, &&, <<, >>, -|-) — PG RangeField is Postgres-only; \
                 store lo/hi as separate columns on MySQL",
            dialect: "mysql",
        })
    }

    fn write_null_safe_eq(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        distinct: bool,
    ) {
        // MySQL's `<=>` is null-safe equality, and
        // `IS DISTINCT FROM` is its negation, so wrap it in `NOT`.
        if distinct {
            sql.push_str("NOT (");
        }
        sql.push_str(qualified_col);
        sql.push_str(" <=> ");
        sql.push_str(placeholder);
        if distinct {
            sql.push(')');
        }
    }

    /// Bound as text, a JSON value never equals a JSON column. MariaDB has
    /// no JSON cast and skips `/*!80000`; its JSON is text anyway.
    fn write_json_param(&self, sql: &mut String, placeholder: &str) {
        sql.push_str("/*!80000 CAST(*/");
        sql.push_str(placeholder);
        sql.push_str("/*!80000 AS JSON)*/");
    }

    /// MariaDB's JSON is text, so `=` would compare key order and `1` vs `1.0`.
    fn write_json_eq(&self, sql: &mut String, lhs: &str, placeholder: &str, ne: bool) -> bool {
        // A comment in `lhs` would end the per-server one.
        if lhs.contains("*/") {
            return false;
        }
        let (op, want) = if ne { ("<>", 0) } else { ("=", 1) };
        // Bare in a WHERE, MariaDB 11 takes a NULL `JSON_EQUALS` as true.
        ByServer {
            mysql: &format!("{lhs} {op} CAST({placeholder} AS JSON)"),
            mariadb: &format!("JSON_EQUALS({lhs}, {placeholder}) = {want}"),
        }
        .write(sql);
        true
    }

    fn write_json_contains(
        &self,
        sql: &mut String,
        qualified_col: &str,
        value: &serde_json::Value,
        bind: &mut dyn FnMut(SqlValue) -> String,
    ) {
        // `JSON_CONTAINS(target, candidate)` is true when every
        // value in the candidate is in the target, the same as
        // Postgres' `target @> candidate`.
        sql.push_str("JSON_CONTAINS(");
        sql.push_str(qualified_col);
        sql.push_str(", ");
        sql.push_str(&bind(SqlValue::Json(value.clone())));
        sql.push(')');
    }

    fn write_json_contained_by(&self, sql: &mut String, qualified_col: &str, placeholder: &str) {
        // The same call with the arguments the other way round.
        sql.push_str("JSON_CONTAINS(");
        sql.push_str(placeholder);
        sql.push_str(", ");
        sql.push_str(qualified_col);
        sql.push(')');
    }

    fn write_json_has_key(&self, sql: &mut String, qualified_col: &str, placeholder: &str) {
        // `JSON_CONTAINS_PATH(col, 'one', '$."key"')` is MySQL's
        // top-level key check.
        write_my_json_has_keys(sql, qualified_col, &[placeholder], "one");
    }

    fn write_json_has_any_keys(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholders: &[String],
    ) {
        write_my_json_has_keys(sql, qualified_col, placeholders, "one");
    }

    fn write_json_has_all_keys(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholders: &[String],
    ) {
        write_my_json_has_keys(sql, qualified_col, placeholders, "all");
    }

    /// MySQL's `ON DUPLICATE KEY UPDATE` takes no target column
    /// list; it fires on any unique violation, so a `DoUpdate` is
    /// refused unless its target is the only unique key a row can hit:
    ///
    /// ```sql
    /// INSERT INTO `t` (a, b) VALUES (?, ?)
    /// ON DUPLICATE KEY UPDATE `a` = VALUES(`a`), `b` = VALUES(`b`)
    /// ```
    ///
    /// `DoNothing` becomes a self-assignment, which skips the
    /// duplicate. `INSERT IGNORE` would do that too, but it also hides
    /// every other error. The assignment also sets
    /// [`SKIPPED_INSERT_ID`]: sqlx sets `CLIENT_FOUND_ROWS`, so a skip
    /// reports 1 affected row, the same as an insert.
    ///
    /// On an auto-increment PK, `DoUpdate`'s first assignment also calls
    /// `LAST_INSERT_ID(pk)`, so it names the updated row, not a stale one.
    fn write_conflict_clause(
        &self,
        sql: &mut String,
        model: &ModelSchema,
        caller_set: &[&str],
        conflict: &ConflictClause,
    ) -> Result<(), SqlError> {
        match conflict {
            ConflictClause::DoNothing => {
                sql.push_str(" ON DUPLICATE KEY UPDATE ");
                write_my_skip_marker(sql, model, &SKIPPED_INSERT_ID.to_string())?;
            }
            ConflictClause::DoUpdate {
                target,
                update_columns,
            } => {
                if update_columns.is_empty() {
                    return Err(SqlError::EmptyUpdateSet);
                }
                // The clause fires on every unique key, so another key
                // that can clash would update the wrong row.
                if !my_target_is_only_unique_key(model, caller_set, target) {
                    return Err(SqlError::ConflictNotSupportedInDialect {
                        shape: "DO UPDATE on a target that is not the only unique key",
                        dialect: "mysql",
                    });
                }
                sql.push_str(" ON DUPLICATE KEY UPDATE ");
                // The id rides inside the first assignment: assigning the
                // auto-increment PK fails with 1869 in a batch.
                let mut id = model.primary_key().filter(|f| f.is_serial()).map(|pk| {
                    let mut id = String::new();
                    write_my_ident(&mut id, pk.column);
                    id
                });
                for (i, col) in update_columns.iter().enumerate() {
                    if i > 0 {
                        sql.push_str(", ");
                    }
                    let mut value = String::from("VALUES(");
                    write_my_ident(&mut value, col);
                    value.push(')');
                    write_my_ident(sql, col);
                    sql.push_str(" = ");
                    match id.take() {
                        Some(id) => write_my_set_insert_id(sql, &id, &value),
                        None => sql.push_str(&value),
                    }
                }
            }
        }
        Ok(())
    }

    // ---- advisory locks ----

    fn update_lock_suffix(&self) -> Option<&'static str> {
        Some(" FOR UPDATE")
    }

    // GET_LOCK names are server-wide: suffix the bound database so tenants don't share one.
    fn acquire_session_lock_sql(&self) -> Option<String> {
        Some(format!(
            "SELECT GET_LOCK({}, 0)",
            my_db_lock_name(self.placeholder(1), self.placeholder(2))
        ))
    }

    fn release_session_lock_sql(&self) -> Option<String> {
        Some(format!(
            "SELECT RELEASE_LOCK({})",
            my_db_lock_name(self.placeholder(1), self.placeholder(2))
        ))
    }

    // MySQL has no transaction-scoped advisory lock.

    // ---- compilation ----

    fn compile_select(&self, query: &SelectQuery) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_select(&mut b, query)?;
        b.finish()
    }

    fn compile_count(&self, query: &CountQuery) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_count(&mut b, query)?;
        b.finish()
    }

    fn compile_aggregate(&self, query: &AggregateQuery) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_aggregate(&mut b, query)?;
        b.finish()
    }

    fn compile_insert_cow(
        &self,
        query: Cow<'_, InsertQuery>,
    ) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::with_capacity(self, query.values.len());
        write_insert(&mut b, query)?;
        b.finish()
    }

    fn compile_bulk_insert_cow(
        &self,
        query: Cow<'_, BulkInsertQuery>,
    ) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::with_capacity(self, query.columns.len() * query.rows.len());
        write_bulk_insert(&mut b, query)?;
        b.finish()
    }

    fn compile_insert_select(
        &self,
        query: &crate::core::InsertSelectQuery,
    ) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_insert_select(&mut b, query)?;
        b.finish()
    }

    fn compile_update(&self, query: &UpdateQuery) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_update(&mut b, query)?;
        b.finish()
    }

    fn compile_delete(&self, query: &DeleteQuery) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_delete(&mut b, query)?;
        b.finish()
    }

    fn compile_bulk_update_cow(
        &self,
        query: Cow<'_, BulkUpdateQuery>,
    ) -> Result<CompiledStatement, SqlError> {
        // Needs MySQL 8.0.19+, for the `VALUES ROW(…)` table
        // constructor. On anything older, update row by row.
        let mut b = Sql::new(self);
        write_mysql_bulk_update(&mut b, query)?;
        b.finish()
    }
}

/// The lock session's idle limit: far above its check cadence, so a live
/// run never idles out, yet a client gone silent frees the lock in a minute.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) const LOCK_SESSION_IDLE_SQL: &str =
    "SET SESSION wait_timeout = 60, interactive_timeout = 60";

/// `1` while this session holds the lock `acquire_session_lock_sql` takes
/// for the prefix and database bound at the two `?`.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) fn session_lock_held_sql() -> String {
    format!(
        "SELECT IS_USED_LOCK({}) = CONNECTION_ID()",
        my_db_lock_name("?", "?")
    )
}

/// The server's number of the connection `pool` runs on: in a block, the
/// block's own.
///
/// # Errors
/// The driver's.
#[cfg(all(feature = "mysql", feature = "_dynmodels"))]
pub(crate) async fn connection_id(pool: &crate::sql::Pool) -> Result<u64, crate::sql::ExecError> {
    let sql = "SELECT CAST(CONNECTION_ID() AS SIGNED)";
    let rows: Vec<(i64,)> = crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
    let id = rows.first().and_then(|r| u64::try_from(r.0).ok());
    id.ok_or_else(|| sqlx::Error::RowNotFound.into())
}

/// Stop what connection `id` runs, from a new connection of the same login:
/// the pool may have none free. A failure is logged; the caller tries again.
#[cfg(all(feature = "mysql", feature = "_dynmodels"))]
pub(crate) async fn stop_statement(pool: &crate::sql::MySqlPool, id: u64) {
    use sqlx::{ConnectOptions as _, Connection as _, Executor as _};
    let options = pool.connect_options();
    let stop = async {
        let mut conn = options.connect().await?;
        let sql = sqlx::AssertSqlSafe(format!("KILL QUERY {id}"));
        conn.execute(sqlx::raw_sql(sql)).await?;
        conn.close().await
    };
    let stop = tokio::time::timeout(std::time::Duration::from_secs(5), stop).await;
    if let Ok(Err(e)) = stop {
        tracing::warn!(target: "rustango::sql", error = %e, "a slow statement is not stopped");
    }
}

/// Bound prefix + SHA1 of the bound target database, never the session's:
/// 57 chars, under MySQL's 64-char cap, and the name `SHA1(DATABASE())` gave.
fn my_db_lock_name(prefix: impl std::fmt::Display, database: impl std::fmt::Display) -> String {
    format!("CONCAT({prefix}, SHA1({database}))")
}

/// Write a backtick-quoted identifier in place, for the conflict
/// clause, which writes straight into a `String` rather than through
/// the [`Sql`] builder.
fn write_my_ident(sql: &mut String, name: &str) {
    sql.push('`');
    for ch in name.chars() {
        if ch == '`' {
            sql.push_str("``");
        } else {
            sql.push(ch);
        }
    }
    sql.push('`');
}

/// True when every unique key a new row can clash on is `target`. A key
/// with an `Auto` column the caller did not set holds a generated value,
/// so it never clashes; a caller-set one can.
fn my_target_is_only_unique_key(model: &ModelSchema, caller_set: &[&str], target: &[&str]) -> bool {
    let fits = |cols: &[&str]| {
        let generated = cols.iter().any(|c| {
            model
                .field_by_column(c)
                .is_some_and(|f| f.auto && !caller_set.contains(c))
        });
        generated || (cols.len() == target.len() && cols.iter().all(|c| target.contains(c)))
    };
    let pk: Vec<&str> = model
        .fields
        .iter()
        .filter(|f| f.primary_key)
        .map(|f| f.column)
        .collect();
    (pk.is_empty() || fits(&pk))
        && model
            .fields
            .iter()
            .filter(|f| f.unique && !f.primary_key)
            .all(|f| fits(&[f.column]))
        && model
            .indexes
            .iter()
            .filter(|i| i.unique)
            .all(|i| fits(i.columns))
}

/// `<col> = IF(LAST_INSERT_ID(<id>), <col>, <col>)`: a no-op write that
/// sets the insert id and leaves `ON UPDATE CURRENT_TIMESTAMP` alone.
/// `<col>` avoids the auto-increment column, whose assignment fails with
/// 1869 once two rows of one batch collide; a table whose other
/// columns are all generated falls back to it and can still hit 1869.
fn write_my_skip_marker(sql: &mut String, model: &ModelSchema, id: &str) -> Result<(), SqlError> {
    let plain = |f: &&FieldSchema| !f.is_serial() && f.generated_as.is_none();
    let pivot = model
        .primary_key()
        .filter(plain)
        .or_else(|| model.fields.iter().find(plain))
        .or_else(|| model.primary_key())
        .ok_or(SqlError::MissingPrimaryKey)?
        .column;
    let mut col = String::new();
    write_my_ident(&mut col, pivot);
    sql.push_str(&col);
    sql.push_str(" = ");
    write_my_set_insert_id(sql, id, &col);
    Ok(())
}

/// `IF(LAST_INSERT_ID(<id>), <value>, <value>)`: `<value>`, with the
/// session insert id set to `<id>` on the way.
fn write_my_set_insert_id(sql: &mut String, id: &str, value: &str) {
    sql.push_str("IF(LAST_INSERT_ID(");
    sql.push_str(id);
    sql.push_str("), ");
    sql.push_str(value);
    sql.push_str(", ");
    sql.push_str(value);
    sql.push(')');
}

/// Shared body of [`MySql::write_json_has_any_keys`] /
/// [`MySql::write_json_has_all_keys`]. `mode` is `"one"` for "any key
/// matches" or `"all"` for "every key matches".
fn write_my_json_has_keys<P: AsRef<str>>(
    sql: &mut String,
    qualified_col: &str,
    placeholders: &[P],
    mode: &'static str,
) {
    sql.push_str("JSON_CONTAINS_PATH(");
    sql.push_str(qualified_col);
    sql.push_str(", '");
    sql.push_str(mode);
    sql.push('\'');
    // `JSON_QUOTE` makes the bound key one literal member, as PG's `?`
    // reads it; bare, `a.b` or `*` is a path and `2fa` a syntax error.
    for p in placeholders {
        sql.push_str(", CONCAT('$.', JSON_QUOTE(");
        sql.push_str(p.as_ref());
        sql.push_str("))");
    }
    sql.push(')');
}

/// MySQL's bulk UPDATE: `UPDATE t INNER JOIN (VALUES ROW(…), …) AS
/// d(pk, c1, …) ON t.pk = d.pk SET t.c1 = d.c1`. MariaDB has no `ROW(…)`
/// and gets `(SELECT ? AS pk, … UNION ALL SELECT …) AS d` instead. It lives
/// here rather than in `writers` because the syntax is MySQL's own.
fn write_mysql_bulk_update(
    b: &mut crate::sql::writers::Sql<'_>,
    query: Cow<'_, crate::core::BulkUpdateQuery>,
) -> Result<(), SqlError> {
    let (query, pk_field, rows) = crate::sql::writers::split_bulk_update(query)?;
    let columns: Vec<String> = std::iter::once(pk_field.column)
        .chain(query.update_columns.iter().copied())
        .map(|c| b.d.quote_ident(c))
        .collect();

    b.sql.push_str("UPDATE ");
    b.write_model_target(query.model);
    b.sql.push_str(" INNER JOIN (");
    // Both spellings bind the rows in the same order.
    let (mut my, mut maria) = (String::from("VALUES "), String::new());
    for (r, row) in rows.enumerate() {
        my.push_str(if r == 0 { "ROW(" } else { ", ROW(" });
        maria.push_str(if r == 0 {
            "SELECT "
        } else {
            " UNION ALL SELECT "
        });
        for (i, val) in row.enumerate() {
            let p = b.bind_bare(val);
            let sep = if i > 0 { ", " } else { "" };
            my.push_str(sep);
            my.push_str(&p);
            maria.push_str(sep);
            maria.push_str(&p);
            if let (0, Some(c)) = (r, columns.get(i)) {
                maria.push_str(" AS ");
                maria.push_str(c);
            }
        }
        my.push(')');
    }
    my.push_str(") AS __data(");
    my.push_str(&columns.join(", "));
    my.push(')');
    maria.push_str(") AS __data");
    ByServer {
        mysql: &my,
        mariadb: &maria,
    }
    .write(&mut b.sql);
    b.sql.push_str(" ON ");
    b.write_ident(query.model.table);
    b.sql.push('.');
    b.write_ident(pk_field.column);
    b.sql.push_str(" = __data.");
    b.write_ident(pk_field.column);
    b.sql.push_str(" SET ");
    let mut first = true;
    for col in &query.update_columns {
        if !first {
            b.sql.push_str(", ");
        }
        first = false;
        b.write_ident(query.model.table);
        b.sql.push('.');
        b.write_ident(col);
        b.sql.push_str(" = __data.");
        b.write_ident(col);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::FieldType;

    /// Compared to a subquery, the pair reads every table on the server
    /// (4,600 rows against 25 on one with 4,300 tables).
    #[test]
    fn a_lookup_of_one_table_reads_only_that_table() {
        let d = MySql;
        let siblings = d.referencing_tables_sql(&["other"]).unwrap();
        let ci = d.ci_columns_sql("t").unwrap();
        for sql in [
            d.foreign_key_names_sql().unwrap(),
            d.foreign_key_columns_sql().unwrap(),
            d.sole_leading_column_sql().unwrap(),
            d.composite_fks_needing_index_sql().unwrap(),
            d.unique_index_names_sql().unwrap(),
            d.unique_columns_sql().unwrap(),
            d.fk_delete_actions_sql().unwrap(),
            siblings.as_ref(),
            ci.sql.as_str(),
        ] {
            assert!(!sql.contains("= (SELECT"), "reads the whole server: {sql}");
            assert!(sql.contains("FROM (SELECT ? AS n) q JOIN"), "{sql}");
        }
    }

    #[test]
    fn name_is_mysql() {
        assert_eq!(MySql.name(), "mysql");
    }

    /// The model column's 28 padded zeros go; a narrower column keeps its scale.
    #[test]
    fn decimal_text_drops_only_the_model_columns_padding() {
        let d = |s: &str| decimal_from_text(s).unwrap().to_string();
        assert_eq!(d("12.5000000000000000000000000000"), "12.5");
        assert_eq!(d("1499950.0000000000000000000000000000"), "1499950");
        assert_eq!(d("12.50"), "12.50");
        assert_eq!(d("7"), "7");
    }

    /// With no sibling the FK lookups stay pinned to the connection's
    /// database: unpinned they read the whole server's catalog.
    #[test]
    fn fk_lookups_stay_pinned_without_siblings() {
        assert_eq!(
            MySql.referencing_tables_sql(&[]).unwrap(),
            "SELECT DISTINCT CAST(NULL AS CHAR), CAST(TABLE_NAME AS CHAR) \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_SCHEMA = DATABASE() \
             AND REFERENCED_TABLE_NAME = ?"
        );
        let moved = MySql.moved_foreign_keys_sql(&[]).unwrap();
        assert!(
            moved.contains(
                "WHERE k.TABLE_SCHEMA = DATABASE() AND k.REFERENCED_TABLE_SCHEMA = DATABASE() \
                 AND EXISTS"
            ),
            "{moved}"
        );
        assert!(!moved.contains(" IN ("), "{moved}");
        assert!(matches!(moved, Cow::Borrowed(_)), "no allocation per step");
    }

    /// With siblings each lookup reads the own database and those only, and
    /// the bound parameters keep their place.
    #[test]
    fn fk_lookups_read_only_the_named_siblings() {
        let within = "IN (DATABASE(), 'acme_dw', 'o''x')";
        let moved = MySql.moved_foreign_keys_sql(&["acme_dw", "o'x"]).unwrap();
        assert_eq!(moved.matches(within).count(), 2, "{moved}");
        assert_eq!(moved.matches('?').count(), 3, "{moved}");
        assert!(!moved.contains("TABLE_SCHEMA = DATABASE()"), "{moved}");
        let referencing = MySql.referencing_tables_sql(&["acme_dw", "o'x"]).unwrap();
        assert!(
            referencing.contains(&format!("k.TABLE_SCHEMA {within}")),
            "{referencing}"
        );
        assert_eq!(referencing.matches('?').count(), 1, "{referencing}");
    }

    #[test]
    fn quote_literal_escapes_backslash_and_quote() {
        assert_eq!(MySql.quote_literal(r"a\'b"), r"'a\\''b'");
        assert_eq!(crate::sql::Postgres.quote_literal(r"a\'b"), r"E'a\\''b'");
        assert_eq!(crate::sql::Postgres.quote_literal("a'b"), "'a''b'");
    }

    #[test]
    fn quote_ident_uses_backticks() {
        assert_eq!(MySql.quote_ident("col"), "`col`");
        assert_eq!(MySql.quote_ident("schema.table"), "`schema.table`");
    }

    #[test]
    fn quote_ident_escapes_embedded_backticks() {
        assert_eq!(MySql.quote_ident("a`b"), "`a``b`");
    }

    #[test]
    fn placeholder_is_question_mark() {
        assert_eq!(MySql.placeholder(1), "?");
        assert_eq!(MySql.placeholder(7), "?");
    }

    #[test]
    fn serial_type_uses_auto_increment() {
        assert_eq!(MySql.serial_type(FieldType::I32), "INT AUTO_INCREMENT");
        assert_eq!(MySql.serial_type(FieldType::I64), "BIGINT AUTO_INCREMENT");
    }

    #[test]
    fn unbounded_string_is_longtext() {
        // TEXT caps at 64 KiB; PG and SQLite text has no cap.
        assert_eq!(MySql.column_type(FieldType::String, None), "LONGTEXT");
        assert_eq!(
            MySql.column_type(FieldType::String, Some(64)),
            "VARCHAR(64)"
        );
        assert_eq!(
            MySql.ci_text_type(None),
            "LONGTEXT CHARACTER SET utf8mb4 /*!80000 COLLATE utf8mb4_0900_as_ci */ \
             /*M!101000 COLLATE utf8mb4_uca1400_nopad_as_ci */"
        );
    }

    /// MariaDB refuses `NOT NULL` on a generated column; MySQL keeps it.
    #[test]
    fn generated_not_null_is_mysql_only() {
        let mut sql = String::new();
        MySql.write_generated_column(&mut sql, "a + 1", false);
        assert_eq!(
            sql,
            " GENERATED ALWAYS AS (a + 1) STORED /*!80000 NOT NULL */ /*M!  */"
        );
        let mut sql = String::new();
        MySql.write_generated_column(&mut sql, "a + 1", true);
        assert_eq!(sql, " GENERATED ALWAYS AS (a + 1) STORED");
    }

    /// MariaDB has no `SET_VAR` hint, so it takes `SET STATEMENT … FOR`.
    #[test]
    fn clear_tables_drops_fk_checks_on_both_servers() {
        assert_eq!(
            MySql.clear_tables_sql(&[TableTarget::bare("t")]),
            [
                "/*!80000  */ /*M! SET STATEMENT foreign_key_checks=0 FOR */ \
              DELETE /*+ SET_VAR(foreign_key_checks=0) */ FROM `t`"
            ]
        );
    }

    /// Each server's view of per-server comments; other comments are unread.
    #[test]
    fn resolve_by_server_reads_each_servers_text() {
        let json = "f(/*!80000 CAST(*/?/*!80000 AS JSON)*/)";
        assert_eq!(
            resolve_by_server(json, false).as_deref(),
            Some("f( CAST(? AS JSON))")
        );
        assert_eq!(resolve_by_server(json, true).as_deref(), Some("f(?)"));
        let both = "a /*!80000 b */ /*M! c */ d";
        assert_eq!(resolve_by_server(both, true).as_deref(), Some("a   c  d"));
        assert_eq!(resolve_by_server("x /*+ hint */", false), None);
        assert_eq!(resolve_by_server("x /*M!101000 y */", true), None);
        assert_eq!(resolve_by_server("plain", true).as_deref(), Some("plain"));
    }

    #[test]
    fn bool_literal_uses_one_zero() {
        assert_eq!(MySql.bool_literal(true), "1");
        assert_eq!(MySql.bool_literal(false), "0");
    }

    #[test]
    fn null_cast_returns_none() {
        // MySQL doesn't need NULL casts — sqlx binds the right type.
        assert!(MySql.null_cast(FieldType::I32).is_none());
        assert!(MySql.null_cast(FieldType::String).is_none());
    }

    #[test]
    fn does_not_support_returning() {
        assert!(!MySql.supports_returning());
    }

    #[test]
    fn does_not_support_concurrent_index() {
        assert!(!MySql.supports_concurrent_index());
    }

    #[test]
    fn default_on_lob_columns_uses_expression_form() {
        // MySQL rejects a literal `DEFAULT` on JSON, TEXT, BLOB and
        // GEOMETRY columns, but accepts the `DEFAULT (<expr>)` form,
        // so those types must be wrapped. An unbounded `String` is
        // one of them, since it renders as LONGTEXT.
        assert_eq!(
            MySql.translate_default_expr("'{}'", "string", None),
            "('{}')"
        );
        assert_eq!(MySql.translate_default_expr("'{}'", "json", None), "('{}')");
        assert_eq!(MySql.translate_default_expr("''", "binary", None), "('')");
        // A bounded String is a VARCHAR(n), which takes a literal
        // default, so it must not be wrapped.
        assert_eq!(
            MySql.translate_default_expr("''", "string", Some(500)),
            "''"
        );
        // Non-LOB scalars are never wrapped.
        assert_eq!(MySql.translate_default_expr("0", "i64", None), "0");
        // now() is UTC whatever the session zone, in the expression form.
        assert_eq!(
            MySql.translate_default_expr("now()", "datetime", None),
            "(UTC_TIMESTAMP(6))"
        );
        assert_eq!(
            MySql.timestamp_now_column(),
            "DATETIME(6) NOT NULL DEFAULT (UTC_TIMESTAMP(6))"
        );
    }

    #[test]
    fn supports_op_accepts_every_operator_after_batch4() {
        // ILIKE, IS DISTINCT FROM and the JSONB operators all
        // translate, so `supports_op` is true for every one.
        use crate::core::Op;
        for op in [
            Op::Eq,
            Op::Ne,
            Op::Lt,
            Op::Lte,
            Op::Gt,
            Op::Gte,
            Op::In,
            Op::NotIn,
            Op::Like,
            Op::NotLike,
            Op::ILike,
            Op::NotILike,
            Op::Between,
            Op::IsNull,
            Op::IsDistinctFrom,
            Op::IsNotDistinctFrom,
            Op::JsonContains,
            Op::JsonContainedBy,
            Op::JsonHasKey,
            Op::JsonHasAnyKey,
            Op::JsonHasAllKeys,
        ] {
            assert!(MySql.supports_op(op), "expected {op:?} to be supported");
        }
    }

    #[test]
    fn session_lock_uses_get_lock() {
        let acq = MySql.acquire_session_lock_sql().unwrap();
        assert!(acq.contains("GET_LOCK"));
        // The name is the bound prefix plus SHA1 of the bound database, in that order.
        assert_eq!(acq, "SELECT GET_LOCK(CONCAT(?, SHA1(?)), 0)");
        assert_eq!(
            MySql.release_session_lock_sql().unwrap(),
            "SELECT RELEASE_LOCK(CONCAT(?, SHA1(?)))"
        );
        assert_eq!(my_db_lock_name("?", "?"), "CONCAT(?, SHA1(?))");
        // Prefix and target database are both bound; the session's database is never read.
        assert_eq!(acq.matches('?').count(), 2, "{acq}");
        assert!(!acq.contains("DATABASE()"), "{acq}");
        let rel = MySql.release_session_lock_sql().unwrap();
        assert!(rel.contains("RELEASE_LOCK"));
        assert_eq!(rel.matches('?').count(), 2, "{rel}");
        assert!(!rel.contains("DATABASE()"), "{rel}");
        let held = session_lock_held_sql();
        assert_eq!(held.matches('?').count(), 2, "{held}");
        assert!(!held.contains("DATABASE()"), "{held}");
    }

    #[test]
    fn xact_lock_is_none() {
        assert!(MySql.acquire_xact_lock_sql().is_none());
    }

    #[test]
    fn conflict_do_nothing_assigns_the_pk_and_marks_the_skip() {
        let model = with_pk(
            empty_model_with("t", &[("code", FieldType::String), ("n", FieldType::I64)]),
            "code",
            false,
        );
        let mut sql = String::new();
        MySql
            .write_conflict_clause(&mut sql, model, &[], &ConflictClause::DoNothing)
            .unwrap();
        assert_eq!(
            sql,
            " ON DUPLICATE KEY UPDATE `code` = IF(LAST_INSERT_ID(18446744073709551615), `code`, `code`)"
        );
    }

    #[test]
    fn conflict_do_update_on_auto_pk_reports_the_updated_id() {
        let model = with_pk(
            empty_model_with("t", &[("id", FieldType::I64), ("a", FieldType::String)]),
            "id",
            true,
        );
        let mut sql = String::new();
        MySql
            .write_conflict_clause(
                &mut sql,
                model,
                &[],
                &ConflictClause::DoUpdate {
                    target: vec![],
                    update_columns: vec!["a"],
                },
            )
            .unwrap();
        assert_eq!(
            sql,
            " ON DUPLICATE KEY UPDATE `a` = IF(LAST_INSERT_ID(`id`), VALUES(`a`), VALUES(`a`))"
        );
    }

    /// Assigning the auto-increment PK fails with 1869 in a batch.
    #[test]
    fn conflict_do_nothing_on_auto_pk_assigns_another_column() {
        let model = with_pk(
            empty_model_with("t", &[("id", FieldType::I64), ("code", FieldType::String)]),
            "id",
            true,
        );
        let mut sql = String::new();
        MySql
            .write_conflict_clause(&mut sql, model, &[], &ConflictClause::DoNothing)
            .unwrap();
        assert_eq!(
            sql,
            " ON DUPLICATE KEY UPDATE `code` = IF(LAST_INSERT_ID(18446744073709551615), `code`, `code`)"
        );
    }

    /// Rounded up to whole seconds. MySQL refuses the row lock setting as a hint.
    #[test]
    fn a_lock_wait_limit_is_the_statements_own() {
        use crate::core::{Assignment, InsertQuery, SqlValue, UpdateQuery, WhereExpr};
        static T: crate::core::ModelSchema = {
            const ID: crate::core::FieldSchema =
                crate::core::FieldSchema::new("id", "id", FieldType::I64);
            let mut t = crate::core::ModelSchema::new("T", "t");
            t.fields = &[ID];
            t
        };
        let lead = "/*!80000  */ /*M! SET STATEMENT lock_wait_timeout=2, \
                    innodb_lock_wait_timeout=2 FOR */ ";
        let hint = " /*+ SET_VAR(lock_wait_timeout = 2) */ ";
        let limit = std::time::Duration::from_millis(1_001);
        let insert = InsertQuery::new(&T, vec!["id"], vec![SqlValue::I64(1)]);
        let sql = MySql.compile_insert(&insert.clone().table_lock_wait(limit));
        assert_eq!(
            sql.unwrap().sql,
            format!("{lead}INSERT{hint}INTO `t` (`id`) VALUES (?)")
        );
        assert!(!MySql.compile_insert(&insert).unwrap().sql.contains("/*"));
        let set = vec![Assignment::new("id", SqlValue::I64(2))];
        let update = UpdateQuery::new(&T, set, WhereExpr::And(vec![])).table_lock_wait(limit);
        let sql = MySql.compile_update(&update).unwrap().sql;
        assert_eq!(sql, format!("{lead}UPDATE{hint}`t` SET `id` = ?"));
    }

    #[test]
    fn conflict_do_update_with_empty_target_translates() {
        let model = empty_model_with("t", &[("a", FieldType::String), ("b", FieldType::String)]);
        let mut sql = String::new();
        MySql
            .write_conflict_clause(
                &mut sql,
                model,
                &[],
                &ConflictClause::DoUpdate {
                    target: vec![],
                    update_columns: vec!["a", "b"],
                },
            )
            .unwrap();
        assert_eq!(
            sql,
            " ON DUPLICATE KEY UPDATE `a` = VALUES(`a`), `b` = VALUES(`b`)"
        );
    }

    #[test]
    fn conflict_do_update_with_target_silently_ignores_target() {
        // No other unique key can clash, so the target needs no clause.
        let model = empty_model_with("t", &[("id", FieldType::I64), ("a", FieldType::String)]);
        let mut sql = String::new();
        MySql
            .write_conflict_clause(
                &mut sql,
                model,
                &[],
                &ConflictClause::DoUpdate {
                    target: vec!["id"],
                    update_columns: vec!["a"],
                },
            )
            .expect("no other unique key, so the target is accepted");
        assert_eq!(sql, " ON DUPLICATE KEY UPDATE `a` = VALUES(`a`)");
    }

    /// A bound `Auto` PK can clash like any key.
    #[test]
    fn conflict_do_update_refuses_a_bound_auto_pk() {
        use crate::core::{InsertQuery, SqlValue};
        let base = with_pk(
            empty_model_with(
                "acct",
                &[("id", FieldType::I64), ("email", FieldType::String)],
            ),
            "id",
            true,
        );
        let fields: Vec<crate::core::FieldSchema> = base
            .fields
            .iter()
            .map(|f| crate::core::FieldSchema {
                unique: f.column == "email",
                ..*f
            })
            .collect();
        let model: &'static crate::core::ModelSchema =
            Box::leak(Box::new(crate::core::ModelSchema {
                fields: Box::leak(fields.into_boxed_slice()),
                ..*base
            }));
        let upsert = |columns: Vec<&'static str>, values| {
            InsertQuery::new(model, columns, values).on_conflict(ConflictClause::DoUpdate {
                target: vec!["email"],
                update_columns: vec!["email"],
            })
        };
        let email = || SqlValue::String("a@x".into());
        MySql
            .compile_insert(&upsert(vec!["email"], vec![email()]))
            .expect("an omitted Auto PK is generated, so it never clashes");
        let bound = MySql.compile_insert(&upsert(
            vec!["id", "email"],
            vec![SqlValue::I64(5), email()],
        ));
        assert!(
            matches!(bound, Err(SqlError::ConflictNotSupportedInDialect { .. })),
            "{bound:?}"
        );
    }

    /// A bound uuid PK clashes unless the writer marks it generated.
    #[test]
    fn conflict_do_update_trusts_only_a_generated_uuid_pk() {
        use crate::core::{InsertQuery, SqlValue};
        let base = with_pk(
            empty_model_with(
                "item",
                &[("id", FieldType::Uuid), ("name", FieldType::String)],
            ),
            "id",
            true,
        );
        let fields: Vec<crate::core::FieldSchema> = base
            .fields
            .iter()
            .map(|f| crate::core::FieldSchema {
                unique: f.column == "name",
                ..*f
            })
            .collect();
        let model: &'static crate::core::ModelSchema =
            Box::leak(Box::new(crate::core::ModelSchema {
                fields: Box::leak(fields.into_boxed_slice()),
                ..*base
            }));
        let q = InsertQuery::new(
            model,
            vec!["id", "name"],
            vec![
                SqlValue::Uuid(uuid::Uuid::nil()),
                SqlValue::String("a".into()),
            ],
        )
        .on_conflict(ConflictClause::DoUpdate {
            target: vec!["name"],
            update_columns: vec!["name"],
        });
        let set = MySql.compile_insert(&q);
        assert!(
            matches!(set, Err(SqlError::ConflictNotSupportedInDialect { .. })),
            "{set:?}"
        );
        MySql
            .compile_insert(&q.generated(vec!["id"]))
            .expect("a generated uuid PK never clashes");
    }

    #[test]
    fn ilike_translates_to_lower_like_lower() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("users", &[("name", FieldType::String)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "name",
                op: Op::ILike,
                value: SqlValue::String("%Alice%".into()),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert_eq!(
            stmt.sql,
            "SELECT `name` FROM `users` WHERE LOWER(`name`) LIKE LOWER(?)"
        );
        assert_eq!(stmt.params().len(), 1);
    }

    #[test]
    fn not_ilike_translates_to_not_like() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("users", &[("name", FieldType::String)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "name",
                op: Op::NotILike,
                value: SqlValue::String("%bot%".into()),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert!(stmt.sql.contains("LOWER(`name`) NOT LIKE LOWER(?)"));
    }

    #[test]
    fn is_distinct_from_translates_to_not_null_safe_eq() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("users", &[("email", FieldType::String)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "email",
                op: Op::IsDistinctFrom,
                value: SqlValue::String("a@b".into()),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert!(stmt.sql.contains("NOT (`email` <=> ?)"));
    }

    #[test]
    fn is_not_distinct_from_translates_to_null_safe_eq() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("users", &[("email", FieldType::String)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "email",
                op: Op::IsNotDistinctFrom,
                value: SqlValue::Null,
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        // No outer NOT; bare null-safe equality.
        assert!(stmt.sql.contains("`email` <=> ?"));
        assert!(!stmt.sql.contains("NOT"));
    }

    #[test]
    fn json_contains_translates_to_json_contains_function() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("posts", &[("meta", FieldType::Json)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "meta",
                op: Op::JsonContains,
                value: SqlValue::Json(serde_json::json!({"k": "v"})),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert!(stmt.sql.contains("JSON_CONTAINS(`meta`, ?)"));
        assert!(!stmt.sql.contains("@>"));
    }

    #[test]
    fn json_contained_by_swaps_argument_order() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("posts", &[("meta", FieldType::Json)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "meta",
                op: Op::JsonContainedBy,
                value: SqlValue::Json(serde_json::json!({"k": "v"})),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        // Argument order is swapped vs JSON_CONTAINS — value first.
        assert!(stmt.sql.contains("JSON_CONTAINS(?, `meta`)"));
    }

    #[test]
    fn json_has_key_translates_to_contains_path_with_concat() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("posts", &[("meta", FieldType::Json)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "meta",
                op: Op::JsonHasKey,
                value: SqlValue::String("title".into()),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert!(stmt
            .sql
            .contains("JSON_CONTAINS_PATH(`meta`, 'one', CONCAT('$.', JSON_QUOTE(?)))"));
    }

    #[test]
    fn json_has_any_keys_translates_to_contains_path_one() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("posts", &[("meta", FieldType::Json)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "meta",
                op: Op::JsonHasAnyKey,
                value: SqlValue::List(vec![
                    SqlValue::String("title".into()),
                    SqlValue::String("body".into()),
                ]),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert!(stmt
            .sql
            .contains("JSON_CONTAINS_PATH(`meta`, 'one', CONCAT('$.', JSON_QUOTE(?)), CONCAT('$.', JSON_QUOTE(?)))"));
        assert_eq!(stmt.params().len(), 2);
    }

    #[test]
    fn json_has_all_keys_uses_all_mode() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with("posts", &[("meta", FieldType::Json)]);
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "meta",
                op: Op::JsonHasAllKeys,
                value: SqlValue::List(vec![
                    SqlValue::String("a".into()),
                    SqlValue::String("b".into()),
                ]),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert!(stmt
            .sql
            .contains("JSON_CONTAINS_PATH(`meta`, 'all', CONCAT('$.', JSON_QUOTE(?)), CONCAT('$.', JSON_QUOTE(?)))"));
    }

    #[test]
    fn bulk_update_translates_to_inner_join_values_row() {
        use crate::core::{BulkUpdateQuery, SqlValue};
        let model = empty_model_with(
            "users",
            &[("id", FieldType::I64), ("name", FieldType::String)],
        );
        // Mark the id field as the PK so primary_key() resolves.
        let pk_model = with_pk(model, "id", false);
        let q = BulkUpdateQuery {
            model: pk_model,
            update_columns: vec!["name"],
            rows: vec![
                vec![SqlValue::I64(1), SqlValue::String("Alice".into())],
                vec![SqlValue::I64(2), SqlValue::String("Bob".into())],
            ],
        };
        let stmt = MySql.compile_bulk_update(&q).unwrap();
        // Spot-check the key shape: VALUES ROW(?, ?) plus the JOIN
        // on the PK plus the SET on the qualified target column.
        assert!(stmt
            .sql
            .starts_with("UPDATE `users` INNER JOIN (/*!80000 VALUES "));
        assert!(stmt.sql.contains("ROW(?, ?), ROW(?, ?)"));
        assert!(stmt
            .sql
            .contains("/*M! SELECT ? AS `id`, ? AS `name` UNION ALL SELECT ?, ?) AS __data */"));
        assert!(stmt.sql.contains(") AS __data(`id`, `name`)"));
        assert!(stmt.sql.contains("ON `users`.`id` = __data.`id`"));
        assert!(stmt.sql.contains("SET `users`.`name` = __data.`name`"));
        assert_eq!(stmt.params().len(), 4);
    }

    /// Copy `model` with `pk_col` marked as the primary key, `auto`
    /// making it auto-increment.
    fn with_pk(
        model: &'static crate::core::ModelSchema,
        pk_col: &'static str,
        auto: bool,
    ) -> &'static crate::core::ModelSchema {
        let new_fields: Vec<crate::core::FieldSchema> = model
            .fields
            .iter()
            .map(|f| {
                let mut f = *f;
                if f.column == pk_col {
                    f.primary_key = true;
                    f.auto = auto;
                }
                f
            })
            .collect();
        let leaked: &'static [crate::core::FieldSchema] = Box::leak(new_fields.into_boxed_slice());
        Box::leak(Box::new(crate::core::ModelSchema {
            fields: leaked,
            ..*model
        }))
    }

    // Hand-built IR, to confirm the writers and this dialect
    // produce backticks and `?` placeholders, with no `RETURNING`
    // and no NULL casts.

    #[test]
    fn select_emits_backticks_and_question_marks() {
        use crate::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
        let model = empty_model_with(
            "users",
            &[("id", FieldType::I64), ("name", FieldType::String)],
        );
        let q = SelectQuery {
            model,
            joins: vec![],
            subquery_joins: vec![],
            where_clause: WhereExpr::Predicate(Filter {
                column: "name",
                op: Op::Eq,
                value: SqlValue::String("alice".into()),
            }),
            search: None,
            order_by: vec![],
            limit: None,
            offset: None,
            lock_mode: None,
            compound: vec![],
            projection: None,
            distinct: None,
            compound_order_by: vec![],
            compound_limit: None,
            compound_offset: None,
            select_related: vec![],
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        };
        let stmt = MySql.compile_select(&q).unwrap();
        assert_eq!(
            stmt.sql,
            "SELECT `id`, `name` FROM `users` WHERE `name` = ?"
        );
        assert_eq!(stmt.params().len(), 1);
    }

    #[test]
    fn insert_with_returning_errors() {
        // MySQL has no RETURNING, so the writer errors rather than
        // emit SQL the parser would reject.
        use crate::core::{InsertQuery, SqlValue};
        let model = empty_model_with(
            "users",
            &[("id", FieldType::I64), ("name", FieldType::String)],
        );
        let q = InsertQuery {
            model,
            columns: vec!["name"],
            values: vec![SqlValue::String("alice".into())],
            returning: vec!["id"],
            on_conflict: None,
            generated: vec![],
            table_lock_wait: None,
        };
        let err = MySql.compile_insert(&q).unwrap_err();
        assert!(matches!(
            err,
            SqlError::FeatureNotSupportedInDialect {
                feature: "RETURNING",
                dialect: "mysql"
            }
        ));
    }

    fn empty_model_with(
        table: &'static str,
        fields: &[(&'static str, FieldType)],
    ) -> &'static crate::core::ModelSchema {
        // Build a minimal ModelSchema for tests. Fields are leaked
        // for `'static` lifetime — fine in test code.
        let field_vec: Vec<crate::core::FieldSchema> = fields
            .iter()
            .map(|(col, ty)| crate::core::FieldSchema {
                name: col,
                column: col,
                ty: *ty,
                nullable: false,
                primary_key: false,
                relation: None,
                max_length: None,
                min: None,
                max: None,
                default: None,
                auto: false,
                auto_now: false,
                unique: false,
                generated_as: None,
                help_text: None,
                choices: None,
                db_comment: None,
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            })
            .collect();
        let leaked: &'static [crate::core::FieldSchema] = Box::leak(field_vec.into_boxed_slice());
        Box::leak(Box::new(crate::core::ModelSchema {
            name: table,
            table,
            table_schema: None,
            shape: None,
            fields: leaked,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            // Every introspected schema is tenant-scoped.
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }))
    }
}

/// Whether `SELECT VERSION()` = `version` names a MariaDB server (old
/// ones report `5.5.5-10.x.y-MariaDB`).
pub(crate) fn is_mariadb(version: &str) -> bool {
    version.contains("MariaDB")
}
