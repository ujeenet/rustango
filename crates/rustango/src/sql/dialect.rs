//! The `Dialect` trait, with one implementation per backend. Every
//! SQL writer dispatches through it.
//!
//! Its methods fall into three groups:
//!
//! * **Compilation** — `compile_select` and friends lower the
//!   dialect-neutral query IR to a [`CompiledStatement`]. Always
//!   overridden.
//! * **DDL primitives** — `quote_ident`, `placeholder`,
//!   `serial_type`, `bool_literal` and the rest, used by
//!   `migrate::ddl`. Most have an ANSI-shaped default; a dialect
//!   overrides only what differs.
//! * **Identity** — `kind()` for the branches no method covers,
//!   `name()` for error messages and logs.

use std::borrow::Cow;
use std::fmt;

use crate::core::{
    AggregateQuery, ArrayElem, BulkInsertQuery, BulkUpdateQuery, ConflictClause, CountQuery,
    DeleteQuery, FieldType, InsertQuery, ModelSchema, Op, RangeElem, SelectQuery, SqlValue,
    UpdateQuery,
};
use crate::core::{DateKind, WeekStart};
use crate::query::DateTimeKind;

use super::server::{AdminRight, Collation, DatabaseName, ServerAccount};
use super::{reserved, CompiledStatement, SqlError};

/// `default` minus the casts PostgreSQL writes after it (`'{}'::jsonb`,
/// `'x'::character varying`). A `::` inside quotes or parentheses stays, and
/// so does an expression that goes on after its cast.
pub(crate) fn strip_pg_cast(default: &str) -> &str {
    let (mut depth, mut quoted) = (0_i32, false);
    let bytes = default.as_bytes();
    for (i, byte) in bytes.iter().enumerate() {
        match byte {
            b'\'' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth -= 1,
            b':' if !quoted && depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                let (value, casts) = default.split_at(i);
                let type_name = |c: char| c.is_alphanumeric() || " _:.,()[]\"".contains(c);
                return if casts.chars().all(type_name) {
                    value
                } else {
                    default
                }
                .trim();
            }
            _ => {}
        }
    }
    default.trim()
}

/// Write `<col> ?| ARRAY[$1, $2, …]`, shared by both default
/// JSON-key methods.
fn write_pg_array_keys(
    sql: &mut String,
    qualified_col: &str,
    placeholders: &[String],
    keyword: &str,
) {
    sql.push_str(qualified_col);
    sql.push_str(keyword);
    let mut first = true;
    for p in placeholders {
        if !first {
            sql.push_str(", ");
        }
        first = false;
        sql.push_str(p);
    }
    sql.push(']');
}

/// `information_schema.tables` rows that are tables (PG, MySQL), MariaDB's
/// system-versioned ones included; views and sequences are not.
pub(crate) const BASE_TABLE: &str = "TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED')";

/// `true` for the canonical random-UUID DEFAULT (`auto_uuid`), which only
/// Postgres has as a function.
pub(crate) fn is_uuid_expr(expr: &str) -> bool {
    expr.trim().eq_ignore_ascii_case("gen_random_uuid()")
}

/// `name` in `q` quotes with any `q` inside doubled, in one allocation.
#[allow(dead_code)] // its callers are feature-gated (PG schemas, SQLite inspectdb)
pub(crate) fn quote_with(name: &str, q: char) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    push_quoted_with(&mut out, name, q);
    out
}

/// [`quote_with`] appended to `out`. Every compiled query quotes each
/// identifier, so the writer appends in place instead of allocating.
pub(crate) fn push_quoted_with(out: &mut String, name: &str, q: char) {
    out.push(q);
    for part in name.split_inclusive(q) {
        out.push_str(part);
        if part.ends_with(q) {
            out.push(q);
        }
    }
    out.push(q);
}

/// The `ON CONFLICT` clause Postgres and SQLite share; `excluded` is the
/// word for the row that lost, in the dialect's usual case.
pub(crate) fn write_on_conflict(out: &mut String, conflict: &ConflictClause, excluded: &str) {
    let ConflictClause::DoUpdate {
        target,
        update_columns,
    } = conflict
    else {
        out.push_str(" ON CONFLICT DO NOTHING");
        return;
    };
    out.push_str(" ON CONFLICT (");
    for (i, col) in target.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_quoted_with(out, col, '"');
    }
    out.push_str(") DO UPDATE SET ");
    for (i, col) in update_columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_quoted_with(out, col, '"');
        out.push_str(" = ");
        out.push_str(excluded);
        out.push('.');
        push_quoted_with(out, col, '"');
    }
}

/// `name` as `(schema, table)`: a dotted name splits at its first dot.
pub(crate) fn split_qualified(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((schema, table)) => (Some(schema), table),
        None => (None, name),
    }
}

/// A table as DDL names it: in `schema` when set, so it cannot resolve
/// through `search_path` to a same-named table in another schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableTarget<'a> {
    schema: Option<&'a str>,
    table: &'a str,
}

impl<'a> TableTarget<'a> {
    /// `table` resolved by the connection, unqualified.
    #[must_use]
    pub fn bare(table: &'a str) -> Self {
        Self {
            schema: None,
            table,
        }
    }

    /// `table` in `schema`, or [`Self::bare`] when `schema` is `None`.
    #[must_use]
    pub fn in_schema(schema: Option<&'a str>, table: &'a str) -> Self {
        Self { schema, table }
    }

    /// The table's own name.
    #[must_use]
    pub fn table(&self) -> &'a str {
        self.table
    }

    /// The schema (MySQL: database) it is in, if named.
    pub(crate) fn schema(&self) -> Option<&'a str> {
        self.schema
    }

    /// `"schema"."table"`, or `"table"` with no schema.
    #[must_use]
    pub fn quoted<D: Dialect + ?Sized>(&self, d: &D) -> String {
        match self.schema {
            Some(s) => format!("{}.{}", d.quote_ident(s), d.quote_ident(self.table)),
            None => d.quote_ident(self.table),
        }
    }
}

/// `name` quoted part by part, so `schema.table` is not one identifier.
#[cfg(any(feature = "cache", feature = "postgres"))]
pub(crate) fn quote_qualified(d: &dyn Dialect, name: &str) -> String {
    match split_qualified(name) {
        (Some(schema), table) => format!("{}.{}", d.quote_ident(schema), d.quote_ident(table)),
        (None, table) => d.quote_ident(table),
    }
}

/// `DELETE` of at most `limit` rows of `table` (quoted) matching `cond`, by
/// `key`: MySQL rejects `LIMIT` inside `IN (…)`; PG has no `DELETE … LIMIT`.
/// `by` is the indexed column `cond` filters: a batch reads its own rows only.
#[cfg(any(feature = "cache", feature = "sse"))]
pub(crate) fn delete_batch_sql(
    d: &dyn Dialect,
    table: &str,
    key: &str,
    cond: &str,
    by: &str,
    limit: usize,
) -> String {
    if d.kind() == super::DialectKind::Mysql {
        format!("DELETE FROM {table} WHERE {cond} ORDER BY {by} LIMIT {limit}")
    } else {
        format!(
            "DELETE FROM {table} WHERE {key} IN \
             (SELECT {key} FROM {table} WHERE {cond} ORDER BY {by} LIMIT {limit})"
        )
    }
}

/// The strftime-style mask for a timestamp bucket; `min` / `sec` are the
/// minute and second tokens, which MySQL and SQLite spell differently.
pub(crate) fn datetime_bucket_mask(kind: DateTimeKind, min: &str, sec: &str) -> String {
    match kind {
        DateTimeKind::Year => "%Y-01-01 00:00:00".to_owned(),
        DateTimeKind::Month => "%Y-%m-01 00:00:00".to_owned(),
        DateTimeKind::Day => "%Y-%m-%d 00:00:00".to_owned(),
        DateTimeKind::Hour => "%Y-%m-%d %H:00:00".to_owned(),
        DateTimeKind::Minute => format!("%Y-%m-%d %H:{min}:00"),
        DateTimeKind::Second => format!("%Y-%m-%d %H:{min}:{sec}"),
    }
}

pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Which built-in dialect a [`Dialect`] is. Match on it (never on
/// [`Dialect::name`]) where no trait method covers a fork, so the compiler
/// checks every backend. MariaDB shares the `Mysql` dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DialectKind {
    Postgres,
    Mysql,
    Sqlite,
}

impl DialectKind {
    /// The short name: `"postgres"`, `"mysql"` or `"sqlite"`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Sqlite => "sqlite",
        }
    }

    /// Whether `word` is reserved here: it must be quoted as an identifier.
    pub(crate) fn is_reserved(self, word: &str) -> bool {
        let list = match self {
            Self::Postgres => reserved::POSTGRES,
            Self::Mysql => reserved::MYSQL,
            Self::Sqlite => reserved::SQLITE,
        };
        list.iter().any(|w| w.eq_ignore_ascii_case(word))
    }
}

impl fmt::Display for DialectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// SQLite's rule for a declared type with TEXT affinity.
fn text_affinity(declared: &str) -> bool {
    let t = declared.to_ascii_uppercase();
    ["CHAR", "CLOB", "TEXT"].iter().any(|k| t.contains(k))
}

/// How a whole `IN` list binds as one value ([`Dialect::list_bind`]).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListBind {
    /// One typed array: `= ANY($1)` / `<> ALL($1)` (PostgreSQL).
    Array,
    /// One JSON array text, read back by a table function (MySQL, SQLite).
    Json,
}

/// Turns the dialect-neutral query IR into a parameterized statement,
/// and supplies the DDL primitives the migration runner needs.
///
/// It is `Send + Sync` because the migration runner holds a
/// `&'static dyn Dialect` across `await` points. Every implementor is
/// a unit struct, so this costs nothing.
///
/// The trait is sealed: only the built-in dialects implement it, so
/// adding a method is not a breaking change.
pub trait Dialect: Send + Sync + sealed::Sealed {
    /// Which built-in dialect this is. Prefer a trait method for new
    /// SQL shapes; match on this where only a branch will do.
    fn kind(&self) -> DialectKind;

    /// This dialect's short name: `"postgres"`, `"sqlite"` or
    /// `"mysql"`. For logs and errors only; branch on [`Self::kind`].
    fn name(&self) -> &'static str {
        self.kind().name()
    }

    // ---- DDL primitives, defaulting to the ANSI shape ----

    /// Quote a table or column name. The default is ANSI
    /// double-quotes, which suit PG and SQLite; MySQL uses backticks.
    /// A quote inside the name is doubled, so the result is safe.
    /// A wrapper over [`Self::push_quoted_ident`]; override that one.
    fn quote_ident(&self, name: &str) -> String {
        let mut out = String::with_capacity(name.len() + 2);
        self.push_quoted_ident(&mut out, name);
        out
    }

    /// Append `name` quoted as [`Self::quote_ident`] describes to `out`.
    fn push_quoted_ident(&self, out: &mut String, name: &str) {
        push_quoted_with(out, name, '"');
    }

    /// Quote text as an inline string literal, for the few spots
    /// that take no bind. The default doubles `'`; MySQL and Postgres also escape `\`.
    fn quote_literal(&self, text: &str) -> String {
        format!("'{}'", text.replace('\'', "''"))
    }

    /// Render the placeholder for the `n`-th bind, counting from 1.
    ///
    /// **`n` is advisory.** Only PostgreSQL uses it, as `$n`. SQLite
    /// and MySQL ignore it and emit `?`, so on those backends the
    /// binds must be pushed in the order their placeholders appear
    /// **in the SQL text**. Take `n` from the bind vector's length as
    /// you push, never from a separate counter.
    ///
    /// Two mistakes follow from ignoring that, and both are silent on
    /// PostgreSQL:
    ///
    /// - **Binds out of order.** In `SET ts = {p1} WHERE id IN ({p2})`,
    ///   pushing the timestamp last binds an id into `ts`. The count
    ///   matches, so there is no error, just wrong rows.
    /// - **Reusing a number.** `$1` twice is one bind on PostgreSQL,
    ///   but two `?` needing two binds elsewhere.
    ///
    /// `sql::writers::Sql::push_param` cannot get this wrong, because
    /// it pushes the value and then reads `params.len()`. It is
    /// private to `sql`, so code outside writes the pattern by hand.
    ///
    /// A wrapper over [`Self::push_placeholder`]; override that one.
    fn placeholder(&self, n: usize) -> String {
        let mut out = String::new();
        self.push_placeholder(&mut out, n);
        out
    }

    /// Append the placeholder [`Self::placeholder`] describes to `out`.
    fn push_placeholder(&self, out: &mut String, n: usize) {
        let _ = n;
        out.push('?');
    }

    /// The column type for an `Auto<T>` primary key. `field_type` is
    /// `I32` or `I64`; the derive already rejects `Auto<T>` on other
    /// types.
    ///
    /// The default is plain `INTEGER` / `BIGINT`. PG uses `SERIAL`
    /// and `BIGSERIAL`, SQLite `INTEGER PRIMARY KEY AUTOINCREMENT`,
    /// MySQL `BIGINT AUTO_INCREMENT`.
    #[doc(hidden)]
    fn serial_type(&self, field_type: FieldType) -> &'static str {
        match field_type {
            FieldType::I32 => "INTEGER",
            _ => "BIGINT",
        }
    }

    /// `true` when [`Self::serial_type`] already includes
    /// `PRIMARY KEY`, as SQLite does: it needs
    /// `INTEGER PRIMARY KEY AUTOINCREMENT` as one phrase. Otherwise
    /// the DDL writer appends `PRIMARY KEY` itself.
    #[doc(hidden)]
    fn serial_type_includes_primary_key(&self) -> bool {
        false
    }

    /// The column type for a non-`Auto` integer primary key that has a
    /// DB default, when [`Self::column_type`] would make the DB ignore
    /// that default. `None` keeps [`Self::column_type`].
    #[doc(hidden)]
    fn defaulted_integer_pk_type(&self) -> Option<&'static str> {
        None
    }

    /// `true` when foreign keys must go inside `CREATE TABLE` instead
    /// of a later `ALTER TABLE … ADD CONSTRAINT`.
    ///
    /// PG and MySQL add them afterwards, so tables that reference
    /// each other resolve across the batch. SQLite has no
    /// `ADD CONSTRAINT`, so its FKs must be in the CREATE.
    #[doc(hidden)]
    fn inline_fks_in_create_table(&self) -> bool {
        false
    }

    /// `true` when an integer FK column must match the width of the key it
    /// references (MySQL 3780), so a junction keeps an `INT` pk's width.
    #[doc(hidden)]
    fn fk_needs_same_int_width(&self) -> bool {
        false
    }

    /// `true` when changing a table's constraints means rebuilding the
    /// table (SQLite), not an `ALTER`.
    #[doc(hidden)]
    fn alters_by_rebuild(&self) -> bool {
        false
    }

    /// `true` if the server enforces `ON DELETE SET DEFAULT`. InnoDB
    /// accepts the clause and then refuses the parent delete.
    #[doc(hidden)]
    fn supports_on_delete_set_default(&self) -> bool {
        true
    }

    /// `true` when changing a column restates its whole definition
    /// (MySQL's `MODIFY COLUMN`), not one property at a time.
    #[doc(hidden)]
    fn modifies_whole_column(&self) -> bool {
        false
    }

    /// `true` when renaming a column a CHECK reads is refused (MySQL 3959).
    #[doc(hidden)]
    fn check_blocks_column_rename(&self) -> bool {
        false
    }

    /// How many binds the backend takes in one statement. A multi-row
    /// `INSERT` reaches this at `rows × columns`.
    ///
    /// * **Postgres** — 65535, a hard protocol limit.
    /// * **SQLite** — 32766 since 3.32.
    /// * **MySQL** — no fixed cap, only `max_allowed_packet`; 65535
    ///   sits well inside the default.
    fn max_bind_params(&self) -> usize {
        65535
    }

    /// Translate a `DEFAULT` expression from the canonical Postgres
    /// form into this backend's spelling. `ty` is the field type
    /// token, since the right syntax can depend on the column type:
    /// MySQL, for instance, needs `DEFAULT ('{}')` on a JSON column.
    ///
    /// The default passes the expression through. SQLite turns
    /// `now()` into a `strftime` call and drops `::type` casts.
    ///
    /// `max_length` matters only to MySQL, which needs it to tell an
    /// unbounded `String` (a `LONGTEXT` column, which allows no literal
    /// default) from a bounded one (a `VARCHAR(n)`, which does).
    #[doc(hidden)]
    fn translate_default_expr(&self, expr: &str, _ty: &str, _max_length: Option<u32>) -> String {
        expr.to_owned()
    }

    /// The `ALTER COLUMN` tail that changes only a column's default, in
    /// place; `None` when the column must be redefined (or rebuilt).
    /// `default` is the rendered text, `None` for no default.
    #[doc(hidden)]
    fn alter_default_clause(&self, default: Option<&str>, _nullable: bool) -> Option<String> {
        Some(match default {
            Some(text) => format!("SET DEFAULT {text}"),
            None => "DROP DEFAULT".to_owned(),
        })
    }

    /// The `DEFAULT` expression meaning "the time of the write".
    ///
    /// Hand-written DDL should call this rather than spell it out: on
    /// SQLite it is not a keyword but a `strftime` call in the
    /// canonical format.
    ///
    /// It is only a backstop. Every writer binds its own timestamp.
    #[doc(hidden)]
    fn current_timestamp_default(&self) -> String {
        self.translate_default_expr("now()", "datetime", None)
    }

    /// The database's current time in UTC, comparable with a bound
    /// `DateTime<Utc>`, whatever the session time zone, at the statement's
    /// start (never the transaction's). `F::Now` emits it; a lease and the
    /// migrate heartbeat use it too, as their writers' clocks may disagree.
    fn utc_now_sql(&self) -> String {
        self.current_timestamp_default()
    }

    /// The time of one write, for a trigger: two writes of a transaction have two.
    #[doc(hidden)]
    fn write_time_sql(&self) -> String {
        self.utc_now_sql()
    }

    /// [`Self::utc_now_sql`] plus `secs` seconds. `secs` is SQL, for raw
    /// statements: a placeholder or a column, never a value from a user.
    /// The query builder's form is [`crate::core::funcs::now_plus_secs`].
    fn utc_now_plus_secs_sql(&self, secs: &str) -> String;

    /// The full column clause for such a timestamp:
    /// `<type> NOT NULL DEFAULT <now>`.
    #[doc(hidden)]
    fn timestamp_now_column(&self) -> String {
        format!(
            "{} NOT NULL DEFAULT {}",
            self.column_type(FieldType::DateTime, None),
            self.current_timestamp_default()
        )
    }

    /// A boolean literal for `DEFAULT` clauses and inline
    /// comparisons. `TRUE` / `FALSE` by default; SQLite and MySQL use
    /// `1` / `0`, having no boolean type.
    #[doc(hidden)]
    fn bool_literal(&self, b: bool) -> &'static str {
        if b {
            "TRUE"
        } else {
            "FALSE"
        }
    }

    /// `true` if `CREATE INDEX CONCURRENTLY` works. Only Postgres.
    /// Elsewhere a non-atomic migration falls back to a plain
    /// `CREATE INDEX` with a warning.
    #[doc(hidden)]
    fn supports_concurrent_index(&self) -> bool {
        false
    }

    /// `true` if `CREATE INDEX IF NOT EXISTS` is accepted. MySQL has
    /// no such form, so the renderer drops the guard there. The
    /// migration ledger already prevents re-runs.
    #[doc(hidden)]
    fn supports_create_index_if_not_exists(&self) -> bool {
        true
    }

    /// The `USING <method>` clause in
    /// `CREATE INDEX … ON tbl <USING …> (cols)`. Empty for the
    /// default btree, and for SQLite, which has no `USING`.
    ///
    /// An implementation must check the method token and return `""`
    /// for one the backend does not know, so the index is still
    /// created as a btree.
    #[doc(hidden)]
    fn index_method_clause(&self, method: &str) -> String {
        match method {
            "" | "btree" => String::new(),
            other => format!(" USING {other}"),
        }
    }

    /// The "insert or skip" tail for an `INSERT`, so the row is
    /// written the first time and skipped on a re-run.
    ///
    /// `conflict_cols` are **already-quoted** identifiers naming the
    /// unique constraint to match on.
    ///
    /// The default is `ON CONFLICT (…) DO NOTHING`. MySQL uses
    /// `ON DUPLICATE KEY UPDATE <col> = <col>`, a no-op write that
    /// satisfies its requirement for at least one SET expression.
    #[doc(hidden)]
    fn insert_on_conflict_skip(&self, conflict_cols: &[&str]) -> String {
        if conflict_cols.is_empty() {
            return String::new();
        }
        format!("ON CONFLICT ({}) DO NOTHING", conflict_cols.join(", "))
    }

    /// The `INSERT` tail when no column is named.
    #[doc(hidden)]
    fn default_values_clause(&self) -> &'static str {
        " DEFAULT VALUES"
    }

    /// The VALUES cell asking for `pk`'s default in a multi-row insert.
    #[doc(hidden)]
    fn default_pk_cell(&self, _pk: &crate::core::FieldSchema) -> &'static str {
        "DEFAULT"
    }

    /// `true` if `INSERT … RETURNING` works: always on Postgres,
    /// from 3.35 on SQLite, never on MySQL. When it is `false`, an
    /// `Auto<T>` insert has to read the id back with a second query.
    fn supports_returning(&self) -> bool {
        false
    }

    /// `true` if arrays, ranges, hstore, vectors and geometries bind.
    /// Postgres only; elsewhere the writer refuses them.
    #[doc(hidden)]
    fn binds_pg_only_values(&self) -> bool {
        true
    }

    /// How an `IN` list whose elements all share `first`'s type binds as
    /// one value, so every length shares one statement and no bind cap
    /// applies; `None` binds each element.
    #[doc(hidden)]
    fn list_bind(&self, first: &SqlValue) -> Option<ListBind> {
        use crate::core::SqlValue as V;
        matches!(
            first,
            V::I16(_) | V::I32(_) | V::I64(_) | V::String(_) | V::Bool(_) | V::Uuid(_)
        )
        .then_some(ListBind::Array)
    }

    /// How many plain binds a [`ListBind::Json`] list of `len` values takes
    /// instead, padded so few texts exist; `used` is what the statement's
    /// earlier lists took. `None` keeps the JSON form.
    #[doc(hidden)]
    fn short_in_list(&self, _len: usize, _used: usize) -> Option<usize> {
        None
    }

    /// Write ` IN (…)` / ` NOT IN (…)` over the JSON array bound at
    /// `placeholder` ([`ListBind::Json`]); `numeric` when it holds numbers,
    /// `lhs` the left side's type when known.
    #[doc(hidden)]
    fn write_in_json(
        &self,
        sql: &mut String,
        placeholder: &str,
        numeric: bool,
        negated: bool,
        lhs: Option<FieldType>,
    ) {
        // `json_each` values carry no affinity, so a TEXT column would never
        // equal a number; `IN (10)` compares it as text, and so does this.
        let as_text = numeric && lhs.is_some_and(|t| text_affinity(&self.column_type(t, None)));
        sql.push_str(if negated { " NOT IN" } else { " IN" });
        sql.push_str(if as_text {
            " (SELECT CAST(value AS TEXT) FROM json_each("
        } else {
            " (SELECT value FROM json_each("
        });
        sql.push_str(placeholder);
        sql.push_str("))");
    }

    /// `true` if `ORDER BY … NULLS FIRST|LAST` is understood. MySQL
    /// is the exception, so the writer sorts on `<col> IS NULL`
    /// first: `DESC` on that term for NULLS FIRST, `ASC` for
    /// NULLS LAST.
    #[doc(hidden)]
    fn supports_nulls_order(&self) -> bool {
        true
    }

    /// The name of the random-number function. `RANDOM` on PG and
    /// SQLite, `RAND` on MySQL.
    #[doc(hidden)]
    fn random_fn(&self) -> &'static str {
        "RANDOM"
    }

    /// Truncate the quoted `col` to a `DATE` bucket, for `.dates()`.
    #[doc(hidden)]
    fn date_bucket_sql(&self, kind: DateKind, col: &str, offset_secs: i32) -> String {
        let col = match offset_secs {
            0 => col.to_owned(),
            n => format!("({col} + INTERVAL '{n:+} seconds')"),
        };
        let unit = match kind {
            DateKind::Year => "year",
            DateKind::Quarter => "quarter",
            DateKind::Month => "month",
            DateKind::Week(WeekStart::Monday) => "week",
            // PG weeks start on Monday, so shift one day there and back.
            DateKind::Week(WeekStart::Sunday) => {
                return format!(
                    "(DATE_TRUNC('week', {col} + INTERVAL '1 day') - INTERVAL '1 day')::date"
                )
            }
            DateKind::Day => return format!("DATE({col})"),
        };
        format!("DATE_TRUNC('{unit}', {col})::date")
    }

    /// Truncate the quoted `col` to a timestamp bucket that decodes as
    /// `DateTime<Utc>`. `utc` truncates a PG `TIMESTAMPTZ` in UTC.
    #[doc(hidden)]
    fn datetime_bucket_sql(&self, kind: DateTimeKind, col: &str, utc: bool) -> String {
        let unit = match kind {
            DateTimeKind::Year => "year",
            DateTimeKind::Month => "month",
            DateTimeKind::Day => "day",
            DateTimeKind::Hour => "hour",
            DateTimeKind::Minute => "minute",
            DateTimeKind::Second => "second",
        };
        let zone = if utc { ", 'UTC'" } else { "" };
        format!("DATE_TRUNC('{unit}', {col}{zone})")
    }

    /// The `LIMIT` clause to add when a query has an `OFFSET` but no
    /// `LIMIT`. The writer puts it before the `OFFSET`.
    ///
    /// MySQL and SQLite demand a `LIMIT` alongside any `OFFSET`; PG
    /// accepts a bare `OFFSET` and returns `None`.
    #[doc(hidden)]
    fn offset_without_limit_clause(&self) -> Option<&'static str> {
        None
    }

    /// `true` if `IN (<subquery>)` rejects a `LIMIT`/`OFFSET` inside
    /// (MySQL 1235), so the writer wraps it in a derived table. Inside an
    /// UPDATE/DELETE it also wraps one that reads the target (1093).
    #[doc(hidden)]
    fn in_subquery_limit_needs_derived_table(&self) -> bool {
        false
    }

    /// `true` if a plain read in a transaction sees its first read's
    /// snapshot (MySQL REPEATABLE READ), not rows committed since.
    #[doc(hidden)]
    fn plain_reads_see_snapshot(&self) -> bool {
        false
    }

    /// `true` if a `WITH` may hold a `DELETE` (Postgres only), so an owner
    /// delete and its junction cleanup run as one statement.
    #[doc(hidden)]
    fn supports_dml_in_cte(&self) -> bool {
        false
    }

    /// Cast a SUM back to BIGINT. PG returns NUMERIC and MySQL
    /// DECIMAL, neither of which the row decoder reads.
    #[doc(hidden)]
    fn cast_aggregate_to_int(&self, expr: &str) -> String {
        format!("CAST({expr} AS BIGINT)")
    }

    /// Wrap an AVG expression in a cast to a floating-point type.
    /// PostgreSQL AVG of any int returns NUMERIC; MySQL AVG returns
    /// DOUBLE for ints, DECIMAL for decimals. Default: ANSI
    /// `CAST(<expr> AS DOUBLE PRECISION)`.
    #[doc(hidden)]
    fn cast_aggregate_to_float(&self, expr: &str) -> String {
        format!("CAST({expr} AS DOUBLE PRECISION)")
    }

    /// The type to cast a `NULL` parameter to when the column type is
    /// known. Postgres needs it: an untyped `NULL` bound against an
    /// integer column is rejected, and `$1::INTEGER` says which NULL
    /// is meant. Other dialects return `None` and the writer skips
    /// the cast.
    #[doc(hidden)]
    fn null_cast(&self, ty: FieldType) -> Option<&'static str> {
        let _ = ty;
        None
    }

    /// `ALTER TABLE <table> DROP …` for a named CHECK constraint, or
    /// `None` on a dialect with no such statement, as on SQLite.
    ///
    /// Required, with no fallback: inheriting the PostgreSQL form once
    /// shipped SQL that MySQL could not parse. Postgres spells it
    /// `DROP CONSTRAINT IF EXISTS`, which is idempotent. MySQL spells
    /// it `DROP CHECK` (MariaDB `DROP CONSTRAINT`) and takes no `IF EXISTS`,
    /// so it errors when the constraint is already gone.
    #[doc(hidden)]
    fn drop_check_constraint_sql(&self, table: TableTarget<'_>, name: &str) -> Option<String>;

    /// `ALTER TABLE <table> DROP …` for a named foreign key, or
    /// `None` where there is no such statement. Required, as
    /// [`Dialect::drop_check_constraint_sql`].
    ///
    /// Postgres uses `DROP CONSTRAINT IF EXISTS`, MySQL the
    /// non-idempotent `DROP FOREIGN KEY`.
    #[doc(hidden)]
    fn drop_foreign_key_sql(&self, table: TableTarget<'_>, name: &str) -> Option<String>;

    /// How a catalog query binds `table`: the qualified name on PG, whose
    /// queries look it up with `to_regclass`; `db.table` on MySQL when it
    /// names a database; the bare name elsewhere.
    #[doc(hidden)]
    fn catalog_table(&self, table: TableTarget<'_>) -> String {
        table.table().to_owned()
    }

    /// Query for the names of the FKs on one column, binding `(table,
    /// column)`. Single-column FKs only: a composite one stays.
    /// `None` where FKs cannot be dropped by name (SQLite).
    #[doc(hidden)]
    fn foreign_key_names_sql(&self) -> Option<&'static str> {
        None
    }

    /// Query for the FKs on or referencing one column, as the catalog holds
    /// them, binding `(catalog table, column, schema)`: one row per key column,
    /// in key order, of `(schema, table, name, column, referenced schema,
    /// referenced table, referenced column, ON DELETE, ON UPDATE, MATCH clause,
    /// trailing options, the JSON array of columns `ON DELETE SET NULL (..)`
    /// names or NULL)`. A schema is NULL for the migrating one. What a key
    /// change that the FKs refuse drops and adds back; `None` where none does.
    /// `siblings`: other databases whose FKs count (MySQL); empty reads only
    /// the connection's own, the fast catalog path.
    #[doc(hidden)]
    fn moved_foreign_keys_sql(&self, siblings: &[&str]) -> Option<Cow<'static, str>> {
        let _ = siblings;
        None
    }

    /// Query for the FKs on one table, binding `(table)`: one `(name, column,
    /// referenced table)` row per key column, by name then key order. A table
    /// rename keeps the names, so drops match on these. `None` where FKs drop
    /// by rebuild.
    #[doc(hidden)]
    fn foreign_key_columns_sql(&self) -> Option<&'static str> {
        None
    }

    /// Whether [`Self::drop_foreign_key_sql`] passes over a missing FK
    /// (`IF EXISTS`) rather than failing.
    #[doc(hidden)]
    fn drops_missing_foreign_key(&self) -> bool {
        false
    }

    /// Query for an index's first column when no other index starts with it,
    /// binding `(table, index)`, where an FK refuses to lose the only index
    /// it can use (MySQL, error 1553).
    #[doc(hidden)]
    fn sole_leading_column_sql(&self) -> Option<&'static str> {
        None
    }

    /// Query for the multi-column FKs on `table` that only `index` can serve,
    /// binding `(table, index, index)` (MySQL, error 1553).
    #[doc(hidden)]
    fn composite_fks_needing_index_sql(&self) -> Option<&'static str> {
        None
    }

    /// Query for the columns, in order, of the index named after an FK on
    /// `table`, binding `(table, name)`, while no other FK leads with its
    /// first column. MySQL makes it for an FK on unindexed columns and keeps
    /// it when the FK is dropped.
    #[doc(hidden)]
    fn foreign_key_index_sql(&self) -> Option<&'static str> {
        None
    }

    /// Query for the names of the single-column UNIQUE indexes on one
    /// column, binding `(table, column)`. `Some` where an `AlterColumnUnique`
    /// drops the index by that name (MySQL).
    #[doc(hidden)]
    fn unique_index_names_sql(&self) -> Option<&'static str> {
        None
    }

    /// Query for the columns of one table's single-column, non-partial
    /// UNIQUE indexes or constraints, primary key aside, binding `(table)`.
    #[doc(hidden)]
    fn unique_columns_sql(&self) -> Option<&'static str> {
        None
    }

    /// Query for `(column, ON DELETE action)` of one table's single-column
    /// FKs, binding `(table)`. The action is its SQL token, such as `CASCADE`.
    #[doc(hidden)]
    fn fk_delete_actions_sql(&self) -> Option<&'static str> {
        None
    }

    /// Drop the index `name` from `table`, for
    /// [`Self::unique_index_names_sql`]'s and [`Self::foreign_key_index_sql`]'s names.
    #[doc(hidden)]
    fn drop_unique_index_sql(&self, table: TableTarget<'_>, name: &str) -> Option<String> {
        let _ = (table, name);
        None
    }

    /// Statement that moves `table.column`'s serial counter past the rows
    /// already there, binding `(quoted table, column)` in that order.
    /// `None` where the counter follows explicit ids by itself (MySQL,
    /// SQLite); Postgres' sequence does not, so `loaddata` needs it.
    #[doc(hidden)]
    fn reset_sequence_sql(&self, table: &str, column: &str) -> Option<String> {
        let _ = (table, column);
        None
    }

    /// Statement that defers FK checks to `COMMIT` for the current
    /// transaction only. Default (SQLite): the pragma; `None` where no
    /// transaction-scoped form exists.
    #[doc(hidden)]
    fn defer_foreign_keys_sql(&self) -> Option<&'static str> {
        Some("PRAGMA defer_foreign_keys = ON")
    }

    /// Statements that empty `tables` in any order, run in one
    /// transaction. Default (SQLite): FK checks deferred to `COMMIT`.
    #[doc(hidden)]
    fn clear_tables_sql(&self, tables: &[TableTarget<'_>]) -> Vec<String> {
        self.defer_foreign_keys_sql()
            .map(str::to_owned)
            .into_iter()
            .chain(
                tables
                    .iter()
                    .map(|t| format!("DELETE FROM {}", t.quoted(self))),
            )
            .collect()
    }

    /// Query for the tables with an FK to one table, binding its
    /// [`Self::catalog_table`], for a cascading truncate: `(schema, table)`
    /// rows, the schema NULL for the connection's own. `None` where
    /// `TRUNCATE … CASCADE` finds them (PG). `siblings` as in
    /// [`Self::moved_foreign_keys_sql`].
    #[doc(hidden)]
    fn referencing_tables_sql(&self, siblings: &[&str]) -> Option<Cow<'static, str>> {
        let _ = siblings;
        Some(Cow::Borrowed(
            "SELECT DISTINCT CAST(NULL AS TEXT), m.name FROM sqlite_master m, \
             pragma_foreign_key_list(m.name) f \
             WHERE m.type = 'table' AND f.\"table\" = ? COLLATE NOCASE",
        ))
    }

    /// Statements that empty `table` and `referencing`, in any order, for a
    /// cascading truncate. A plain one is a `DELETE` from the writer.
    #[doc(hidden)]
    fn truncate_cascade_sql(&self, table: &str, referencing: &[TableTarget<'_>]) -> Vec<String> {
        let mut tables = vec![TableTarget::bare(table)];
        tables.extend_from_slice(referencing);
        self.clear_tables_sql(&tables)
    }

    /// Add a named UNIQUE on one column of an existing table. PG and MySQL
    /// share this form; SQLite has no `ADD CONSTRAINT` and overrides it.
    #[doc(hidden)]
    fn add_unique_constraint_sql(
        &self,
        table: TableTarget<'_>,
        name: &str,
        column: &str,
    ) -> String {
        format!(
            "ALTER TABLE {} ADD CONSTRAINT {} UNIQUE ({})",
            table.quoted(self),
            self.quote_ident(name),
            self.quote_ident(column)
        )
    }

    /// `true` if partial indexes, `CREATE INDEX … WHERE <expr>`, are
    /// supported. MySQL has no equivalent, so the migration writer
    /// drops the WHERE clause there and warns.
    #[doc(hidden)]
    fn supports_partial_index(&self) -> bool {
        true
    }

    /// Does this dialect advertise the given feature token?
    ///
    /// `manage check --deploy` reads every model's
    /// `required_db_features` and warns where this says `false`, so a
    /// project can declare a need like `listen_notify` and hear about
    /// it before deploying rather than at runtime.
    ///
    /// The default covers what all backends share; each dialect adds
    /// its own on top. An unknown token is `false`, so the warning
    /// fires.
    #[must_use]
    #[doc(hidden)]
    fn supports(&self, token: &str) -> bool {
        self.default_supports(token)
    }

    /// The tokens every backend supports. An override of
    /// [`Self::supports`] calls this and adds its own.
    #[must_use]
    #[doc(hidden)]
    fn default_supports(&self, token: &str) -> bool {
        matches!(
            token,
            "window_functions" | "recursive_cte" | "cte" | "json_extract" | "expression_index"
        ) || (token == "partial_index" && self.supports_partial_index())
            || (token == "returning" && self.supports_returning())
    }

    /// The type token for `CAST(<expr> AS <ty>)`. `None` when the
    /// dialect cannot cast to that type at all, as SQLite cannot to
    /// UUID or JSONB; the caller then errors.
    ///
    /// This is neither [`Self::null_cast`], which is PG-only, nor
    /// [`Self::column_type`], which carries lengths for DDL.
    #[doc(hidden)]
    fn cast_type(&self, ty: FieldType) -> Option<&'static str> {
        Some(match ty {
            FieldType::I16 => "SMALLINT",
            FieldType::I32 => "INTEGER",
            FieldType::I64 => "BIGINT",
            FieldType::F32 => "REAL",
            FieldType::F64 => "DOUBLE PRECISION",
            FieldType::Bool => "BOOLEAN",
            FieldType::String => "TEXT",
            FieldType::DateTime => "TIMESTAMPTZ",
            FieldType::Date => "DATE",
            FieldType::Uuid => "UUID",
            FieldType::Json => "JSONB",
            FieldType::Decimal => "NUMERIC",
            FieldType::Binary => "BYTEA",
            FieldType::Time => "TIME",
            FieldType::Array(ArrayElem::Text) => "text[]",
            FieldType::Array(ArrayElem::Int) => "integer[]",
            FieldType::Array(ArrayElem::BigInt) => "bigint[]",
            FieldType::Range(RangeElem::Int) => "int4range",
            FieldType::Range(RangeElem::BigInt) => "int8range",
            FieldType::Range(RangeElem::Numeric) => "numrange",
            FieldType::Range(RangeElem::Date) => "daterange",
            FieldType::Range(RangeElem::DateTime) => "tstzrange",
            FieldType::HStore => "hstore",
            // `vector(N)` carries a runtime value in the type, so it has
            // no fixed CAST spelling; bulk_update casts its NULLs itself.
            FieldType::Vector(_) => return None,
            // PostGIS casts text to geometry implicitly, so a NULL needs no cast.
            FieldType::Geometry(_) => return None,
        })
    }

    /// `(bytes, cap)` of an index key over these `(type, max_length)`
    /// columns, when the backend caps a key; `None` when it does not.
    /// `bytes == u32::MAX` means a column cannot be in a key at all.
    #[doc(hidden)]
    fn index_key_size(&self, _cols: &[(FieldType, Option<u32>)]) -> Option<(u32, u32)> {
        None
    }

    /// The `CREATE TABLE` column type for a field that is not an
    /// `Auto<T>` PK. `max_length` turns a [`FieldType::String`] into
    /// `VARCHAR(N)` instead of unbounded text.
    ///
    /// The default uses Postgres names. MySQL overrides most of them:
    /// it has no `TIMESTAMPTZ`, `JSONB` or `UUID`, and spells
    /// `BOOLEAN` as `TINYINT(1)`.
    #[doc(hidden)]
    fn column_type(&self, ty: FieldType, max_length: Option<u32>) -> String {
        match ty {
            FieldType::I16 => "SMALLINT".into(),
            FieldType::I32 => "INTEGER".into(),
            FieldType::I64 => "BIGINT".into(),
            FieldType::F32 => "REAL".into(),
            FieldType::F64 => "DOUBLE PRECISION".into(),
            FieldType::Bool => "BOOLEAN".into(),
            FieldType::String => match max_length {
                Some(n) => format!("VARCHAR({n})"),
                None => "TEXT".into(),
            },
            FieldType::DateTime => "TIMESTAMPTZ".into(),
            FieldType::Date => "DATE".into(),
            FieldType::Time => "TIME".into(),
            FieldType::Uuid => "UUID".into(),
            FieldType::Json => "JSONB".into(),
            FieldType::Decimal => "NUMERIC".into(),
            FieldType::Binary => "BYTEA".into(),
            // An array type has no length cap, so `max_length` is
            // ignored here.
            FieldType::Array(elem) => format!("{}[]", elem.pg_element_type()),
            FieldType::Range(elem) => elem.pg_range_type().to_owned(),
            // Needs the `hstore` extension.
            FieldType::HStore => "hstore".into(),
            // Needs the `vector` extension. 0 dimensions means the
            // column takes any size.
            FieldType::Vector(0) => "vector".into(),
            FieldType::Vector(dims) => format!("vector({dims})"),
            // Needs PostGIS. SRID 0 means no SRID constraint.
            FieldType::Geometry(0) => "geometry(Point)".into(),
            FieldType::Geometry(srid) => format!("geometry(Point,{srid})"),
        }
    }

    /// The column type of a sized `Decimal`: `NUMERIC(P, S)` on PG and SQLite.
    #[doc(hidden)]
    fn decimal_type(&self, spec: crate::core::DecimalSpec) -> String {
        format!("NUMERIC({}, {})", spec.max_digits(), spec.decimal_places())
    }

    /// The column type for a case-insensitive text field: `CITEXT` on
    /// Postgres, `TEXT COLLATE NOCASE` on SQLite, a
    /// case-only `_as_ci` collation on MySQL and MariaDB.
    ///
    /// The default is plain `TEXT`, which leaves case handling to the
    /// query. Use `LOWER(…)` there on a dialect that does not
    /// override this.
    #[doc(hidden)]
    fn ci_text_type(&self, max_length: Option<u32>) -> String {
        let _ = max_length;
        "TEXT".to_owned()
    }

    /// A `VARCHAR(max_length)` that compares case- and accent-sensitively,
    /// as PG and SQLite text does. MySQL and MariaDB need an `_as_cs` collation.
    #[doc(hidden)]
    fn cs_text_type(&self, max_length: u32) -> String {
        self.column_type(FieldType::String, Some(max_length))
    }

    /// One-column rows: the columns of `table` whose collation ignores
    /// case, for an upgrade to [`Self::cs_text_type`]. `None` where text
    /// compares byte-wise.
    #[doc(hidden)]
    fn ci_columns_sql(&self, table: &str) -> Option<CompiledStatement> {
        let _ = table;
        None
    }

    /// DDL a migration runs before it writes a case-insensitive column,
    /// such as `CREATE EXTENSION IF NOT EXISTS citext SCHEMA public` on
    /// Postgres. `None` when nothing is needed.
    #[doc(hidden)]
    fn ci_text_extension_sql(&self) -> Option<&'static str> {
        None
    }

    /// The extension [`Self::ci_text_extension_sql`] creates, by name.
    #[doc(hidden)]
    fn ci_text_extension(&self) -> Option<&'static str> {
        None
    }

    /// The cast every bind against a case-insensitive column needs, as
    /// `citext` on Postgres, where a text bind compares case-sensitively.
    #[doc(hidden)]
    fn ci_text_bind_cast(&self) -> Option<&'static str> {
        None
    }

    /// A one-row, one-column query for the database's default collation,
    /// which `check --deploy` reads. `None` where text compares byte-wise.
    #[doc(hidden)]
    fn default_collation_sql(&self) -> Option<&'static str> {
        None
    }

    /// `(name, type)` rows, lowercase or not, of the table an unqualified
    /// name resolves to, binding `(table)`. No rows when it is missing or
    /// outside the connection's own schema (PG: `current_schema()`).
    #[doc(hidden)]
    fn column_types_sql(&self) -> &'static str;

    /// One text column, binding `(table)`: the names of the indexes on the
    /// table [`Self::column_types_sql`] finds. A catalog read: takes no table lock.
    #[doc(hidden)]
    fn index_names_sql(&self) -> &'static str;

    /// [`Self::index_names_sql`]'s indexes a failed concurrent build left
    /// unusable. `None` where builds cannot leave one.
    #[doc(hidden)]
    fn invalid_index_names_sql(&self) -> Option<&'static str> {
        None
    }

    /// Binding `(table)`, one bool: try the session lock that serializes boot
    /// index builds on the table in this schema. A try, not a wait: a
    /// concurrent build waits for every open transaction, a waiting lock's too.
    /// `None` where index builds need no lock.
    #[doc(hidden)]
    fn index_build_lock_sql(&self) -> Option<&'static str> {
        None
    }

    /// One row, one text column: the schema (MySQL: database) unqualified
    /// names land in. `NULL` when the connection is on none.
    #[doc(hidden)]
    fn own_schema_sql(&self) -> Option<&'static str> {
        None
    }

    /// One nullable number, binding `(table, column)`: the last id the own
    /// schema's table gave out for that generated column. `None` where an id
    /// written by hand moves the generator itself.
    #[doc(hidden)]
    fn last_generated_id_sql(&self) -> Option<&'static str> {
        None
    }

    /// Turns this session's foreign key checks off, for a drop of databases
    /// whose tables point at each other. `None` where a drop needs no such step.
    #[doc(hidden)]
    fn ignore_foreign_keys_sql(&self) -> Option<&'static str> {
        None
    }

    /// Rows of one text column: every schema a connection reads by default,
    /// and every extension's schema. Names a tenant must not take.
    #[doc(hidden)]
    fn default_schemas_sql(&self) -> Option<&'static str> {
        None
    }

    /// A one-row, one-column query converting a time to a named zone; a
    /// NULL cell means `trunc_with_tz` returns NULL. `None` where it cannot.
    #[doc(hidden)]
    fn named_time_zone_sql(&self) -> Option<&'static str> {
        None
    }

    /// `true` if this dialect can write `op` as SQL. Return `false`
    /// for an operator with no equivalent; the writer then reports
    /// [`SqlError::OpNotSupportedInDialect`].
    #[doc(hidden)]
    fn supports_op(&self, op: Op) -> bool {
        let _ = op;
        true
    }

    // ---- per-operator predicate writers ----
    //
    // Each of these gets the column already rendered and quoted, plus
    // a placeholder string, and composes the fragment its parser
    // wants. The defaults are the Postgres shape.

    /// Case-insensitive LIKE: `<col> ILIKE <p>` on Postgres,
    /// `LOWER(<col>) LIKE LOWER(<p>)` elsewhere.
    #[doc(hidden)]
    fn write_ilike(&self, sql: &mut String, qualified_col: &str, placeholder: &str, negated: bool) {
        sql.push_str(qualified_col);
        sql.push_str(if negated { " NOT ILIKE " } else { " ILIKE " });
        sql.push_str(placeholder);
    }

    /// `qualified_col` as text a `LIKE` can match, given its field type
    /// (`None` when unknown). Postgres casts a non-text column.
    #[doc(hidden)]
    fn like_operand(&self, qualified_col: &str, ty: Option<FieldType>) -> String {
        let _ = ty;
        qualified_col.to_owned()
    }

    /// [`Self::write_ilike`] on [`Self::like_operand`].
    #[doc(hidden)]
    fn write_ilike_typed(
        &self,
        sql: &mut String,
        qualified_col: &str,
        ty: Option<FieldType>,
        placeholder: &str,
        negated: bool,
    ) {
        let col = self.like_operand(qualified_col, ty);
        self.write_ilike(sql, &col, placeholder, negated);
    }

    /// Case-sensitive `<col> [NOT] LIKE <p>` on [`Self::like_operand`].
    #[doc(hidden)]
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
    }

    /// `col = rhs` comparing text byte for byte, whatever the collation.
    #[doc(hidden)]
    fn exact_text_eq(&self, col: &str, rhs: &str) -> String {
        format!("{col} = {rhs}")
    }

    /// Whether [`Self::exact_text_eq`] may not use an index on the column,
    /// so a filter also needs a plain `col = rhs` beside it.
    #[doc(hidden)]
    fn exact_text_hides_index(&self) -> bool {
        false
    }

    /// POSIX regex match, for the `__regex` and `__iregex` lookups.
    ///
    /// The default is Postgres' `~`, `!~`, `~*` and `!~*`. MySQL and
    /// SQLite use `REGEXP` and `NOT REGEXP` with an inline `(?i)` /
    /// `(?-i)` flag in the pattern.
    #[doc(hidden)]
    fn write_regex(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        case_sensitive: bool,
        negated: bool,
    ) {
        sql.push_str(qualified_col);
        let op = match (case_sensitive, negated) {
            (true, false) => " ~ ",
            (true, true) => " !~ ",
            (false, false) => " ~* ",
            (false, true) => " !~* ",
        };
        sql.push_str(op);
        sql.push_str(placeholder);
    }

    /// Trigram similarity, for the `__trigram_similar` and
    /// `__trigram_word_similar` lookups. Writes `<col> % <p>`, or
    /// `<col> %> <p>` when `word`. Needs the `pg_trgm` extension.
    ///
    /// # Errors
    /// [`SqlError::OpNotSupportedInDialect`] on MySQL and SQLite,
    /// which have nothing like it.
    #[doc(hidden)]
    fn write_trigram_similar(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        word: bool,
    ) -> Result<(), SqlError> {
        sql.push_str(qualified_col);
        sql.push_str(if word { " %> " } else { " % " });
        sql.push_str(placeholder);
        Ok(())
    }

    /// Full-text search, for the `__search` lookup. Writes
    /// `to_tsvector(<col>) @@ plainto_tsquery(<p>)`, so the database
    /// picks the config from `default_text_search_config`.
    ///
    /// # Errors
    /// [`SqlError::OpNotSupportedInDialect`] on MySQL and SQLite.
    /// Their full-text search works differently enough that this
    /// shape has no meaning there.
    #[doc(hidden)]
    fn write_search(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
    ) -> Result<(), SqlError> {
        sql.push_str("to_tsvector(");
        sql.push_str(qualified_col);
        sql.push_str(") @@ plainto_tsquery(");
        sql.push_str(placeholder);
        sql.push(')');
        Ok(())
    }

    /// Array containment and overlap: `@>`, `<@` and `&&`. `op` is
    /// the operator itself, and the result is
    /// `<col> <op> <placeholder>`.
    ///
    /// # Errors
    /// `OpNotSupportedInDialect` when the dialect doesn't support
    /// PG array operators.
    #[doc(hidden)]
    fn write_array_op(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        op: &'static str,
    ) -> Result<(), SqlError> {
        sql.push_str(qualified_col);
        sql.push(' ');
        sql.push_str(op);
        sql.push(' ');
        sql.push_str(placeholder);
        Ok(())
    }

    /// Range operators: `@>`, `<@`, `&&`, `<<`, `>>` and `-|-`. `op`
    /// is the operator itself, and the result is
    /// `<col> <op> <placeholder>`.
    ///
    /// # Errors
    /// [`SqlError::OpNotSupportedInDialect`] on MySQL and SQLite,
    /// which have no range type.
    #[doc(hidden)]
    fn write_range_op(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        op: &'static str,
    ) -> Result<(), SqlError> {
        sql.push_str(qualified_col);
        sql.push(' ');
        sql.push_str(op);
        sql.push(' ');
        sql.push_str(placeholder);
        Ok(())
    }

    /// Null-safe equality. Postgres: `<col> IS [NOT] DISTINCT FROM <p>`.
    /// `distinct = true` means "not equal under null-safe semantics".
    #[doc(hidden)]
    fn write_null_safe_eq(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        distinct: bool,
    ) {
        sql.push_str(qualified_col);
        sql.push_str(if distinct {
            " IS DISTINCT FROM "
        } else {
            " IS NOT DISTINCT FROM "
        });
        sql.push_str(placeholder);
    }

    /// Write the placeholder of a bound JSON value. PG and SQLite take
    /// it as is; MySQL wraps it, since sqlx binds JSON as text.
    #[doc(hidden)]
    fn write_json_param(&self, sql: &mut String, placeholder: &str) {
        sql.push_str(placeholder);
    }

    /// Write `<lhs> = <p>` (`<>` when `ne`) for a bound JSON value at
    /// `placeholder`, and return `true`; `false` keeps the plain operator
    /// with [`Self::write_json_param`].
    #[doc(hidden)]
    fn write_json_eq(&self, _sql: &mut String, _lhs: &str, _placeholder: &str, _ne: bool) -> bool {
        false
    }

    /// Write the placeholder of a bound Decimal. SQLite wraps it, since
    /// sqlx binds it as text there.
    #[doc(hidden)]
    fn write_decimal_param(&self, sql: &mut String, placeholder: &str) {
        sql.push_str(placeholder);
    }

    /// JSON containment: `<col> @> <p>::jsonb` (Postgres) /
    /// `JSON_CONTAINS(<col>, <p>)` (MySQL) / `json_each` tests shaped by
    /// `value` (SQLite). `bind` adds a bind and returns its placeholder;
    /// call it in text order.
    #[doc(hidden)]
    fn write_json_contains(
        &self,
        sql: &mut String,
        qualified_col: &str,
        value: &serde_json::Value,
        bind: &mut dyn FnMut(SqlValue) -> String,
    ) {
        sql.push_str(qualified_col);
        sql.push_str(" @> ");
        sql.push_str(&bind(SqlValue::Json(value.clone())));
        sql.push_str("::jsonb");
    }

    /// The inverse of [`Self::write_json_contains`]:
    /// `<col> <@ <p>::jsonb` on Postgres, `JSON_CONTAINS(<p>, <col>)`
    /// on MySQL, with the arguments the other way round.
    #[doc(hidden)]
    fn write_json_contained_by(&self, sql: &mut String, qualified_col: &str, placeholder: &str) {
        sql.push_str(qualified_col);
        sql.push_str(" <@ ");
        sql.push_str(placeholder);
        sql.push_str("::jsonb");
    }

    /// Top-level JSON key existence: `<col> ? <p>` (Postgres) /
    /// `JSON_CONTAINS_PATH(<col>, 'one', CONCAT('$.', JSON_QUOTE(<p>)))` (MySQL).
    #[doc(hidden)]
    fn write_json_has_key(&self, sql: &mut String, qualified_col: &str, placeholder: &str) {
        sql.push_str(qualified_col);
        sql.push_str(" ? ");
        sql.push_str(placeholder);
    }

    /// True when the JSON value has **any** of these keys: Postgres'
    /// `?|` operator.
    #[doc(hidden)]
    fn write_json_has_any_keys(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholders: &[String],
    ) {
        write_pg_array_keys(sql, qualified_col, placeholders, " ?| ARRAY[");
    }

    /// True when the JSON value has **all** of these keys: Postgres'
    /// `?&` operator.
    #[doc(hidden)]
    fn write_json_has_all_keys(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholders: &[String],
    ) {
        write_pg_array_keys(sql, qualified_col, placeholders, " ?& ARRAY[");
    }

    /// Append this dialect's `ON CONFLICT` clause. `model` is the insert's
    /// table and `caller_set` the bound columns whose value the caller
    /// chose (a fresh generated id is left out): MySQL names its PK in the
    /// clause, and refuses a `DoUpdate` target that is not the only
    /// unique key a row can hit, since `ON DUPLICATE KEY UPDATE` fires on
    /// any unique key.
    ///
    /// # Errors
    /// [`SqlError::ConflictNotSupportedInDialect`] when the dialect
    /// cannot express the requested shape.
    #[doc(hidden)]
    fn write_conflict_clause(
        &self,
        sql: &mut String,
        model: &ModelSchema,
        caller_set: &[&str],
        conflict: &ConflictClause,
    ) -> Result<(), SqlError> {
        let _ = (sql, model, caller_set);
        let shape = match conflict {
            ConflictClause::DoNothing => "DO NOTHING",
            ConflictClause::DoUpdate { .. } => "DO UPDATE",
        };
        Err(SqlError::ConflictNotSupportedInDialect {
            shape,
            dialect: self.name(),
        })
    }

    // ---- Advisory locks ----
    //
    // The migration runner keeps concurrent runs apart with two
    // locks: a session one held while applying the pending list, and
    // a transaction one held while creating the ledger table. SQLite
    // needs no ledger lock, since it has a single writer.

    /// SQL that tries a session-scoped advisory lock without waiting and
    /// returns whether it was taken. The runner polls it on a connection
    /// outside the pool. `None` skips the lock.
    #[doc(hidden)]
    fn acquire_session_lock_sql(&self) -> Option<String> {
        None
    }

    /// SQL that releases the lock from
    /// [`Self::acquire_session_lock_sql`]. A failure here is logged,
    /// not returned: the migration's own error matters more.
    #[doc(hidden)]
    fn release_session_lock_sql(&self) -> Option<String> {
        None
    }

    /// SQL that takes a transaction-scoped advisory lock, released at
    /// COMMIT or ROLLBACK. It stops two processes from both passing
    /// `CREATE TABLE IF NOT EXISTS` for the ledger and then colliding.
    #[doc(hidden)]
    fn acquire_xact_lock_sql(&self) -> Option<String> {
        None
    }

    /// One statement setting `n` transaction-local settings, binds in pairs
    /// (name, value). `None` where there are none: MySQL user variables
    /// outlive the transaction on a pooled connection, SQLite has none.
    #[doc(hidden)]
    fn set_tx_settings_sql(&self, _n: usize) -> Option<String> {
        None
    }

    /// The suffix for a `SELECT` that locks its rows for a write until the
    /// transaction ends. `None` where there are no row locks (SQLite).
    #[doc(hidden)]
    fn update_lock_suffix(&self) -> Option<&'static str> {
        None
    }

    /// The column comment to splice into a `CREATE TABLE` column
    /// definition. Only MySQL writes one here; Postgres uses
    /// [`Self::column_comment_statement`] instead, and SQLite has no
    /// comments at all.
    ///
    /// An implementation must escape single quotes itself.
    #[doc(hidden)]
    fn write_inline_column_comment(&self, _comment: &str) -> Option<String> {
        None
    }

    /// The `GENERATED ALWAYS AS (…) STORED [NOT NULL]` after a generated
    /// column's type; every column-definition writer goes through it.
    #[doc(hidden)]
    fn write_generated_column(&self, sql: &mut String, expr: &str, nullable: bool) {
        sql.push_str(" GENERATED ALWAYS AS (");
        sql.push_str(expr);
        sql.push_str(") STORED");
        if !nullable {
            sql.push_str(" NOT NULL");
        }
    }

    /// A `COMMENT ON COLUMN` statement to run after `CREATE TABLE`.
    /// Only Postgres needs one; MySQL writes its comment inline in
    /// [`Self::write_inline_column_comment`].
    ///
    /// The runner calls this for every field that has a comment. An
    /// implementation must escape single quotes itself.
    #[doc(hidden)]
    fn column_comment_statement(
        &self,
        _table: TableTarget<'_>,
        _column: &str,
        _comment: &str,
    ) -> Option<String> {
        None
    }

    /// The table comment to splice into the `CREATE TABLE` trailer.
    /// [`Self::write_inline_column_comment`] for the whole table.
    #[doc(hidden)]
    fn write_inline_table_comment(&self, _comment: &str) -> Option<String> {
        None
    }

    /// A `COMMENT ON TABLE` statement to run after `CREATE TABLE`.
    /// [`Self::column_comment_statement`] for the whole table.
    #[doc(hidden)]
    fn table_comment_statement(&self, _table: TableTarget<'_>, _comment: &str) -> Option<String> {
        None
    }

    /// Set the comment on an existing table; `""` drops it. Defaults to
    /// [`Self::table_comment_statement`]; MySQL alters the table instead.
    /// A dialect that writes the comment inline must override it, or a change is a no-op.
    #[doc(hidden)]
    fn alter_table_comment_statement(
        &self,
        table: TableTarget<'_>,
        comment: &str,
    ) -> Option<String> {
        self.table_comment_statement(table, comment)
    }

    // ---- Server administration: tenant databases and logins ----
    // `None` / empty where the backend has no such object (SQLite).

    /// `CREATE DATABASE` for `db`, with `collation` where the backend
    /// takes one.
    #[doc(hidden)]
    fn create_database_sql(
        &self,
        _db: &DatabaseName,
        _collation: Option<&Collation>,
    ) -> Option<String> {
        None
    }

    /// `DROP DATABASE IF EXISTS` for `db`.
    #[doc(hidden)]
    fn drop_database_sql(&self, _db: &DatabaseName) -> Option<String> {
        None
    }

    /// Drop `db` even with sessions open, where the backend can.
    #[doc(hidden)]
    fn force_drop_database_sql(&self, _db: &DatabaseName) -> Option<String> {
        None
    }

    /// One row, one count: whether the server knows `collation`.
    #[doc(hidden)]
    fn collation_exists_sql(&self, _collation: &Collation) -> Option<CompiledStatement> {
        None
    }

    /// One row, one count: whether database `db` exists.
    #[doc(hidden)]
    fn database_exists_sql(&self, _db: &DatabaseName) -> Option<CompiledStatement> {
        None
    }

    /// The schema that names a connection's temp tables, where the backend
    /// has one; MySQL has none, so a temp table there is unqualified.
    #[doc(hidden)]
    fn temp_schema(&self) -> Option<&'static str> {
        None
    }

    /// Temp tables are dropped at COMMIT (`ON COMMIT DROP`), so they never
    /// outlive one transaction: safe behind a transaction-mode pooler.
    #[doc(hidden)]
    fn temp_tables_end_with_transaction(&self) -> bool {
        false
    }

    /// Drop the connection's temp tables `tables`, never a real table.
    #[doc(hidden)]
    fn drop_temp_tables_sql(&self, tables: &[&str]) -> Vec<String> {
        tables
            .iter()
            .map(|t| {
                let target = TableTarget::in_schema(self.temp_schema(), t);
                format!("DROP TABLE IF EXISTS {}", target.quoted(self))
            })
            .collect()
    }

    /// One row, one count: whether a real table `table` is in the current
    /// database, where an unqualified temp table of that name would hide it.
    #[doc(hidden)]
    fn real_table_exists_sql(&self, _table: &str) -> Option<CompiledStatement> {
        None
    }

    /// Refresh the planner's statistics for the temp table `table`, where
    /// they are not kept up by the server.
    #[doc(hidden)]
    fn analyze_temp_table_sql(&self, _table: &str) -> Option<String> {
        None
    }

    /// One row, two counts: sessions in database `db` whose application
    /// name is `tag`, and the others.
    #[doc(hidden)]
    fn database_sessions_sql(&self, _db: &str, _tag: &str) -> Option<CompiledStatement> {
        None
    }

    /// End the sessions in database `db` whose application name is `tag`.
    /// One row, one count.
    #[doc(hidden)]
    fn end_sessions_sql(&self, _db: &str, _tag: &str) -> Option<CompiledStatement> {
        None
    }

    /// Let new sessions into database `db`, or refuse them all, where the
    /// backend can: a drop then has no reconnect to race.
    #[doc(hidden)]
    fn allow_connections_sql(&self, _db: &str, _allow: bool) -> Option<String> {
        None
    }

    /// Zero rows when database `db` is absent, else one: whether it lets
    /// new sessions in. `None` where [`Self::allow_connections_sql`] is.
    #[doc(hidden)]
    fn database_allows_connections_sql(&self, _db: &str) -> Option<CompiledStatement> {
        None
    }

    /// One row, one text column: the server version.
    #[doc(hidden)]
    fn server_version_sql(&self) -> Option<&'static str> {
        None
    }

    /// One row, two text columns: the server's identity and database `db`
    /// (the current one when `None`), folded as the server compares names,
    /// so aliases of one server compare equal. `version` is
    /// [`Self::server_version_sql`]'s answer.
    #[doc(hidden)]
    fn database_identity_sql(
        &self,
        _version: &str,
        _db: Option<&str>,
    ) -> Option<CompiledStatement> {
        None
    }

    /// The current login's server-level rights. The row shape is the
    /// dialect's own; `tenancy::server_admin` reads it.
    #[doc(hidden)]
    fn login_privileges_sql(&self) -> Option<&'static str> {
        None
    }

    /// Rows of one text column: the session's grant lines, roles included.
    /// Read in place of [`Self::login_privileges_sql`] where present.
    #[doc(hidden)]
    fn login_grants_sql(&self) -> Option<&'static str> {
        None
    }

    /// One row, one text column: the current login (MySQL: `user@host`).
    #[doc(hidden)]
    fn current_account_sql(&self) -> Option<&'static str> {
        None
    }

    /// One row: user, database, and whether the current login may
    /// create schemas in the current database.
    #[doc(hidden)]
    fn schema_privileges_sql(&self) -> Option<&'static str> {
        None
    }

    /// One row, two integers: whether the server writes a binary log, and
    /// whether it lets a login without `SUPER` create triggers and
    /// functions anyway (MySQL's `log_bin_trust_function_creators`).
    #[doc(hidden)]
    fn binlog_routine_trust_sql(&self) -> Option<&'static str> {
        None
    }

    /// What an admin runs to give `account` the `rights`; `database` is
    /// where [`AdminRight::CreateSchema`] applies. Empty where nothing helps.
    #[doc(hidden)]
    fn grant_admin_rights_sql(
        &self,
        _account: &ServerAccount,
        _database: Option<&str>,
        _rights: &[AdminRight],
    ) -> Vec<String> {
        Vec::new()
    }

    /// Run on each admin connection before any DDL, so the emitted
    /// literals mean what the emitter assumed.
    #[doc(hidden)]
    fn admin_session_sql(&self) -> Option<&'static str> {
        None
    }

    /// Login DDL and grants; `None` where the backend has no logins
    /// (SQLite: each tenant is a file).
    #[cfg(feature = "tenancy")]
    #[doc(hidden)]
    #[allow(private_interfaces)] // sealed: only this crate's emitters
    fn logins(&self) -> Option<&dyn super::logins::LoginEmitter>;

    // ---- Compilation, always overridden ----

    /// Compile a `SelectQuery` for this dialect.
    ///
    /// # Errors
    /// [`SqlError`] when a filter's value does not suit its operator.
    fn compile_select(&self, query: &SelectQuery) -> Result<CompiledStatement, SqlError>;

    /// Compile an `InsertQuery` for this dialect.
    ///
    /// # Errors
    /// [`SqlError::EmptyInsert`] with no columns, or
    /// [`SqlError::InsertShapeMismatch`] when `columns` and `values`
    /// are different lengths.
    fn compile_insert(&self, query: &InsertQuery) -> Result<CompiledStatement, SqlError> {
        self.compile_insert_cow(Cow::Borrowed(query))
    }

    /// [`Self::compile_insert`] that moves an owned query's values.
    #[doc(hidden)]
    fn compile_insert_cow(
        &self,
        query: Cow<'_, InsertQuery>,
    ) -> Result<CompiledStatement, SqlError>;

    /// Compile a `BulkInsertQuery` into one statement with a VALUES
    /// tuple per row.
    ///
    /// # Errors
    /// [`SqlError::EmptyBulkInsert`] with no rows,
    /// [`SqlError::EmptyInsert`] when `columns` is empty and nothing
    /// is returned, or [`SqlError::InsertShapeMismatch`] when a row's
    /// length does not match `columns`.
    fn compile_bulk_insert(&self, query: &BulkInsertQuery) -> Result<CompiledStatement, SqlError> {
        self.compile_bulk_insert_cow(Cow::Borrowed(query))
    }

    /// [`Self::compile_bulk_insert`] that moves an owned query's values.
    #[doc(hidden)]
    fn compile_bulk_insert_cow(
        &self,
        query: Cow<'_, BulkInsertQuery>,
    ) -> Result<CompiledStatement, SqlError>;

    /// Compile an `UpdateQuery` for this dialect.
    ///
    /// # Errors
    /// [`SqlError::EmptyUpdateSet`] when `set` is empty, or a filter
    /// error from the WHERE clause.
    fn compile_update(&self, query: &UpdateQuery) -> Result<CompiledStatement, SqlError>;

    /// Compile an `InsertSelectQuery`: `INSERT INTO … SELECT …`.
    ///
    /// # Errors
    /// [`SqlError::EmptyInsert`] with no columns,
    /// [`SqlError::InsertShapeMismatch`] when the SELECT projects another
    /// number of columns, or an error from the SELECT.
    fn compile_insert_select(
        &self,
        query: &crate::core::InsertSelectQuery,
    ) -> Result<CompiledStatement, SqlError>;

    /// Compile a `DeleteQuery` for this dialect.
    ///
    /// # Errors
    /// [`SqlError`] for a bad filter in the WHERE clause.
    fn compile_delete(&self, query: &DeleteQuery) -> Result<CompiledStatement, SqlError>;

    /// Compile a `CountQuery` into `SELECT COUNT(*) … WHERE …`.
    ///
    /// # Errors
    /// [`SqlError`] for a bad filter in the WHERE clause.
    fn compile_count(&self, query: &CountQuery) -> Result<CompiledStatement, SqlError>;

    /// Compile an `AggregateQuery` into
    /// `SELECT … GROUP BY … HAVING …`.
    ///
    /// # Errors
    /// [`SqlError`] for a bad filter in WHERE or HAVING, or for empty
    /// `aggregates`.
    fn compile_aggregate(&self, query: &AggregateQuery) -> Result<CompiledStatement, SqlError>;

    /// Compile a `BulkUpdateQuery`, updating many rows from one
    /// inline VALUES list joined on the primary key.
    ///
    /// # Errors
    /// [`SqlError::EmptyBulkInsert`] with no rows,
    /// [`SqlError::EmptyUpdateSet`] with no columns, or
    /// [`SqlError::MissingPrimaryKey`] when the model has no PK.
    fn compile_bulk_update(&self, query: &BulkUpdateQuery) -> Result<CompiledStatement, SqlError> {
        self.compile_bulk_update_cow(Cow::Borrowed(query))
    }

    /// [`Self::compile_bulk_update`] that moves an owned query's values.
    #[doc(hidden)]
    fn compile_bulk_update_cow(
        &self,
        query: Cow<'_, BulkUpdateQuery>,
    ) -> Result<CompiledStatement, SqlError>;
}

#[cfg(all(test, feature = "sqlite"))]
mod base_table_tests {
    /// The predicate keeps tables and system-versioned tables, never views.
    #[tokio::test]
    async fn keeps_tables_and_system_versioned_only() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let sql = format!(
            "SELECT TABLE_TYPE FROM (SELECT 'BASE TABLE' AS TABLE_TYPE \
             UNION ALL SELECT 'SYSTEM VERSIONED' UNION ALL SELECT 'VIEW' \
             UNION ALL SELECT 'SEQUENCE') t WHERE {} ORDER BY 1",
            super::BASE_TABLE
        );
        let kept: Vec<(String,)> = crate::sql::raw_query_pool(&sql, Vec::new(), &pool)
            .await
            .unwrap();
        let kept: Vec<String> = kept.into_iter().map(|r| r.0).collect();
        assert_eq!(kept, ["BASE TABLE", "SYSTEM VERSIONED"]);
    }
}

#[cfg(test)]
mod quote_with_tests {
    #[test]
    fn doubles_every_embedded_quote() {
        assert_eq!(super::quote_with("col", '"'), "\"col\"");
        assert_eq!(super::quote_with("a\"b\"", '"'), "\"a\"\"b\"\"\"");
        assert_eq!(super::quote_with("\"", '"'), "\"\"\"\"");
        assert_eq!(super::quote_with("", '`'), "``");
    }
}

#[cfg(test)]
mod strip_pg_cast_tests {
    use super::strip_pg_cast;

    /// Only a cast at the very end is cut.
    #[test]
    fn strip_pg_cast_keeps_quoted_and_nested_colons() {
        assert_eq!(strip_pg_cast(r#"'{"a":1}'::jsonb"#), r#"'{"a":1}'"#);
        assert_eq!(strip_pg_cast("'a::b'::text"), "'a::b'");
        assert_eq!(strip_pg_cast("'it''s'::character varying"), "'it''s'");
        assert_eq!(strip_pg_cast("'1.5'::numeric(10,2)::text"), "'1.5'");
        assert_eq!(strip_pg_cast("'{}'::text[]"), "'{}'");
        for kept in [
            "(now() + '1 day'::interval)",
            "'a'::text || 'b'::text",
            "now()",
        ] {
            assert_eq!(strip_pg_cast(kept), kept);
        }
    }
}

#[cfg(test)]
mod bind_params_check_tests {
    use super::Dialect;
    use crate::core::SqlValue;
    use crate::sql::BindParams;
    use crate::sql::{MySql, Postgres, SqlError, Sqlite};

    fn refused(d: &dyn Dialect, v: SqlValue) -> Option<&'static str> {
        match BindParams::check(d, vec![SqlValue::I64(1), v]) {
            Ok(_) => None,
            Err(SqlError::ValueNotSupportedInDialect { value, dialect }) => {
                assert_eq!(dialect, d.name());
                Some(value)
            }
            Err(e) => panic!("wrong error: {e}"),
        }
    }

    #[test]
    fn every_pg_only_kind_is_refused_off_postgres() {
        let pg_only = [
            (SqlValue::Array(vec![SqlValue::I64(1)]), "array"),
            (SqlValue::RangeLiteral("[1,2)".into()), "range"),
            (SqlValue::HStore(vec![("k".into(), None)]), "hstore"),
            (SqlValue::Vector(vec![1.0]), "vector"),
            (
                SqlValue::Geometry {
                    x: 1.0,
                    y: 2.0,
                    srid: 4326,
                },
                "geometry",
            ),
        ];
        for (v, kind) in pg_only {
            assert_eq!(refused(&MySql, v.clone()), Some(kind));
            assert_eq!(refused(&Sqlite, v.clone()), Some(kind));
            assert_eq!(refused(&Postgres, v), None);
        }
    }

    /// The writer expands a `List`; bound raw, every backend's arm panics.
    #[test]
    fn a_list_is_refused_everywhere() {
        let d: [&dyn Dialect; 3] = [&Postgres, &MySql, &Sqlite];
        for d in d {
            let list = SqlValue::List(vec![SqlValue::I64(1)]);
            assert_eq!(refused(d, list), Some("list"), "{}", d.name());
            // Off Postgres the PG-only item is the clearer name.
            let inner = if d.kind() == super::DialectKind::Postgres {
                "list"
            } else {
                "array"
            };
            let list = SqlValue::List(vec![SqlValue::Array(vec![])]);
            assert_eq!(refused(d, list), Some(inner), "{}", d.name());
            assert_eq!(refused(d, SqlValue::String("x".into())), None);
        }
    }

    /// Postgres binds typed arrays of a few element types; others are refused.
    #[test]
    fn a_postgres_array_of_an_unbindable_element_is_refused() {
        let floats = SqlValue::Array(vec![SqlValue::F64(1.0)]);
        assert_eq!(refused(&Postgres, floats), Some("array element"));
        for ok in [vec![], vec![SqlValue::I32(1)], vec![SqlValue::Bool(true)]] {
            assert_eq!(refused(&Postgres, SqlValue::Array(ok)), None);
        }
    }

    /// A typed PG array binds one element type, so a mixed one is refused.
    #[test]
    fn a_postgres_array_of_mixed_elements_is_refused() {
        let (i, s, null) = (
            SqlValue::I64(1),
            SqlValue::String("a".into()),
            SqlValue::Null,
        );
        let mixed = SqlValue::Array(vec![i.clone(), s.clone()]);
        assert_eq!(refused(&Postgres, mixed), Some("mixed array"));
        let behind_null = SqlValue::Array(vec![null.clone(), s, i.clone()]);
        assert_eq!(refused(&Postgres, behind_null), Some("mixed array"));
        let i32_then_i64 = SqlValue::Array(vec![SqlValue::I32(1), i.clone()]);
        assert_eq!(refused(&Postgres, i32_then_i64), Some("mixed array"));
        assert_eq!(
            refused(&Postgres, SqlValue::Array(vec![i.clone(), null.clone(), i])),
            None
        );
        assert_eq!(refused(&Postgres, SqlValue::Array(Vec::new())), None);
        // No element names the type; PG would get an int4[] for any column.
        let all_null = SqlValue::Array(vec![null.clone(), null]);
        assert_eq!(refused(&Postgres, all_null), Some("all-NULL array"));
    }
}
