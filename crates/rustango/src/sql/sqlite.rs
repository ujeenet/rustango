//! The SQLite 3.35+ dialect: ANSI double-quoted identifiers, `?`
//! placeholders, `INTEGER PRIMARY KEY AUTOINCREMENT` for an `Auto<T>`
//! PK, and `RETURNING`. SQLite has no boolean, json, uuid or datetime
//! type, so those all become TEXT or INTEGER.
//!
//! A few operators translate: `ILIKE` becomes
//! `LOWER(col) LIKE LOWER(?)`, `IS DISTINCT FROM` becomes `IS`, and
//! JSON containment becomes `json_each` tests. The other JSONB operators
//! do not translate, so a query using one gets
//! [`SqlError::OpNotSupportedInDialect`].

use std::borrow::Cow;

use crate::core::{
    AggregateQuery, BulkInsertQuery, BulkUpdateQuery, ConflictClause, CountQuery, DeleteQuery,
    FieldType, InsertQuery, ModelSchema, Op, SelectQuery, SqlValue, UpdateQuery,
};

use super::dialect::{datetime_bucket_mask, ListBind};
use super::writers::{
    write_aggregate, write_bulk_insert, write_bulk_update_sqlite, write_count, write_delete,
    write_insert, write_insert_select, write_select, write_update, Sql,
};
use super::{CompiledStatement, Dialect, DialectKind, SqlError, TableTarget};
use crate::core::{DateKind, WeekStart};
use crate::query::DateTimeKind;

/// Copy what it can of the WAL into the database, taking no write lock.
#[cfg(feature = "sqlite")]
pub(crate) const WAL_CHECKPOINT_PASSIVE_SQL: &str = "PRAGMA wal_checkpoint(PASSIVE)";
/// Copy all of the WAL and truncate it; holds writers back until the busy timeout.
#[cfg(feature = "sqlite")]
pub(crate) const WAL_CHECKPOINT_TRUNCATE_SQL: &str = "PRAGMA wal_checkpoint(TRUNCATE)";
/// Goes in front of a statement: gives no row, but makes the connection load the tables as they are.
pub(crate) const LOAD_CATALOG_SQL: &str = "SELECT 1 FROM sqlite_schema LIMIT 0; ";
#[cfg(feature = "sqlite")]
pub(crate) const JOURNAL_MODE_SQL: &str = "PRAGMA journal_mode";
#[cfg(feature = "sqlite")]
pub(crate) const LOCKING_MODE_SQL: &str = "PRAGMA locking_mode";
/// `journal_size_limit` under WAL, and the size past which the checkpoint truncates.
#[cfg(feature = "sqlite")]
pub(crate) const WAL_SIZE_LIMIT: u64 = 64 << 20;

/// The `strftime` format for the one text shape a SQLite datetime
/// column may hold.
///
/// **SQLite has no datetime type.** A `DateTime<Utc>` column is TEXT
/// and compares as text, so the stored spelling is part of the
/// contract. Two shapes in one column and both `<` and `ORDER BY`
/// give wrong answers.
///
/// This matches what sqlx writes, which is the side that cannot
/// change. `CURRENT_TIMESTAMP` does not: it writes
/// `YYYY-MM-DD HH:MM:SS`, and a space sorts below the `T` in the
/// RFC3339 that sqlx binds, so `WHERE col < ?` was true for every
/// row and a cursor returned its first page forever.
///
/// sqlx's own width varies, emitting 0, 3, 6 or 9 fractional digits,
/// but the family still sorts correctly. `+` sorts below `.` and
/// below every digit, so no fraction comes before any fraction, and
/// a short fraction before a longer one that extends it.
///
/// SQLite's `%f` is `SS.SSS`, so the literal `000` pads its
/// milliseconds out to the six digits this format wants. A DEFAULT
/// therefore has millisecond resolution, SQLite's own limit here,
/// while still sorting against binds of any precision.
pub(crate) const SQLITE_DATETIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%f000+00:00";

/// [`SQLITE_DATETIME_FORMAT`] spelled for chrono instead of SQLite's
/// `strftime`.
///
/// Two strings are needed because the engines disagree on syntax:
/// SQLite's `%f` means seconds plus milliseconds, while chrono's `%S`
/// is seconds alone and `%.6f` is a dot plus six digits. They must
/// produce identical bytes for the same instant, which
/// `the_two_format_spellings_agree` checks.
///
/// **The fixed width is the point.** Left to itself, sqlx emits 0, 3,
/// 6 or 9 fractional digits depending on the value, so the same
/// instant can have two spellings. Equality then finds nothing and
/// `>` finds the row itself, which is how a cursor stops advancing.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) const SQLITE_DATETIME_CHRONO: &str = "%Y-%m-%dT%H:%M:%S%.6f+00:00";

/// Encode a timestamp the one way a SQLite datetime column may hold
/// it. Every write goes through here, so the bind path and the DDL
/// default cannot drift apart.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) fn encode_datetime(d: chrono::DateTime<chrono::Utc>) -> String {
    d.format(SQLITE_DATETIME_CHRONO).to_string()
}

/// A `GLOB` pattern matching [`SQLITE_DATETIME_FORMAT`]'s output and
/// nothing else, so a migration sweep can ask whether a value is
/// already in the canonical shape.
///
/// It has to test the shape rather than round-trip through
/// `strftime`. SQLite's `%f` is milliseconds while the bind path
/// writes microseconds, so `strftime(FMT, col)` is not the identity:
/// `.413681` comes back as `.414000`. A sweep keyed on that would
/// rewrite nearly every correct row, rounding each one forward.
///
/// `?` matches one character and `[0-9]` a digit, so the pattern is
/// exact: the date, `T`, the time, six fraction digits and `+00:00`.
pub(crate) const SQLITE_CANONICAL_GLOB: &str =
    "[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9].[0-9][0-9][0-9][0-9][0-9][0-9]+00:00";

/// A random v4 UUID as 16 bytes, the form sqlx binds a `Uuid` in. `unhex`
/// needs SQLite 3.41+ (the bundled one is newer).
pub(crate) const SQLITE_UUID_V4: &str =
    "(unhex(hex(randomblob(6)) || '4' || substr(hex(randomblob(2)), 2) \
     || substr('89AB', 1 + (abs(random()) % 4), 1) || substr(hex(randomblob(8)), 2)))";

/// `true` for a DEFAULT meaning "the current time", which SQLite renders
/// as a non-constant expression.
pub(crate) fn is_now_expr(expr: &str) -> bool {
    matches!(
        expr.trim(),
        "now()" | "NOW()" | "current_timestamp" | "CURRENT_TIMESTAMP"
    )
}

/// The `SQLite` 3.35+ dialect. Stateless; construct with `Sqlite`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Sqlite;

/// The singleton [`Sqlite`] dialect, which
/// [`crate::sql::Pool::dialect`] hands back for a SQLite pool.
#[cfg(feature = "sqlite")]
pub static DIALECT: &Sqlite = &Sqlite;

/// The test that the `(type, value)` row `rq_json_<depth>` contains `v`.
/// The plain values of one object or array share a bind; each object or
/// array inside takes a nested `EXISTS`.
fn write_json_holds(
    sql: &mut String,
    depth: usize,
    v: &serde_json::Value,
    bind: &mut dyn FnMut(SqlValue) -> String,
) {
    use serde_json::Value;
    let nests = |v: &Value| v.is_object() || v.is_array();
    let (is, plain, inner): (_, Option<Value>, Vec<(Option<&String>, &Value)>) = match v {
        Value::Object(map) => {
            let plain: serde_json::Map<_, _> = map
                .iter()
                .filter(|(_, v)| !nests(v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let inner = map.iter().filter(|(_, v)| nests(v));
            (
                "= 'object'",
                (!plain.is_empty()).then_some(Value::Object(plain)),
                inner.map(|(k, v)| (Some(k), v)).collect(),
            )
        }
        Value::Array(items) => {
            let plain: Vec<_> = items.iter().filter(|v| !nests(v)).cloned().collect();
            let inner = items.iter().filter(|v| nests(v));
            (
                "= 'array'",
                (!plain.is_empty()).then_some(Value::Array(plain)),
                inner.map(|v| (None, v)).collect(),
            )
        }
        // A lone value is held by an equal one, or by an array it is in.
        _ => ("<> 'object'", Some(v.clone()), Vec::new()),
    };
    let row = format!("rq_json_{depth}");
    // `json_each` raises on text that is no JSON, so other types give no rows.
    let rows = format!("json_each(CASE WHEN {row}.type {is} THEN {row}.value END)");
    sql.push_str(&format!("{row}.type {is}"));
    if let Some(plain) = plain {
        let same_key = if plain.is_object() {
            "t.key = w.key AND "
        } else {
            ""
        };
        let p = bind(SqlValue::Json(plain));
        sql.push_str(&format!(
            " AND NOT EXISTS (SELECT 1 FROM json_each({p}) AS w WHERE NOT EXISTS (\
             SELECT 1 FROM {rows} AS t WHERE {same_key}t.value IS w.value \
             AND (t.type = w.type OR (t.type IN ('integer', 'real') \
             AND w.type IN ('integer', 'real')))))"
        ));
    }
    for (key, v) in inner {
        let next = depth + 1;
        sql.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM {rows} AS rq_json_{next} WHERE "
        ));
        if let Some(key) = key {
            let p = bind(SqlValue::String(key.clone()));
            sql.push_str(&format!("rq_json_{next}.key = {p} AND "));
        }
        write_json_holds(sql, next, v, bind);
        sql.push(')');
    }
}

impl super::dialect::sealed::Sealed for Sqlite {}

impl Dialect for Sqlite {
    /// A SQLite tenant is a file: no logins to make.
    #[cfg(feature = "tenancy")]
    #[allow(private_interfaces)]
    fn logins(&self) -> Option<&dyn super::logins::LoginEmitter> {
        None
    }

    fn temp_schema(&self) -> Option<&'static str> {
        Some("temp")
    }

    fn kind(&self) -> DialectKind {
        DialectKind::Sqlite
    }

    fn column_types_sql(&self) -> &'static str {
        "SELECT name, type FROM pragma_table_info(?)"
    }

    fn index_names_sql(&self) -> &'static str {
        "SELECT name FROM pragma_index_list(?)"
    }

    /// SQLite's grammar has no bare `OFFSET`; `LIMIT -1` means no limit.
    fn date_bucket_sql(&self, kind: DateKind, col: &str, offset_secs: i32) -> String {
        // The shift goes on every read of the time.
        let col = match offset_secs {
            0 => col.to_owned(),
            n => format!("{col}, '{n:+} seconds'"),
        };
        match kind {
            DateKind::Year => format!("date(strftime('%Y-01-01', {col}))"),
            DateKind::Quarter => format!(
                "date({col}, 'start of month', printf('-%d months', \
                 (CAST(strftime('%m', {col}) AS INTEGER) - 1) % 3))"
            ),
            DateKind::Month => format!("date(strftime('%Y-%m-01', {col}))"),
            DateKind::Week(WeekStart::Monday) => format!("date({col}, '-6 days', 'weekday 1')"),
            DateKind::Week(WeekStart::Sunday) => format!("date({col}, '-6 days', 'weekday 0')"),
            DateKind::Day => format!("date({col})"),
        }
    }

    fn datetime_bucket_sql(&self, kind: DateTimeKind, col: &str, _utc: bool) -> String {
        let fmt = datetime_bucket_mask(kind, "%M", "%S");
        format!("strftime('{fmt}', {col})")
    }

    fn offset_without_limit_clause(&self) -> Option<&'static str> {
        Some(" LIMIT -1")
    }

    // SQLite uses the trait defaults for quoting and placeholders.

    fn unique_columns_sql(&self) -> Option<&'static str> {
        Some(
            "SELECT MIN(ii.name) FROM pragma_index_list(?) il, pragma_index_info(il.name) ii \
             WHERE il.\"unique\" = 1 AND il.origin <> 'pk' AND il.partial = 0 \
             GROUP BY il.name HAVING COUNT(*) = 1 AND MIN(ii.name) IS NOT NULL",
        )
    }

    fn fk_delete_actions_sql(&self) -> Option<&'static str> {
        Some(
            "SELECT MIN(f.\"from\"), MIN(f.on_delete) FROM pragma_foreign_key_list(?) f \
             GROUP BY f.id HAVING COUNT(*) = 1",
        )
    }

    /// A write transaction on the runner's lock file; BUSY means held.
    fn acquire_session_lock_sql(&self) -> Option<String> {
        Some("BEGIN IMMEDIATE".into())
    }

    fn release_session_lock_sql(&self) -> Option<String> {
        Some("ROLLBACK".into())
    }

    fn serial_type(&self, field_type: FieldType) -> &'static str {
        // `INTEGER PRIMARY KEY AUTOINCREMENT` must stay one phrase:
        // the rowid alias only works with PRIMARY KEY in the type
        // itself. `serial_type_includes_primary_key` below stops the
        // DDL writer adding its own.
        //
        // SQLite stores every integer the same way, so I32 and I64
        // get the same string.
        let _ = field_type;
        "INTEGER PRIMARY KEY AUTOINCREMENT"
    }

    fn serial_type_includes_primary_key(&self) -> bool {
        true
    }

    /// `INTEGER PRIMARY KEY` is the rowid, which skips a DEFAULT.
    /// Any other spelling keeps INTEGER affinity and honours it.
    fn defaulted_integer_pk_type(&self) -> Option<&'static str> {
        Some("BIGINT")
    }

    /// SQLite has no `ALTER TABLE … ADD CONSTRAINT` at all, so every
    /// foreign key has to go inside its `CREATE TABLE`.
    fn inline_fks_in_create_table(&self) -> bool {
        true
    }

    fn alters_by_rebuild(&self) -> bool {
        true
    }

    /// SQLite has no `ALTER TABLE … DROP CONSTRAINT`, so there is no
    /// statement to return. Rebuild the table without the constraint
    /// instead.
    fn drop_check_constraint_sql(&self, _table: TableTarget<'_>, _name: &str) -> Option<String> {
        None
    }

    /// As [`Sqlite::drop_check_constraint_sql`]: rebuilding the table
    /// is the only way.
    ///
    /// Naming the constraint would not help. There is no statement to
    /// name, whether or not the emitter gave the key a name.
    fn drop_foreign_key_sql(&self, _table: TableTarget<'_>, _name: &str) -> Option<String> {
        None
    }

    /// A unique index: SQLite has no `ADD CONSTRAINT`, and refuses
    /// `ADD COLUMN … UNIQUE`.
    fn add_unique_constraint_sql(
        &self,
        table: TableTarget<'_>,
        name: &str,
        column: &str,
    ) -> String {
        format!(
            "CREATE UNIQUE INDEX {} ON {} ({})",
            self.quote_ident(name),
            table.quoted(self),
            self.quote_ident(column)
        )
    }

    /// `SQLITE_MAX_VARIABLE_NUMBER`, which is 32766 since SQLite 3.32
    /// and 999 before it. sqlx bundles a modern build. This is half
    /// Postgres' limit, so batches chunk at half the size.
    fn max_bind_params(&self) -> usize {
        32766
    }

    /// No `DEFAULT` in VALUES; NULL makes an `INTEGER PRIMARY KEY` pick its rowid.
    fn default_pk_cell(&self, pk: &crate::core::FieldSchema) -> &'static str {
        if matches!(pk.ty, FieldType::I16 | FieldType::I32 | FieldType::I64) {
            "NULL"
        } else {
            "DEFAULT"
        }
    }

    fn supports_returning(&self) -> bool {
        // SQLite 3.35+. The runtime version is not checked, so an
        // older SQLite gives a parse error and must be upgraded.
        true
    }

    fn binds_pg_only_values(&self) -> bool {
        false
    }

    // A `Uuid` binds as a 16-byte BLOB here, which a JSON string never equals.
    fn list_bind(&self, first: &crate::core::SqlValue) -> Option<ListBind> {
        use crate::core::SqlValue as V;
        matches!(
            first,
            V::I16(_) | V::I32(_) | V::I64(_) | V::String(_) | V::Bool(_)
        )
        .then_some(ListBind::Json)
    }

    /// UTC, in the shape every write path stores, so text compares sort.
    fn utc_now_sql(&self) -> String {
        format!("strftime('{SQLITE_DATETIME_FORMAT}','now')")
    }

    fn utc_now_plus_secs_sql(&self, secs: &str) -> String {
        format!("strftime('{SQLITE_DATETIME_FORMAT}','now',({secs}) || ' seconds')")
    }

    /// No `ALTER COLUMN`: the table is rebuilt.
    fn alter_default_clause(&self, _default: Option<&str>, _nullable: bool) -> Option<String> {
        None
    }

    /// Translate a Postgres `DEFAULT` expression into SQLite's
    /// spelling.
    ///
    /// - `now()` becomes a `strftime` call in
    ///   [`SQLITE_DATETIME_FORMAT`], **not** `CURRENT_TIMESTAMP`,
    ///   whose output does not sort against the values the bind path
    ///   writes. The parentheses are required: SQLite accepts a
    ///   non-constant DEFAULT only as an expression.
    /// - `gen_random_uuid()` becomes [`SQLITE_UUID_V4`].
    /// - `'<lit>'::<type>` becomes `'<lit>'`, since SQLite has no
    ///   `::` cast and the bare literal is already right.
    /// - Everything else passes through. `ty` and `max_length` are
    ///   ignored: SQLite takes a literal default on any column.
    fn translate_default_expr(&self, expr: &str, _ty: &str, _max_length: Option<u32>) -> String {
        let trimmed = expr.trim();
        if is_now_expr(trimmed) {
            return format!("(strftime('{SQLITE_DATETIME_FORMAT}','now'))");
        }
        if super::dialect::is_uuid_expr(trimmed) {
            return SQLITE_UUID_V4.to_owned();
        }
        // Strip a Postgres `::<type>` cast, so `'[]'::jsonb` becomes
        // `'[]'`. `::` cannot appear inside a quoted literal, so
        // searching from the right is safe for the defaults the
        // derive emits.
        if let Some(idx) = trimmed.rfind("::") {
            // Only strip when what follows is a bare identifier, so
            // an expression holding `::` elsewhere survives.
            let suffix = &trimmed[idx + 2..];
            if !suffix.is_empty()
                && suffix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return trimmed[..idx].to_owned();
            }
        }
        expr.to_owned()
    }

    /// SQLite has no `BOOLEAN`; it stores 1 and 0 as integers, so
    /// emit those and match how the value is stored.
    fn bool_literal(&self, b: bool) -> &'static str {
        if b {
            "1"
        } else {
            "0"
        }
    }

    fn cast_aggregate_to_int(&self, expr: &str) -> String {
        // SQLite has no `BIGINT`, so cast to `INTEGER`.
        format!("CAST({expr} AS INTEGER)")
    }

    fn cast_aggregate_to_float(&self, expr: &str) -> String {
        // SQLite uses `REAL` for floating-point.
        format!("CAST({expr} AS REAL)")
    }

    /// SQLite has no `USING` clause; every index is a btree.
    fn index_method_clause(&self, _method: &str) -> String {
        String::new()
    }

    /// JSON is text, so `=` would compare key order and `1` vs `1.0`. Both
    /// sides' json_tree rows must match, numbers as one type; each is
    /// written once, so positional binds keep their order.
    fn write_json_eq(&self, sql: &mut String, lhs: &str, placeholder: &str, ne: bool) -> bool {
        let rows = |of: &str| {
            format!(
                "SELECT fullkey, CASE WHEN type IN ('integer', 'real') THEN 'number' \
                 ELSE type END, atom FROM json_tree({of})"
            )
        };
        let (l, r) = (rows("rq_json_l"), rows("rq_json_r"));
        if ne {
            sql.push_str("NOT ");
        }
        sql.push_str(&format!(
            "(SELECT CASE WHEN rq_json_l IS NULL THEN NULL ELSE \
             NOT EXISTS ({l} EXCEPT {r}) AND NOT EXISTS ({r} EXCEPT {l}) END \
             FROM (SELECT {lhs} AS rq_json_l, {placeholder} AS rq_json_r))"
        ));
        true
    }

    /// One test per object or array of `value`, as `@>` on Postgres. The
    /// column is written once, so its own binds are not repeated; NULL stays
    /// NULL and invalid JSON contains nothing.
    fn write_json_contains(
        &self,
        sql: &mut String,
        qualified_col: &str,
        value: &serde_json::Value,
        bind: &mut dyn FnMut(SqlValue) -> String,
    ) {
        // The test sits in the ON: its binds must come behind the column's.
        // `json_type` raises on invalid JSON, and CASE is evaluated lazily.
        sql.push_str(&format!(
            "(SELECT CASE WHEN rq_json_0.value IS NOT NULL \
             THEN rq_json_hit.hit IS NOT NULL END \
             FROM (SELECT rq_json_v AS value, CASE WHEN json_valid(rq_json_v) \
             THEN json_type(rq_json_v) END AS type \
             FROM (SELECT {qualified_col} AS rq_json_v)) AS rq_json_0 \
             LEFT JOIN (SELECT 1 AS hit) AS rq_json_hit ON "
        ));
        write_json_holds(sql, 0, value, bind);
        sql.push(')');
    }

    /// A Decimal binds as text, and text sorts above every number in an
    /// expression with no affinity such as `SUM(x)` or `x * 2`.
    fn write_decimal_param(&self, sql: &mut String, placeholder: &str) {
        sql.push_str("CAST(");
        sql.push_str(placeholder);
        sql.push_str(" AS NUMERIC)");
    }

    /// A SQLite CAST target is an affinity name: `INTEGER`, `REAL`,
    /// `TEXT`, `NUMERIC` or `BLOB`. Datetimes, UUIDs and JSON are
    /// stored as TEXT, so they cast through TEXT.
    fn cast_type(&self, ty: FieldType) -> Option<&'static str> {
        Some(match ty {
            FieldType::I16 | FieldType::I32 | FieldType::I64 | FieldType::Bool => "INTEGER",
            FieldType::F32 | FieldType::F64 => "REAL",
            FieldType::String
            | FieldType::DateTime
            | FieldType::Date
            | FieldType::Time
            | FieldType::Uuid
            | FieldType::Json => "TEXT",
            FieldType::Decimal => "NUMERIC",
            FieldType::Binary => "BLOB",
            // These are all Postgres-only types with no SQLite
            // equivalent, so they fall back to TEXT.
            FieldType::Array(_) => "TEXT",
            FieldType::Range(_) => "TEXT",
            FieldType::HStore => "TEXT",
            FieldType::Vector(_) => "TEXT",
            FieldType::Geometry(_) => "TEXT",
        })
    }

    /// The `CREATE TABLE` column type, picked from SQLite's five
    /// storage affinities: INTEGER, REAL, TEXT, NUMERIC and BLOB.
    /// A bool is an integer, and a datetime, UUID or JSON value is
    /// text, which is how sqlx round-trips each of them.
    fn column_type(&self, ty: FieldType, max_length: Option<u32>) -> String {
        let _ = max_length; // SQLite puts no length limit on TEXT
        match ty {
            FieldType::I16 | FieldType::I32 | FieldType::I64 => "INTEGER".into(),
            FieldType::F32 | FieldType::F64 => "REAL".into(),
            FieldType::Bool => "INTEGER".into(),
            FieldType::String
            | FieldType::DateTime
            | FieldType::Date
            | FieldType::Time
            | FieldType::Uuid
            | FieldType::Json => "TEXT".into(),
            // `NUMERIC` keeps exact arithmetic: SQLite holds a small
            // value as an integer and a larger one as text.
            FieldType::Decimal => "NUMERIC".into(),
            FieldType::Binary => "BLOB".into(),
            // These are all Postgres-only types with no SQLite
            // equivalent, so the column is TEXT and the bind and
            // decode paths reject them.
            FieldType::Array(_) => "TEXT".into(),
            FieldType::Range(_) => "TEXT".into(),
            FieldType::HStore => "TEXT".into(),
            FieldType::Vector(_) => "TEXT".into(),
            FieldType::Geometry(_) => "TEXT".into(),
        }
    }

    // `COLLATE NOCASE` is built in and makes `=`, `LIKE` and
    // `ORDER BY` case-insensitive with no extension. The collation
    // carries into expressions over the column.
    fn ci_text_type(&self, _max_length: Option<u32>) -> String {
        "TEXT COLLATE NOCASE".to_owned()
    }

    fn supports_op(&self, op: Op) -> bool {
        // SQLite handles every operator lowered below. These JSONB
        // operators are not translated into json1 function calls, so
        // they report "not supported" instead.
        !matches!(
            op,
            Op::JsonContainedBy | Op::JsonHasKey | Op::JsonHasAnyKey | Op::JsonHasAllKeys
        )
    }

    /// SQLite has no `ILIKE`, so write
    /// `LOWER(<col>) LIKE LOWER(<placeholder>)`. That folds ASCII
    /// only; other alphabets need the ICU extension.
    fn write_ilike(&self, sql: &mut String, qualified_col: &str, placeholder: &str, negated: bool) {
        if negated {
            sql.push_str("NOT (");
        }
        sql.push_str("LOWER(");
        sql.push_str(qualified_col);
        sql.push_str(") LIKE LOWER(");
        sql.push_str(placeholder);
        sql.push(')');
        if negated {
            sql.push(')');
        }
    }

    /// sqlx stores a UUID as a 16-byte blob, which `LIKE` never matches,
    /// so it is matched in its dashed lowercase text form, as Postgres
    /// prints it.
    fn like_operand(&self, qualified_col: &str, ty: Option<FieldType>) -> String {
        if ty != Some(FieldType::Uuid) {
            return qualified_col.to_owned();
        }
        let h = format!("lower(hex({qualified_col}))");
        format!(
            "CASE typeof({qualified_col}) WHEN 'blob' THEN substr({h}, 1, 8) || '-' || \
             substr({h}, 9, 4) || '-' || substr({h}, 13, 4) || '-' || substr({h}, 17, 4) \
             || '-' || substr({h}, 21) ELSE {qualified_col} END"
        )
    }

    /// SQLite's `REGEXP` calls a `regexp(pattern, value)` function
    /// that **you must register**. sqlx does not by default: turn on
    /// its `regexp` feature and use `.with_regexp()`, or register
    /// your own. Without one the query parses but fails at run time
    /// with `no such function: REGEXP`.
    ///
    /// The case-insensitive form prefixes the pattern with `(?i)`.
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
        // Lowering the pattern would turn `\D` into `\d`.
        if case_sensitive {
            sql.push_str(placeholder);
        } else {
            sql.push_str("('(?i)' || ");
            sql.push_str(placeholder);
            sql.push(')');
        }
    }

    /// SQLite has no trigram operators, so reject the query here
    /// rather than let the driver fail on it later.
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
            dialect: "sqlite",
        })
    }

    /// SQLite's full-text search lives in FTS5 virtual tables, whose
    /// `MATCH` needs the column to sit on a shadow table. That is a
    /// different schema, so the Postgres shape cannot be translated.
    /// Query the FTS5 table with a raw predicate instead.
    fn write_search(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: "search (__search) — full-text search shape is Postgres-only; \
                 use SQLite FTS5 `<fts5_table> MATCH ?` via a raw predicate",
            dialect: "sqlite",
        })
    }

    /// SQLite has no array type, so reject every array operator.
    fn write_array_op(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
        _op: &'static str,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: "array operators (@>, <@, &&) — PG ArrayField is Postgres-only; \
                 use JSON-stored arrays + JSON1 functions on SQLite",
            dialect: "sqlite",
        })
    }

    /// SQLite has no range type, so reject every range operator.
    fn write_range_op(
        &self,
        _sql: &mut String,
        _qualified_col: &str,
        _placeholder: &str,
        _op: &'static str,
    ) -> Result<(), super::SqlError> {
        Err(super::SqlError::OpNotSupportedInDialect {
            op: "range operators (@>, <@, &&, <<, >>, -|-) — PG RangeField is Postgres-only; \
                 store lo/hi as separate columns on SQLite",
            dialect: "sqlite",
        })
    }

    /// SQLite's `IS` and `IS NOT` are null-safe comparisons, with
    /// the same meaning as Postgres' `IS [NOT] DISTINCT FROM`.
    fn write_null_safe_eq(
        &self,
        sql: &mut String,
        qualified_col: &str,
        placeholder: &str,
        distinct: bool,
    ) {
        sql.push_str(qualified_col);
        sql.push_str(if distinct { " IS NOT " } else { " IS " });
        sql.push_str(placeholder);
    }

    /// SQLite takes the same `ON CONFLICT … DO NOTHING | DO UPDATE`
    /// shape as Postgres, so this mirrors the Postgres writer.
    fn write_conflict_clause(
        &self,
        sql: &mut String,
        _model: &ModelSchema,
        _columns: &[&str],
        conflict: &ConflictClause,
    ) -> Result<(), SqlError> {
        match conflict {
            ConflictClause::DoNothing => {
                sql.push_str(" ON CONFLICT DO NOTHING");
            }
            ConflictClause::DoUpdate {
                target,
                update_columns,
            } => {
                sql.push_str(" ON CONFLICT (");
                let mut first = true;
                for col in target {
                    if !first {
                        sql.push_str(", ");
                    }
                    first = false;
                    write_sqlite_ident(sql, col);
                }
                sql.push_str(") DO UPDATE SET ");
                let mut first = true;
                for col in update_columns {
                    if !first {
                        sql.push_str(", ");
                    }
                    first = false;
                    write_sqlite_ident(sql, col);
                    sql.push_str(" = excluded.");
                    write_sqlite_ident(sql, col);
                }
            }
        }
        Ok(())
    }

    // ---- compilation: thin shells over `writers::*` ----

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
        let mut b = Sql::new(self);
        write_insert(&mut b, query)?;
        b.finish()
    }

    fn compile_bulk_insert_cow(
        &self,
        query: Cow<'_, BulkInsertQuery>,
    ) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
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

    fn compile_bulk_update_cow(
        &self,
        query: Cow<'_, BulkUpdateQuery>,
    ) -> Result<CompiledStatement, SqlError> {
        // SQLite's UPDATE … FROM rejects Postgres' column-list
        // alias on inline VALUES, so use the CTE form instead.
        let mut b = Sql::new(self);
        write_bulk_update_sqlite(&mut b, query)?;
        b.finish()
    }

    fn compile_delete(&self, query: &DeleteQuery) -> Result<CompiledStatement, SqlError> {
        let mut b = Sql::new(self);
        write_delete(&mut b, query)?;
        b.finish()
    }
}

/// Write a quoted identifier, doubling any embedded quote. It writes
/// in place so the conflict-clause writer allocates no string.
fn write_sqlite_ident(sql: &mut String, name: &str) {
    sql.push('"');
    for c in name.chars() {
        if c == '"' {
            sql.push('"');
        }
        sql.push(c);
    }
    sql.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SqlValue;

    #[test]
    fn name_is_sqlite() {
        assert_eq!(Sqlite.name(), "sqlite");
    }

    #[test]
    fn quote_ident_uses_ansi_double_quotes() {
        // Trait default — confirms we don't override.
        assert_eq!(Sqlite.quote_ident("user_id"), "\"user_id\"");
    }

    #[test]
    fn placeholder_is_question_mark() {
        // Trait default. SQLite also takes `?N`, but the writer
        // already binds in text order, so bare `?` fits.
        assert_eq!(Sqlite.placeholder(1), "?");
        assert_eq!(Sqlite.placeholder(7), "?");
    }

    #[test]
    fn serial_type_is_indivisible_pk_token() {
        assert_eq!(
            Sqlite.serial_type(FieldType::I32),
            "INTEGER PRIMARY KEY AUTOINCREMENT"
        );
        assert_eq!(
            Sqlite.serial_type(FieldType::I64),
            "INTEGER PRIMARY KEY AUTOINCREMENT"
        );
        assert!(Sqlite.serial_type_includes_primary_key());
    }

    #[test]
    fn bool_literal_is_one_or_zero() {
        assert_eq!(Sqlite.bool_literal(true), "1");
        assert_eq!(Sqlite.bool_literal(false), "0");
    }

    #[test]
    fn supports_returning() {
        assert!(Sqlite.supports_returning());
    }

    #[test]
    fn cast_aggregate_uses_sqlite_types() {
        assert_eq!(Sqlite.cast_aggregate_to_int("x"), "CAST(x AS INTEGER)");
        assert_eq!(Sqlite.cast_aggregate_to_float("x"), "CAST(x AS REAL)");
    }

    #[test]
    fn column_type_maps_to_sqlite_affinities() {
        assert_eq!(Sqlite.column_type(FieldType::I16, None), "INTEGER");
        assert_eq!(Sqlite.column_type(FieldType::I32, None), "INTEGER");
        assert_eq!(Sqlite.column_type(FieldType::I64, None), "INTEGER");
        assert_eq!(Sqlite.column_type(FieldType::F32, None), "REAL");
        assert_eq!(Sqlite.column_type(FieldType::F64, None), "REAL");
        assert_eq!(Sqlite.column_type(FieldType::Bool, None), "INTEGER");
        assert_eq!(Sqlite.column_type(FieldType::String, None), "TEXT");
        // VARCHAR length is silently dropped — SQLite ignores it anyway.
        assert_eq!(Sqlite.column_type(FieldType::String, Some(64)), "TEXT");
        assert_eq!(Sqlite.column_type(FieldType::DateTime, None), "TEXT");
        assert_eq!(Sqlite.column_type(FieldType::Date, None), "TEXT");
        assert_eq!(Sqlite.column_type(FieldType::Uuid, None), "TEXT");
        assert_eq!(Sqlite.column_type(FieldType::Json, None), "TEXT");
    }

    #[test]
    fn supports_op_rejects_postgres_jsonb_operators() {
        // Of the Postgres JSONB operators only `@>` is translated.
        assert!(Sqlite.supports_op(Op::JsonContains));
        assert!(!Sqlite.supports_op(Op::JsonContainedBy));
        assert!(!Sqlite.supports_op(Op::JsonHasKey));
        assert!(!Sqlite.supports_op(Op::JsonHasAnyKey));
        assert!(!Sqlite.supports_op(Op::JsonHasAllKeys));
        // Everything else translates fine.
        assert!(Sqlite.supports_op(Op::Eq));
        assert!(Sqlite.supports_op(Op::ILike));
        assert!(Sqlite.supports_op(Op::IsDistinctFrom));
    }

    #[test]
    fn ilike_lowers_to_lower_like_lower() {
        let mut sql = String::new();
        Sqlite.write_ilike(&mut sql, "\"u\".\"name\"", "?", false);
        assert_eq!(sql, "LOWER(\"u\".\"name\") LIKE LOWER(?)");
        let mut neg = String::new();
        Sqlite.write_ilike(&mut neg, "\"u\".\"name\"", "?", true);
        assert_eq!(neg, "NOT (LOWER(\"u\".\"name\") LIKE LOWER(?))");
    }

    #[test]
    fn null_safe_eq_uses_is_and_is_not() {
        let mut eq = String::new();
        Sqlite.write_null_safe_eq(&mut eq, "\"u\".\"deleted_at\"", "?", false);
        assert_eq!(eq, "\"u\".\"deleted_at\" IS ?");
        let mut neq = String::new();
        Sqlite.write_null_safe_eq(&mut neq, "\"u\".\"deleted_at\"", "?", true);
        assert_eq!(neq, "\"u\".\"deleted_at\" IS NOT ?");
    }

    #[test]
    fn conflict_clause_do_nothing() {
        let mut sql = String::new();
        Sqlite
            .write_conflict_clause(&mut sql, &MODEL, &[], &ConflictClause::DoNothing)
            .unwrap();
        assert_eq!(sql, " ON CONFLICT DO NOTHING");
    }

    #[test]
    fn conflict_clause_do_update_uses_excluded_alias() {
        let mut sql = String::new();
        Sqlite
            .write_conflict_clause(
                &mut sql,
                &MODEL,
                &[],
                &ConflictClause::DoUpdate {
                    target: vec!["user_id", "codename"],
                    update_columns: vec!["granted"],
                },
            )
            .unwrap();
        assert_eq!(
            sql,
            " ON CONFLICT (\"user_id\", \"codename\") DO UPDATE SET \"granted\" = excluded.\"granted\""
        );
    }

    use crate::core::{ModelScope, WhereExpr};

    static FIELDS: &[crate::core::FieldSchema] = &[crate::core::FieldSchema {
        name: "id",
        column: "id",
        ty: FieldType::I64,
        nullable: false,
        primary_key: true,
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
    }];
    static MODEL: ModelSchema = ModelSchema {
        name: "demo",
        table: "demo",
        table_schema: None,
        shape: None,
        fields: FIELDS,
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
        scope: ModelScope::Tenant,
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
    };

    /// SQLite has no `DEFAULT` in VALUES; NULL fills an integer PK.
    #[test]
    fn bulk_insert_of_no_columns_fills_an_integer_pk_with_null() {
        let q = crate::core::BulkInsertQuery::new(&MODEL, vec![], vec![vec![], vec![]])
            .returning(vec!["id"]);
        let sql = Sqlite.compile_bulk_insert(&q).unwrap().sql;
        assert!(sql.contains(r#"("id") VALUES (NULL), (NULL)"#), "{sql}");
    }

    #[test]
    fn compile_select_smoke_test() {
        // Build a minimal SelectQuery and assert the SQL emission
        // looks like SQLite.
        let q = SelectQuery {
            model: &MODEL,
            where_clause: WhereExpr::and_predicates(vec![crate::core::Filter {
                column: "id",
                op: Op::Eq,
                value: SqlValue::I64(7),
            }]),
            order_by: vec![],
            joins: vec![],
            subquery_joins: vec![],
            limit: None,
            offset: None,
            search: None,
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
        let stmt = Sqlite.compile_select(&q).unwrap();
        // SQLite emits ANSI-quoted identifiers and `?` placeholders.
        assert!(stmt.sql.contains("\"demo\""), "table quoted: {}", stmt.sql);
        assert!(stmt.sql.contains("\"id\" = ?"), "predicate: {}", stmt.sql);
        assert_eq!(stmt.params().len(), 1);
    }

    /// The encoder must produce a fixed width for every input.
    /// sqlx's own is variable, which is what once made a stored
    /// timestamp differ from its own re-bound form.
    #[test]
    fn the_encoder_is_fixed_width_at_every_precision() {
        use chrono::{TimeZone as _, Utc};
        for ns in [0, 1_000, 123_000_000, 869_000_000, 413_181_000, 999_999_000] {
            let d = Utc.timestamp_opt(1_800_000_000, ns).unwrap();
            let s = encode_datetime(d);
            assert_eq!(
                s.len(),
                32,
                "every encoding must be 32 chars or two instants of different \
                 precision cannot be compared: {ns}ns gave {s}"
            );
            assert!(s.ends_with("+00:00"), "offset must be explicit: {s}");
        }
    }

    /// The `strftime` and chrono spellings must produce the same
    /// bytes, or the DDL default and the bind path drift apart
    /// without anything saying so.
    ///
    /// The check is on the output shape, not the two format strings:
    /// those are deliberately different, so comparing them would
    /// prove nothing.
    #[test]
    fn the_two_format_spellings_agree() {
        use chrono::{TimeZone as _, Utc};
        // What chrono writes for a whole-millisecond instant, the
        // only precision SQLite's `%f` can express.
        let d = Utc.timestamp_opt(1_800_000_000, 869_000_000).unwrap();
        let chrono_side = encode_datetime(d);
        // What `strftime` writes, reproduced from the format's own
        // structure: `%f` gives `SS.SSS`, the literal `000` pads to six.
        let strftime_side = "2027-01-15T08:00:00.869000+00:00";
        assert_eq!(
            chrono_side, strftime_side,
            "the two spellings of SQLITE_DATETIME_FORMAT disagree; a value \
             written by the DDL default would not equal the same instant \
             bound from Rust"
        );
    }

    /// The test above compares chrono against a hand-typed literal,
    /// so it never reads `SQLITE_DATETIME_FORMAT` and a change to
    /// that spelling would slip past it.
    ///
    /// Running `strftime` needs a live SQLite, which a unit test has
    /// not, so this checks the format's structure instead. The
    /// integration test `the_two_engines_render_the_same_bytes`
    /// runs both engines against a real database.
    #[test]
    fn the_literal_above_still_matches_the_strftime_format() {
        // Derive the shape from the format, so editing the format
        // without editing the literal fails here.
        let f = SQLITE_DATETIME_FORMAT;
        assert!(
            f.starts_with("%Y-%m-%dT%H:%M:%f"),
            "the literal in the test above assumes this prefix: {f}"
        );
        assert!(
            f.ends_with("000+00:00"),
            "the literal assumes `%f` is padded by `000` to six digits \
             and closed with a fixed offset: {f}"
        );
    }
}
