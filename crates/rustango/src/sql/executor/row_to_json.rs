//! Dynamic row-to-JSON decoders (`row_to_json` family) + tri-dialect
//! `select_rows_as_json` / `select_one_row_as_json` entry points.
//!
//! The schema-driven JSON decoders are consumed by the admin/viewset
//! list/retrieve handlers + `contenttypes::fetch_row_as_json`.

use super::{run_on, ExecError, RowRef, SqlExecutor};
use crate::core::SelectQuery;
use crate::sql::Pool;

/// Schema-driven decode of a Postgres row into a JSON object.
/// Walks `fields` and pulls each column out via `try_get`,
/// mapping the model's `FieldType` to the right Rust type, then
/// to JSON. Used by the viewset list/retrieve handlers and
/// by `contenttypes::fetch_row_as_json`.
///
/// Failures on individual columns degrade gracefully to
/// `Value::Null` — the response shape stays stable even if one
/// field's bytes are unexpected (e.g. a NULL where the schema
/// says NOT NULL because of a manual SQL edit). Strict
/// row-to-T decoding lives on the Model derive's `from_row` path
/// and is the right tool when you control the data shape.
// `hex_encode` lives in `crate::hex`.
use crate::hex::hex_encode;

/// True when the cell is SQL NULL or missing. sqlx-sqlite decodes NULL
/// as `0` / `false` / `""` instead of erroring, so check first.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub(super) fn cell_is_null<R: sqlx::Row, I: sqlx::ColumnIndex<R>>(row: &R, index: I) -> bool {
    use sqlx::ValueRef as _;
    match row.try_get_raw(index) {
        Ok(v) => v.is_null(),
        Err(_) => true,
    }
}

/// A decimal cell as JSON text, at its field's scale when it is sized.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
fn decimal_json(field: &crate::core::FieldSchema, d: rust_decimal::Decimal) -> serde_json::Value {
    let d = field.decimal.map_or(d, |spec| spec.rescale(d));
    serde_json::Value::String(d.to_string())
}

/// Rewrites a decoded JSON column value; SQL NULL never reaches it.
pub(crate) type JsonCell = fn(serde_json::Value) -> serde_json::Value;

fn json_as_is(v: serde_json::Value) -> serde_json::Value {
    v
}

/// What a row decoder does with a cell it cannot read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnBadCell {
    /// `null`, so a page still renders a dirty row.
    Null,
    /// The decode error: an export must not turn data into NULL.
    Fail,
}

impl OnBadCell {
    fn settle(
        self,
        cell: Result<serde_json::Value, sqlx::Error>,
    ) -> Result<serde_json::Value, sqlx::Error> {
        match (cell, self) {
            (Err(_), Self::Null) => Ok(serde_json::Value::Null),
            (cell, _) => cell,
        }
    }
}

/// How the `row_to_json` family reads each cell.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CellDecode {
    pub(crate) json: JsonCell,
    pub(crate) on_bad: OnBadCell,
}

impl CellDecode {
    pub(crate) const LENIENT: Self = Self {
        json: json_as_is,
        on_bad: OnBadCell::Null,
    };

    /// A bad cell is an error; JSON cells untouched (engine v2 data steps).
    pub(crate) const STRICT: Self = Self {
        json: json_as_is,
        on_bad: OnBadCell::Fail,
    };
}

/// A [`OnBadCell::Null`] decode, which has no error to return.
fn lenient(row: Result<serde_json::Value, sqlx::Error>) -> serde_json::Value {
    row.unwrap_or_else(|e| unreachable!("a lenient row decode failed: {e}"))
}

/// A float as JSON; NaN and infinity have no JSON form.
fn finite(field: &crate::core::FieldSchema, n: f64) -> Result<serde_json::Value, sqlx::Error> {
    serde_json::Number::from_f64(n)
        .map(serde_json::Value::Number)
        .ok_or_else(|| bad_cell(field, format!("{n} has no JSON form")))
}

/// Why a cell did not decode: its column has another type than the field, so
/// the model is out of date and the row is fine.
#[derive(Debug)]
pub(crate) struct OtherType(sqlx::error::BoxDynError);

impl std::fmt::Display for OtherType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for OtherType {}

/// `e` as an [`OtherType`] when `other`, or when the cell holds a whole number
/// that is only too large for the field: no write lets one into its column.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
fn blame<'r, R>(
    e: sqlx::Error,
    row: &'r R,
    cell: Cell<'_>,
    other: impl FnOnce(&sqlx::Error) -> bool,
) -> sqlx::Error
where
    R: sqlx::Row,
    for<'c> &'c str: sqlx::ColumnIndex<R>,
    i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    use crate::core::FieldType;
    let small = matches!(cell.field.ty, FieldType::I16 | FieldType::I32);
    if !other(&e) && !(small && row.try_get::<i64, _>(cell.label).is_ok()) {
        return e;
    }
    match e {
        sqlx::Error::ColumnDecode { index, source } => sqlx::Error::ColumnDecode {
            index,
            source: Box::new(OtherType(source)),
        },
        e => e,
    }
}

/// The driver saw a value of another type than the one asked for.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn is_mismatch(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::ColumnDecode { source, .. }
        if source.to_string().starts_with("mismatched types"))
}

/// SQLite takes a value of any type into any column, so there only the
/// column's declared type tells whether it still holds `ty`.
#[cfg(feature = "sqlite")]
fn sqlite_declares_other(row: &sqlx::sqlite::SqliteRow, cell: Cell<'_>) -> bool {
    use crate::core::FieldType as F;
    use sqlx::{Column as _, Row as _, TypeInfo as _};
    let Ok(column) = row.try_column(cell.label) else {
        return false;
    };
    // `NULL` is a declared type the driver does not know, such as a decimal.
    let live = column.type_info().name();
    match cell.field.ty {
        F::I16 | F::I32 | F::I64 => !matches!(live, "INTEGER" | "NULL"),
        F::F32 | F::F64 => !matches!(live, "REAL" | "NULL"),
        F::Bool => !matches!(live, "BOOLEAN" | "INTEGER" | "NULL"),
        F::String => live != "TEXT",
        F::Binary => !matches!(live, "BLOB" | "NULL"),
        _ => matches!(live, "INTEGER" | "REAL" | "BOOLEAN" | "BLOB"),
    }
}

fn bad_cell(field: &crate::core::FieldSchema, why: String) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: format!("{:?}", field.column),
        source: why.into(),
    }
}

/// One cell to read: its field, its name in the result set and in the row.
#[derive(Clone, Copy)]
pub(crate) struct Cell<'a> {
    pub(crate) field: &'static crate::core::FieldSchema,
    pub(crate) label: &'a str,
    pub(crate) key: &'a str,
}

fn cells_of<'a>(fields: &'a [&'static crate::core::FieldSchema]) -> impl Iterator<Item = Cell<'a>> {
    fields.iter().map(|&field| Cell {
        field,
        label: field.column,
        key: field.name,
    })
}

/// Generic body for the PG + MySQL `row_to_json` variants — they
/// emit byte-identical match-on-`FieldType` decode tables. Issue
/// Extract into a generic-over-`sqlx::Row` function so the
/// 60-arm decode table lives once and both backends call into the
/// same code path. SQLite has slight divergences (chrono permissive
/// types) and continues to live in [`row_to_json_sqlite`].
///
/// The `where` clause looks heavy but it just enumerates the
/// `Decode<'r, R::Database> + Type<R::Database>` bounds for each
/// FieldType we decode. sqlx already provides these for `PgRow` and
/// `MySqlRow`; the bounds compile away to nothing at the call sites.
/// `uuid_cell` is the exception: MySQL keeps a UUID as `CHAR(36)` text.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn row_to_json_generic<'a, 'r, R>(
    row: &'r R,
    cells: impl Iterator<Item = Cell<'a>>,
    uuid_cell: fn(&'r R, &str) -> Result<uuid::Uuid, sqlx::Error>,
    pg_only: fn(&'r R, &crate::core::FieldSchema, &str) -> Result<serde_json::Value, sqlx::Error>,
    unsigned: fn(&'r R, &crate::core::FieldSchema, &str) -> Option<Result<i64, sqlx::Error>>,
    decode: CellDecode,
) -> Result<serde_json::Value, sqlx::Error>
where
    R: sqlx::Row,
    for<'c> &'c str: sqlx::ColumnIndex<R>,
    i16: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    i32: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    f32: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    f64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    bool: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::NaiveDate: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::NaiveTime: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::DateTime<chrono::Utc>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::NaiveDateTime: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    serde_json::Value: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    super::values::DecimalCell: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    Vec<u8>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    use crate::core::FieldType;
    use serde_json::{json, Value};
    let mut map = serde_json::Map::new();
    for cell in cells {
        let Cell { field, label, key } = cell;
        if cell_is_null(row, label) {
            map.insert(key.to_owned(), Value::Null);
            continue;
        }
        // An unsigned column (MySQL) reads through `unsigned` only when the
        // signed read fails, so derived models pay nothing.
        let int = |r: Result<Value, sqlx::Error>| {
            r.or_else(|e| unsigned(row, field, label).map_or(Err(e), |n| n.map(|n| json!(n))))
        };
        let value = match field.ty {
            FieldType::I16 => int(row.try_get::<i16, _>(label).map(|n| json!(n))),
            FieldType::I32 => int(row.try_get::<i32, _>(label).map(|n| json!(n))),
            FieldType::I64 => int(row.try_get::<i64, _>(label).map(|n| json!(n))),
            FieldType::F32 => row
                .try_get::<f32, _>(label)
                .and_then(|n| finite(field, f64::from(n)).map(|_| crate::core::__json_value(&n))),
            FieldType::F64 => row.try_get::<f64, _>(label).and_then(|n| finite(field, n)),
            FieldType::Bool => row.try_get::<bool, _>(label).map(|b| json!(b)),
            FieldType::String => row.try_get::<String, _>(label).map(Value::String),
            FieldType::Date => row
                .try_get::<chrono::NaiveDate, _>(label)
                .map(|d| Value::String(d.to_string())),
            // A timestamp without zone (PG `timestamp`) reads as UTC.
            FieldType::DateTime => row
                .try_get::<chrono::DateTime<chrono::Utc>, _>(label)
                .or_else(|e| {
                    row.try_get::<chrono::NaiveDateTime, _>(label)
                        .map(|n| n.and_utc())
                        .map_err(|_| e)
                })
                .map(|dt| Value::String(dt.to_rfc3339())),
            FieldType::Uuid => uuid_cell(row, label).map(|u| Value::String(u.to_string())),
            FieldType::Json => row.try_get::<serde_json::Value, _>(label).map(decode.json),
            FieldType::Decimal => row
                .try_get::<super::values::DecimalCell, _>(label)
                .map(|d| decimal_json(field, d.0)),
            FieldType::Binary => row
                .try_get::<Vec<u8>, _>(label)
                .map(|b| Value::String(hex_encode(&b))),
            FieldType::Time => row
                .try_get::<chrono::NaiveTime, _>(label)
                .map(|t| Value::String(t.to_string())),
            // PG-only column types.
            FieldType::Array(_)
            | FieldType::Range(_)
            | FieldType::HStore
            | FieldType::Vector(_)
            | FieldType::Geometry(_) => pg_only(row, field, label),
        };
        let value = value.map_err(|e| blame(e, row, cell, is_mismatch));
        map.insert(key.to_owned(), decode.on_bad.settle(value)?);
    }
    Ok(Value::Object(map))
}

#[must_use]
#[cfg(feature = "postgres")]
pub fn row_to_json(
    row: &sqlx::postgres::PgRow,
    fields: &[&'static crate::core::FieldSchema],
) -> serde_json::Value {
    lenient(row_to_json_pg_with(
        row,
        cells_of(fields),
        CellDecode::LENIENT,
    ))
}

#[cfg(feature = "postgres")]
fn row_to_json_pg_with<'a>(
    row: &sqlx::postgres::PgRow,
    cells: impl Iterator<Item = Cell<'a>>,
    decode: CellDecode,
) -> Result<serde_json::Value, sqlx::Error> {
    row_to_json_generic(
        row,
        cells,
        |row, col| sqlx::Row::try_get::<uuid::Uuid, _>(row, col),
        pg_only_cell,
        |_, _, _| None,
        decode,
    )
}

/// A PG-only column as the JSON the admin form parser reads back:
/// arrays and vectors as arrays, hstore and points as objects, a range as
/// its literal.
#[cfg(feature = "postgres")]
fn pg_only_cell(
    row: &sqlx::postgres::PgRow,
    field: &crate::core::FieldSchema,
    col: &str,
) -> Result<serde_json::Value, sqlx::Error> {
    use crate::core::{ArrayElem, FieldType, RangeElem, SqlValue};
    use serde_json::Value;
    use sqlx::Row as _;
    let json = |r: Result<Value, serde_json::Error>| r.map_err(|e| bad_cell(field, e.to_string()));
    let literal = |v: SqlValue| match v {
        SqlValue::RangeLiteral(s) => Ok(Value::String(s)),
        other => Err(bad_cell(field, format!("not a range literal: {other:?}"))),
    };
    match field.ty {
        FieldType::Array(ArrayElem::Text) => json(serde_json::to_value(
            row.try_get::<Vec<Option<String>>, _>(col)?,
        )),
        FieldType::Array(ArrayElem::Int) => json(serde_json::to_value(
            row.try_get::<Vec<Option<i32>>, _>(col)?,
        )),
        FieldType::Array(ArrayElem::BigInt) => json(serde_json::to_value(
            row.try_get::<Vec<Option<i64>>, _>(col)?,
        )),
        FieldType::Range(RangeElem::Int) => {
            literal(row.try_get::<crate::sql::Range<i32>, _>(col)?.into())
        }
        FieldType::Range(RangeElem::BigInt) => {
            literal(row.try_get::<crate::sql::Range<i64>, _>(col)?.into())
        }
        FieldType::Range(RangeElem::Numeric) => literal(
            row.try_get::<crate::sql::Range<rust_decimal::Decimal>, _>(col)?
                .into(),
        ),
        FieldType::Range(RangeElem::Date) => literal(
            row.try_get::<crate::sql::Range<chrono::NaiveDate>, _>(col)?
                .into(),
        ),
        FieldType::Range(RangeElem::DateTime) => literal(
            row.try_get::<crate::sql::Range<chrono::DateTime<chrono::Utc>>, _>(col)?
                .into(),
        ),
        FieldType::HStore => json(serde_json::to_value(
            row.try_get::<crate::sql::HStore, _>(col)?,
        )),
        FieldType::Vector(_) => json(serde_json::to_value(
            row.try_get::<crate::sql::Vector, _>(col)?,
        )),
        FieldType::Geometry(_) => json(serde_json::to_value(
            row.try_get::<crate::sql::Point, _>(col)?,
        )),
        _ => Ok(Value::Null),
    }
}

/// MySQL counterpart of [`row_to_json`]. Decodes each column by
/// `field.ty` against `&MySqlRow`. Type mappings mirror the
/// `sqlx::Type<MySql>` impls emitted by `#[derive(Model)]` —
/// `chrono::DateTime<Utc>` ↔ `DATETIME(6)`, `serde_json::Value` ↔
/// `JSON`, `uuid::Uuid` ↔ `CHAR(36)` hyphenated text.
#[cfg(feature = "mysql")]
#[must_use]
pub fn row_to_json_my(
    row: &sqlx::mysql::MySqlRow,
    fields: &[&'static crate::core::FieldSchema],
) -> serde_json::Value {
    lenient(row_to_json_my_with(
        row,
        cells_of(fields),
        CellDecode::LENIENT,
    ))
}

#[cfg(feature = "mysql")]
fn row_to_json_my_with<'a>(
    row: &sqlx::mysql::MySqlRow,
    cells: impl Iterator<Item = Cell<'a>>,
    decode: CellDecode,
) -> Result<serde_json::Value, sqlx::Error> {
    row_to_json_generic(
        row,
        cells,
        crate::sql::try_get_flat_my::<uuid::Uuid>,
        // PG-only types never live on MySQL.
        |_, _, _| Ok(serde_json::Value::Null),
        unsigned_my,
        decode,
    )
}

/// An unsigned MySQL integer cell in the field's signed type; `None`
/// for a signed column, an error past the type's range.
#[cfg(feature = "mysql")]
fn unsigned_my(
    row: &sqlx::mysql::MySqlRow,
    field: &crate::core::FieldSchema,
    label: &str,
) -> Option<Result<i64, sqlx::Error>> {
    use crate::core::FieldType;
    use sqlx::Row as _;
    let n = row.try_get::<u64, _>(label).ok()?;
    let fits = |v: i64| match field.ty {
        FieldType::I16 => i16::try_from(v).is_ok(),
        FieldType::I32 => i32::try_from(v).is_ok(),
        _ => true,
    };
    Some(
        i64::try_from(n)
            .ok()
            .filter(|v| fits(*v))
            .ok_or_else(|| bad_cell(field, format!("{n} is above the field's range"))),
    )
}

/// SQLite counterpart of [`row_to_json`]. SQLite's storage is more
/// permissive (TEXT for VARCHAR + JSON + UUID, NUMERIC for DATE,
/// REAL for f32/f64); decode targets here match the column types
/// `crate::migrate::ddl::CREATE_TABLE_SQL_SQLITE` emits. Best-effort:
/// any `try_get` failure yields `Value::Null` (matches the PG path's
/// laxity for admin rendering).
#[cfg(feature = "sqlite")]
#[must_use]
pub fn row_to_json_sqlite(
    row: &sqlx::sqlite::SqliteRow,
    fields: &[&'static crate::core::FieldSchema],
) -> serde_json::Value {
    lenient(row_to_json_sqlite_with(
        row,
        cells_of(fields),
        CellDecode::LENIENT,
    ))
}

#[cfg(feature = "sqlite")]
fn row_to_json_sqlite_with<'a>(
    row: &sqlx::sqlite::SqliteRow,
    cells: impl Iterator<Item = Cell<'a>>,
    decode: CellDecode,
) -> Result<serde_json::Value, sqlx::Error> {
    use crate::core::FieldType;
    use serde_json::{json, Value};
    use sqlx::Row as _;
    // SQLite often stores DATE / TIME as TEXT: fall back to what is there.
    let or_text = |cell: Result<Value, sqlx::Error>, col: &str| {
        cell.or_else(|_| row.try_get::<String, _>(col).map(Value::String))
    };
    let mut map = serde_json::Map::new();
    for cell in cells {
        let Cell { field, label, key } = cell;
        if cell_is_null(row, label) {
            map.insert(key.to_owned(), Value::Null);
            continue;
        }
        let col = label;
        let value = match field.ty {
            FieldType::I16 => row.try_get::<i16, _>(col).map(|n| json!(n)),
            FieldType::I32 => row.try_get::<i32, _>(col).map(|n| json!(n)),
            FieldType::I64 => row.try_get::<i64, _>(col).map(|n| json!(n)),
            FieldType::F32 => row
                .try_get::<f32, _>(col)
                .and_then(|n| finite(field, f64::from(n)).map(|_| crate::core::__json_value(&n))),
            FieldType::F64 => row.try_get::<f64, _>(col).and_then(|n| finite(field, n)),
            FieldType::Bool => row.try_get::<bool, _>(col).map(|b| json!(b)),
            FieldType::String => row.try_get::<String, _>(col).map(Value::String),
            FieldType::Date => or_text(
                row.try_get::<chrono::NaiveDate, _>(col)
                    .map(|d| Value::String(d.to_string())),
                col,
            ),
            FieldType::DateTime => or_text(
                row.try_get::<chrono::DateTime<chrono::Utc>, _>(col)
                    .map(|dt| Value::String(dt.to_rfc3339())),
                col,
            ),
            // sqlx binds a Uuid as a 16-byte BLOB; older rows may be TEXT.
            FieldType::Uuid => or_text(
                row.try_get::<uuid::Uuid, _>(col)
                    .map(|u| Value::String(u.to_string())),
                col,
            ),
            // SQLite stores JSON as TEXT; text that does not parse is kept
            // as a string, or refused by a strict decode.
            FieldType::Json => row.try_get::<String, _>(col).and_then(|s| {
                match (serde_json::from_str(&s), decode.on_bad) {
                    (Ok(v), _) => Ok((decode.json)(v)),
                    (Err(_), OnBadCell::Null) => Ok(Value::String(s)),
                    (Err(e), OnBadCell::Fail) => Err(bad_cell(field, format!("not JSON: {e}"))),
                }
            }),
            // A sized one reads at its scale, like PG and MySQL.
            FieldType::Decimal if field.decimal.is_some() => row
                .try_get::<super::values::DecimalCell, _>(col)
                .map(|d| decimal_json(field, d.0)),
            // No `Decimal: Decode<Sqlite>`: read TEXT, as the binder writes it.
            // NUMERIC affinity stores `1` as INTEGER, `1.5` as REAL.
            FieldType::Decimal => row
                .try_get::<String, _>(col)
                .map(Value::String)
                .or_else(|_| {
                    row.try_get::<i64, _>(col)
                        .map(|n| Value::String(n.to_string()))
                })
                .or_else(|_| {
                    row.try_get::<f64, _>(col)
                        .map(|n| Value::String(n.to_string()))
                }),
            FieldType::Binary => row
                .try_get::<Vec<u8>, _>(col)
                .map(|b| Value::String(hex_encode(&b))),
            FieldType::Time => or_text(
                row.try_get::<chrono::NaiveTime, _>(col)
                    .map(|t| Value::String(t.to_string())),
                col,
            ),
            // PG-only types never live on SQLite.
            FieldType::Array(_)
            | FieldType::Range(_)
            | FieldType::HStore
            | FieldType::Vector(_)
            | FieldType::Geometry(_) => Ok(Value::Null),
        };
        let value = value.map_err(|e| blame(e, row, cell, |_| sqlite_declares_other(row, cell)));
        map.insert(key.to_owned(), decode.on_bad.settle(value)?);
    }
    Ok(Value::Object(map))
}

/// Tri-dialect SELECT → JSON: run `query` against `pool` and return
/// each row as a `serde_json::Value` map (`field.name → value`). The
/// canonical fetch path for admin / API surfaces that need to render
/// rows without a typed `T: FromRow` struct.
///
/// Dispatches per [`Pool`] variant to `row_to_json` / `row_to_json_my`
/// / `row_to_json_sqlite` and uses the appropriate sqlx query type.
/// Field-by-field decode is best-effort (decode errors → `Value::Null`)
/// to match the existing PG-only `row_to_json`'s laxity around admin
/// rendering of dirty rows.
///
/// # Errors
/// SQL compilation / driver failures only — per-cell decode errors
/// are swallowed into `Value::Null`.
pub async fn select_rows_as_json(
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
    pool: &Pool,
) -> Result<Vec<serde_json::Value>, ExecError> {
    select_rows_as_json_with(pool, query, fields, CellDecode::LENIENT).await
}

/// [`select_rows_as_json`] reading each cell as `decode` says.
pub(crate) async fn select_rows_as_json_with(
    pool: &Pool,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
    decode: CellDecode,
) -> Result<Vec<serde_json::Value>, ExecError> {
    rows_as_json_on(pool, query, fields, decode).await
}

/// [`select_rows_as_json_with`] on any [`SqlExecutor`].
async fn rows_as_json_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
    decode: CellDecode,
) -> Result<Vec<serde_json::Value>, ExecError> {
    let mut stmt = exec.render(|d| d.compile_select(query))?;
    // A strict read says whether the table changed.
    if decode.on_bad == OnBadCell::Fail {
        stmt = stmt.with_types_of_now(exec.dialect().kind());
    }
    let joined = joined_columns(&query.joins);
    let joined = &joined;
    run_on(exec, &stmt.sql, stmt.params, move |row| {
        #[allow(unused_mut)]
        let mut json;
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => {
                json = row_to_json_pg_with(r, cells_of(fields), decode)?;
                augment_joined_columns(&mut json, r, joined);
            }
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => {
                json = row_to_json_my_with(r, cells_of(fields), decode)?;
                augment_joined_columns(&mut json, r, joined);
            }
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => {
                json = row_to_json_sqlite_with(r, cells_of(fields), decode)?;
                augment_joined_columns(&mut json, r, joined);
            }
        }
        Ok(json)
    })
    .await
}

/// The rows of the statement `render` gives as `cells`, on any executor; a bad
/// cell is an error.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn cells_as_json_strict_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    render: impl FnOnce(
        &dyn crate::sql::Dialect,
    ) -> Result<crate::sql::CompiledStatement, crate::sql::SqlError>,
    cells: &[Cell<'_>],
) -> Result<Vec<serde_json::Value>, ExecError> {
    let stmt = exec.render(render)?;
    let stmt = stmt.with_types_of_now(exec.dialect().kind());
    run_on(exec, &stmt.sql, stmt.params, move |row| {
        let cells = cells.iter().copied();
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => row_to_json_pg_with(r, cells, CellDecode::STRICT),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => row_to_json_my_with(r, cells, CellDecode::STRICT),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => row_to_json_sqlite_with(r, cells, CellDecode::STRICT),
        }
    })
    .await
}

/// [`select_rows_as_json_tx`] with strict cells: a bad cell is an error.
pub(crate) async fn select_rows_as_json_strict_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Vec<serde_json::Value>, ExecError> {
    rows_as_json_on(tx, query, fields, CellDecode::STRICT).await
}

/// Rows of a raw statement as `fields`, strictly decoded.
pub(crate) async fn raw_rows_as_json_strict_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    sql: &str,
    binds: Vec<crate::core::SqlValue>,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Vec<serde_json::Value>, ExecError> {
    let params = crate::sql::BindParams::check(tx.dialect(), binds)?;
    run_on(tx, sql, params, move |row| {
        json_of(row, fields, CellDecode::STRICT)
    })
    .await
}

/// The own columns `fields` of one driver row as JSON.
fn json_of(
    row: RowRef<'_>,
    fields: &[&'static crate::core::FieldSchema],
    decode: CellDecode,
) -> Result<serde_json::Value, sqlx::Error> {
    match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(r) => row_to_json_pg_with(r, cells_of(fields), decode),
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => row_to_json_my_with(r, cells_of(fields), decode),
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(r) => row_to_json_sqlite_with(r, cells_of(fields), decode),
    }
}

/// A write's returned row, read as a SELECT of the same row is. `None` on
/// MySQL, whose reply holds only an id.
impl super::InsertReturningPool {
    fn row(&self) -> Option<RowRef<'_>> {
        match self {
            #[cfg(feature = "postgres")]
            Self::PgRow(r) => Some(RowRef::Postgres(r)),
            #[cfg(feature = "mysql")]
            Self::MySqlAutoId(_) | Self::MySqlAutoIdRow(..) => None,
            #[cfg(feature = "sqlite")]
            Self::SqliteRow(r) => Some(RowRef::Sqlite(r)),
        }
    }

    /// Its `fields` as JSON, a bad cell as `null`.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn json(
        &self,
        fields: &[&'static crate::core::FieldSchema],
    ) -> Option<serde_json::Value> {
        self.row()
            .map(|r| lenient(json_of(r, fields, CellDecode::LENIENT)))
    }

    /// The model it holds, when every column was returned.
    pub(crate) fn model<T: super::DecodeModel>(&self) -> Option<Result<T, ExecError>> {
        self.row().map(|r| r.model().map_err(ExecError::from))
    }
}

/// Each joined column's `<alias>__<col>` JSON key and result label, built
/// once per query rather than per row.
fn joined_columns(joins: &[crate::core::Join]) -> Vec<(String, crate::core::joins::JoinedLabel)> {
    joins
        .iter()
        .flat_map(|join| {
            join.project.iter().map(|col| {
                (
                    crate::core::joins::joined_key(join.alias, col),
                    crate::core::joins::joined_label(join.alias, col),
                )
            })
        })
        .collect()
}

/// Copy joined-table columns (`<alias>__<col>`) into the
/// JSON row. The compile_select writer aliases joined columns this
/// way and the admin's `read_joined_value_as_html_json` reads them
/// out by the same key. Decoded as nullable strings — the admin only
/// uses these for FK display HTML rendering.
fn augment_joined_columns<R>(
    out: &mut serde_json::Value,
    row: &R,
    joined: &[(String, crate::core::joins::JoinedLabel)],
) where
    R: sqlx::Row,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    Option<String>: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    let Some(map) = out.as_object_mut() else {
        return;
    };
    for (key, label) in joined {
        let v = row
            .try_get::<Option<String>, _>(label.as_str())
            .ok()
            .flatten();
        map.insert(
            key.clone(),
            v.map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
    }
}

/// Single-row companion of [`select_rows_as_json`]. Returns
/// `Ok(None)` when no rows match.
///
/// # Errors
/// As [`select_rows_as_json`].
pub async fn select_one_row_as_json(
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
    pool: &Pool,
) -> Result<Option<serde_json::Value>, ExecError> {
    one_row_as_json_on(pool, query, fields).await
}

/// The first row of `query` as JSON, asking the database for one row only.
pub(crate) async fn one_row_as_json_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Option<serde_json::Value>, ExecError> {
    let mut one = query.clone();
    one.cap_one_row();
    Ok(rows_as_json_on(exec, &one, fields, CellDecode::LENIENT)
        .await?
        .into_iter()
        .next())
}

/// [`select_rows_as_json`] inside an open transaction.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) async fn select_rows_as_json_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Vec<serde_json::Value>, ExecError> {
    rows_as_json_on(tx, query, fields, CellDecode::LENIENT).await
}

/// The first row `query` selects, once as JSON and once as a `T`, from one
/// read. A row that does not decode as `T` still gives its JSON.
#[cfg(all(feature = "serializer", any(feature = "admin", feature = "tenancy")))]
pub(crate) async fn select_one_row_both_tx<T: super::DecodeModel>(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Option<(serde_json::Value, Result<T, ExecError>)>, ExecError> {
    let stmt = tx.render(|d| d.compile_select(query))?;
    let rows = run_on(tx, &stmt.sql, stmt.params, |row| {
        let model = row.model::<T>().map_err(ExecError::from);
        Ok((json_of(row, fields, CellDecode::LENIENT)?, model))
    })
    .await?;
    Ok(rows.into_iter().next())
}

/// [`select_one_row_as_json`] inside an open transaction.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) async fn select_one_row_as_json_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Option<serde_json::Value>, ExecError> {
    one_row_as_json_on(tx, query, fields).await
}
