//! Result cells to [`SqlValue`]. Each column gets a [`Cell`] once per
//! result set, so a cell costs one typed read instead of a chain of
//! failing ones, each of which built an sqlx error (#2655). The plan
//! follows the type the database reports or the model declares (#2486).

use std::borrow::Cow;
use std::collections::HashMap;

use super::RowRef;
use crate::core::{FieldType, SqlValue};

/// A leading result column: its output name and what its model declares.
pub(super) type TypedCol = (Cow<'static, str>, Option<Declared>);

/// A result column's declared type, and the scale it reads at when sized.
pub(super) use crate::core::value_type::ValueType as Declared;

/// How one result column decodes. Some variants are one backend's only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(feature = "postgres", feature = "mysql", feature = "sqlite")),
    allow(dead_code)
)]
pub(super) enum Cell {
    /// No decoder for the type (PG `interval`, …): always `Null`.
    Null,
    I16,
    I32,
    I64,
    /// MySQL `BIGINT UNSIGNED` (`COUNT`, ranks); above `i64::MAX` reads as text.
    U64,
    F32,
    F64,
    Bool,
    Decimal,
    /// A whole decimal MySQL calls an integer (`FLOOR(price)`).
    IntDecimal,
    /// A sized `Decimal` field: read as `Decimal`, then at its scale.
    ScaledDecimal(crate::core::DecimalSpec),
    Uuid,
    /// A UUID kept as text (MySQL `CHAR(36)`).
    UuidText,
    String,
    Json,
    /// JSON kept as text (MariaDB's `JSON` is `LONGTEXT`).
    JsonText,
    Binary,
    DateTime,
    /// A timestamp without zone, read as UTC.
    NaiveDateTime,
    Date,
    Time,
    TextArray,
    I64Array,
    I32Array,
    /// SQLite with no declared type: the cell's storage class decides.
    Dynamic,
}

/// A row type the values readers decode.
pub(super) trait DecodeRow: sqlx::Row {
    /// The decoder for column `i`, given the type its model declares.
    fn plan_cell(&self, i: usize, declared: Option<FieldType>) -> Cell;
    /// Column `i` read as `cell`. NULL or a failed read gives `Null`.
    fn decode_cell(&self, i: usize, cell: Cell) -> SqlValue;
    /// The type the table itself declares for column `i`, where
    /// [`Self::plan_cell`] cannot see it.
    fn own_type(&self, _i: usize) -> Option<FieldType> {
        None
    }
}

/// The names and decoders of a result set's first `width` columns, from
/// its first row.
struct RowPlan {
    names: Vec<String>,
    cells: Vec<Cell>,
}

impl RowPlan {
    /// Only the leading `typed` columns count: an alias that shares a
    /// column name (`SUM(x) AS flag`) is not that column (#2296).
    /// A column written under a shortened label keeps its full name.
    fn new<R: DecodeRow>(first: &R, typed: &[TypedCol], width: usize, use_types: bool) -> Self {
        use sqlx::Column as _;
        let (names, cells) = first
            .columns()
            .iter()
            .take(width)
            .enumerate()
            .map(|(i, c)| {
                let own = typed.get(i).filter(|(name, _)| {
                    name == c.name() || crate::core::joins::sql_label(name) == c.name()
                });
                let decl = own.and_then(|(_, d)| *d);
                let declared = decl.map(|d| d.ty).filter(|_| use_types);
                let name = own.map_or_else(|| c.name().to_owned(), |(n, _)| n.to_string());
                let scale = decl.and_then(|d| d.scale);
                (name, scaled(first.plan_cell(i, declared), scale))
            })
            .unzip();
        Self { names, cells }
    }

    /// Every column, by the database's own types.
    fn raw<R: DecodeRow>(first: &R) -> Self {
        use sqlx::Column as _;
        let cell = |i| first.plan_cell(i, first.own_type(i));
        let columns = first.columns().iter().enumerate();
        let (names, cells) = columns.map(|(i, c)| (c.name().to_owned(), cell(i))).unzip();
        Self { names, cells }
    }

    fn row<'a, R: DecodeRow>(&'a self, row: &'a R) -> impl Iterator<Item = SqlValue> + 'a {
        self.cells
            .iter()
            .enumerate()
            .map(move |(i, &cell)| row.decode_cell(i, cell))
    }

    /// [`Self::row`], where a cell that does not read is an error, not NULL.
    fn strict_row<'a, R: DecodeRow>(
        &'a self,
        row: &'a R,
    ) -> impl Iterator<Item = Result<SqlValue, sqlx::Error>> + 'a
    where
        usize: sqlx::ColumnIndex<R>,
    {
        self.row(row).enumerate().map(move |(i, v)| {
            if v == SqlValue::Null && !super::row_to_json::cell_is_null(row, i) {
                return Err(unreadable(row, i));
            }
            Ok(v)
        })
    }

    /// The public type needs an owned key per cell; each map is sized up front.
    fn dict<R: DecodeRow>(&self, row: &R) -> HashMap<String, SqlValue> {
        let mut map = HashMap::with_capacity(self.names.len());
        for (name, v) in self.names.iter().zip(self.row(row)) {
            map.insert(name.clone(), v);
        }
        map
    }

    #[cfg(feature = "_dynmodels")]
    fn strict_dict<R: DecodeRow>(&self, row: &R) -> Result<HashMap<String, SqlValue>, sqlx::Error>
    where
        usize: sqlx::ColumnIndex<R>,
    {
        let names = self.names.iter().cloned();
        names
            .zip(self.strict_row(row))
            .map(|(name, v)| Ok((name, v?)))
            .collect()
    }
}

/// Decodes value rows one at a time, planned from the first row seen.
/// `typed` gives the model's column types; Postgres reports its own.
pub(super) struct RowReader<F> {
    typed: F,
    width: usize,
    plan: Option<RowPlan>,
}

impl<F: Fn() -> Vec<TypedCol>> RowReader<F> {
    pub(super) fn new(typed: F, width: usize) -> Self {
        Self {
            typed,
            width,
            plan: None,
        }
    }

    fn plan<R: DecodeRow>(&mut self, row: &R, use_typed: bool) -> &RowPlan {
        let Self { typed, width, plan } = self;
        plan.get_or_insert_with(|| RowPlan::new(row, &typed(), *width, use_typed))
    }

    /// The row as its first `width` cells, in column order.
    pub(super) fn list(&mut self, row: RowRef<'_>) -> Vec<SqlValue> {
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => self.plan(r, false).row(r).collect(),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => self.plan(r, true).row(r).collect(),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => self.plan(r, true).row(r).collect(),
        }
    }

    /// The row as a map from column name to its first `width` cells.
    pub(super) fn dict(&mut self, row: RowRef<'_>) -> HashMap<String, SqlValue> {
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => self.plan(r, false).dict(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => self.plan(r, true).dict(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => self.plan(r, true).dict(r),
        }
    }

    /// [`Self::dict`], where a cell that does not read is an error, not NULL.
    #[cfg(feature = "_dynmodels")]
    pub(super) fn strict_dict(
        &mut self,
        row: RowRef<'_>,
    ) -> Result<HashMap<String, SqlValue>, sqlx::Error> {
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => self.plan(r, false).strict_dict(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => self.plan(r, true).strict_dict(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => self.plan(r, true).strict_dict(r),
        }
    }
}

/// Decodes the rows of a raw query, which has no model: the database's own
/// types plan the cells, and a cell that does not read is an error, not NULL.
#[derive(Default)]
pub(super) struct RawReader {
    plan: Option<RowPlan>,
}

impl RawReader {
    /// The row's cells, in column order.
    pub(super) fn list(&mut self, row: RowRef<'_>) -> Result<Vec<SqlValue>, sqlx::Error> {
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => self.read(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => self.read(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => self.read(r),
        }
    }

    /// The column names, once a row was read.
    pub(super) fn into_names(self) -> Option<Vec<String>> {
        self.plan.map(|p| p.names)
    }

    fn read<R: DecodeRow>(&mut self, row: &R) -> Result<Vec<SqlValue>, sqlx::Error>
    where
        usize: sqlx::ColumnIndex<R>,
    {
        let plan = self.plan.get_or_insert_with(|| RowPlan::raw(row));
        plan.strict_row(row).collect()
    }
}

fn unreadable<R: sqlx::Row>(row: &R, i: usize) -> sqlx::Error {
    use sqlx::Column as _;
    let c = &row.columns()[i];
    sqlx::Error::ColumnDecode {
        index: format!("{:?}", c.name()),
        source: format!(
            "no Rust value for the database type {}; cast the column to text",
            c.type_info()
        )
        .into(),
    }
}

/// `cell` at a sized decimal's scale. Planned once per result set, so a
/// column without one costs nothing per row.
fn scaled(cell: Cell, scale: Option<crate::core::DecimalSpec>) -> Cell {
    match (cell, scale) {
        (Cell::Decimal, Some(spec)) => Cell::ScaledDecimal(spec),
        _ => cell,
    }
}

/// A decoded decimal at `spec`'s scale; NULL or unparsed text stays as is.
fn rescaled(v: SqlValue, spec: crate::core::DecimalSpec) -> SqlValue {
    match v {
        SqlValue::Decimal(d) => SqlValue::Decimal(spec.rescale(d)),
        other => other,
    }
}

/// Column `name` of `row`, decoded as the model declares it.
pub(super) fn named_cell<R: DecodeRow>(
    row: &R,
    name: &str,
    declared: Option<FieldType>,
) -> Result<SqlValue, sqlx::Error>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
{
    use sqlx::Column as _;
    let i = row.try_column(name)?.ordinal();
    Ok(row.decode_cell(i, row.plan_cell(i, declared)))
}

/// The first type in the list sqlx would decode a `ty` column as.
#[cfg(any(feature = "postgres", feature = "mysql"))]
macro_rules! first_compatible {
    ($db:ty, $ty:expr, [$($t:ty => $cell:ident),* $(,)?]) => {{
        $(
            if <$t as sqlx::Type<$db>>::compatible($ty) {
                return Cell::$cell;
            }
        )*
        Cell::Null
    }};
}

/// One typed read; NULL and a failed read are both `None`. Unchecked:
/// the plan already matched `T` to the column type, and sqlx's per-cell
/// check clones and compares the type info (~2% of a values read).
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn get<'r, R, T>(row: &'r R, i: usize) -> Option<T>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    T: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    row.try_get_unchecked::<Option<T>, _>(i).ok().flatten()
}

/// The cells PG and MySQL decode alike.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn decode_common<'r, R>(row: &'r R, i: usize, cell: Cell) -> Option<SqlValue>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    i16: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    i32: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    f32: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    f64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    bool: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    rust_decimal::Decimal: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    serde_json::Value: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    Vec<u8>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::DateTime<chrono::Utc>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::NaiveDateTime: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::NaiveDate: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    chrono::NaiveTime: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    match cell {
        Cell::I16 => get(row, i).map(SqlValue::I16),
        Cell::I32 => get(row, i).map(SqlValue::I32),
        Cell::I64 => get(row, i).map(SqlValue::I64),
        Cell::F32 => get(row, i).map(SqlValue::F32),
        Cell::F64 => get(row, i).map(SqlValue::F64),
        Cell::Bool => get(row, i).map(SqlValue::Bool),
        Cell::Decimal => get(row, i).map(SqlValue::Decimal),
        Cell::String => get(row, i).map(SqlValue::String),
        Cell::Json => get(row, i).map(SqlValue::Json),
        Cell::Binary => get(row, i).map(SqlValue::Binary),
        Cell::DateTime => get(row, i).map(SqlValue::DateTime),
        Cell::NaiveDateTime => {
            get::<_, chrono::NaiveDateTime>(row, i).map(|v| SqlValue::DateTime(v.and_utc()))
        }
        Cell::Date => get(row, i).map(SqlValue::Date),
        Cell::Time => get(row, i).map(SqlValue::Time),
        _ => None,
    }
}

#[cfg(feature = "postgres")]
impl DecodeRow for sqlx::postgres::PgRow {
    /// PG reports the exact column type, so it alone decides.
    fn plan_cell(&self, i: usize, _declared: Option<FieldType>) -> Cell {
        use sqlx::{Column as _, Row as _};
        first_compatible!(sqlx::Postgres, self.column(i).type_info(), [
            i64 => I64,
            i32 => I32,
            i16 => I16,
            f64 => F64,
            f32 => F32,
            bool => Bool,
            rust_decimal::Decimal => Decimal,
            uuid::Uuid => Uuid,
            chrono::DateTime<chrono::Utc> => DateTime,
            chrono::NaiveDateTime => NaiveDateTime,
            chrono::NaiveDate => Date,
            chrono::NaiveTime => Time,
            String => String,
            serde_json::Value => Json,
            Vec<u8> => Binary,
            Vec<String> => TextArray,
            Vec<i64> => I64Array,
            Vec<i32> => I32Array,
        ])
    }

    fn decode_cell(&self, i: usize, cell: Cell) -> SqlValue {
        // `SqlValue` has no list variant, so an `array_agg` reads as a JSON array.
        fn array<T: Into<serde_json::Value>>(v: Vec<T>) -> SqlValue {
            SqlValue::Json(serde_json::Value::Array(
                v.into_iter().map(Into::into).collect(),
            ))
        }
        match cell {
            Cell::Uuid => get(self, i).map(SqlValue::Uuid),
            Cell::TextArray => get::<_, Vec<String>>(self, i).map(array),
            Cell::I64Array => get::<_, Vec<i64>>(self, i).map(array),
            Cell::I32Array => get::<_, Vec<i32>>(self, i).map(array),
            Cell::ScaledDecimal(spec) => return rescaled(self.decode_cell(i, Cell::Decimal), spec),
            other => decode_common(self, i, other),
        }
        .unwrap_or(SqlValue::Null)
    }
}

#[cfg(feature = "mysql")]
impl DecodeRow for sqlx::mysql::MySqlRow {
    /// MySQL keeps a bool as `TINYINT(1)` and a UUID as `CHAR(36)`, so
    /// only the model tells those apart.
    fn plan_cell(&self, i: usize, declared: Option<FieldType>) -> Cell {
        use sqlx::{Column as _, Row as _, TypeInfo as _};
        let ty = self.column(i).type_info();
        match declared {
            Some(FieldType::Bool) if <bool as sqlx::Type<sqlx::MySql>>::compatible(ty) => {
                return Cell::Bool
            }
            Some(FieldType::Uuid) if <String as sqlx::Type<sqlx::MySql>>::compatible(ty) => {
                return Cell::UuidText
            }
            // MariaDB calls `LENGTH(x)` an INT; an integer expression reads as `i64`.
            Some(FieldType::I64)
                if !ty.name().contains("UNSIGNED")
                    && <i64 as sqlx::Type<sqlx::MySql>>::compatible(ty) =>
            {
                return Cell::I64
            }
            Some(FieldType::Decimal)
                if !ty.name().contains("UNSIGNED")
                    && <i64 as sqlx::Type<sqlx::MySql>>::compatible(ty) =>
            {
                return Cell::IntDecimal
            }
            Some(FieldType::Json)
                if ty.name() != "JSON" && <Vec<u8> as sqlx::Type<sqlx::MySql>>::compatible(ty) =>
            {
                return Cell::JsonText
            }
            _ => {}
        }
        // sqlx's i64 and bool decode every integer width, so the name sets
        // the width; `COUNT(*)` and ranks are BIGINT UNSIGNED.
        match ty.name() {
            // A JSON column decodes neither as String nor as bytes (#2296).
            "JSON" => return Cell::Json,
            "SMALLINT" => return Cell::I16,
            "INT" | "MEDIUMINT" => return Cell::I32,
            "FLOAT" => return Cell::F32,
            name if name.contains("UNSIGNED") => {
                if <u64 as sqlx::Type<sqlx::MySql>>::compatible(ty) {
                    return Cell::U64;
                }
            }
            _ => {}
        }
        first_compatible!(sqlx::MySql, ty, [
            i64 => I64,
            f64 => F64,
            bool => Bool,
            rust_decimal::Decimal => Decimal,
            chrono::DateTime<chrono::Utc> => DateTime,
            chrono::NaiveDateTime => NaiveDateTime,
            chrono::NaiveDate => Date,
            chrono::NaiveTime => Time,
            String => String,
            Vec<u8> => Binary,
        ])
    }

    fn decode_cell(&self, i: usize, cell: Cell) -> SqlValue {
        match cell {
            Cell::U64 => get::<_, u64>(self, i).map(|v| {
                i64::try_from(v).map_or_else(|_| SqlValue::String(v.to_string()), SqlValue::I64)
            }),
            Cell::UuidText => get::<_, String>(self, i)
                .map(|s| uuid::Uuid::parse_str(&s).map_or(SqlValue::String(s), SqlValue::Uuid)),
            Cell::JsonText => get::<_, Vec<u8>>(self, i)
                .map(|b| serde_json::from_slice(&b).map_or(SqlValue::Binary(b), SqlValue::Json)),
            Cell::IntDecimal => get::<_, i64>(self, i).map(|n| SqlValue::Decimal(n.into())),
            Cell::Decimal => {
                get::<_, super::values::DecimalCell>(self, i).map(|d| SqlValue::Decimal(d.0))
            }
            Cell::ScaledDecimal(spec) => return rescaled(self.decode_cell(i, Cell::Decimal), spec),
            other => decode_common(self, i, other),
        }
        .unwrap_or(SqlValue::Null)
    }
}

#[cfg(feature = "sqlite")]
impl DecodeRow for sqlx::sqlite::SqliteRow {
    /// SQLite is dynamically typed and reports no useful type for an
    /// expression column, so only the model's type can sharpen a cell.
    fn plan_cell(&self, _i: usize, declared: Option<FieldType>) -> Cell {
        match declared {
            Some(FieldType::I16) => Cell::I16,
            Some(FieldType::I32) => Cell::I32,
            Some(FieldType::F32) => Cell::F32,
            Some(FieldType::F64) => Cell::F64,
            Some(FieldType::Bool) => Cell::Bool,
            Some(FieldType::Decimal) => Cell::Decimal,
            Some(FieldType::Uuid) => Cell::Uuid,
            Some(FieldType::Json) => Cell::Json,
            Some(FieldType::DateTime) => Cell::DateTime,
            Some(FieldType::Date) => Cell::Date,
            Some(FieldType::Time) => Cell::Time,
            _ => Cell::Dynamic,
        }
    }

    fn own_type(&self, i: usize) -> Option<FieldType> {
        use sqlx::{Column as _, Row as _, TypeInfo as _};
        match self.column(i).type_info().name() {
            "BOOLEAN" => Some(FieldType::Bool),
            "DATETIME" => Some(FieldType::DateTime),
            "DATE" => Some(FieldType::Date),
            "TIME" => Some(FieldType::Time),
            _ => None,
        }
    }

    /// Read by the cell's storage class, then shape it by `cell`. Typed
    /// reads use `try_get_unchecked`: sqlx checks the declared type, which
    /// for an expression column is wrong (a scalar subquery reads as INTEGER).
    fn decode_cell(&self, i: usize, cell: Cell) -> SqlValue {
        use sqlx::{Row as _, TypeInfo as _, ValueRef as _};
        let Ok(raw) = self.try_get_raw(i) else {
            return SqlValue::Null;
        };
        // A NULL would decode as `0` (#1766).
        if raw.is_null() {
            return SqlValue::Null;
        }
        match raw.type_info().name() {
            "TEXT" => sqlite_text(self, i, cell),
            "BLOB" => match self.try_get_unchecked::<Vec<u8>, _>(i) {
                // sqlx binds a Uuid as 16 raw bytes.
                Ok(b) if cell == Cell::Uuid && b.len() == 16 => {
                    uuid::Uuid::from_slice(&b).map_or(SqlValue::Binary(b), SqlValue::Uuid)
                }
                Ok(b) => SqlValue::Binary(b),
                Err(_) => SqlValue::Null,
            },
            "INTEGER" => match self.try_get_unchecked::<i64, _>(i) {
                Ok(v) => sqlite_int(v, cell),
                Err(_) => SqlValue::Null,
            },
            "REAL" => match self.try_get_unchecked::<f64, _>(i) {
                Ok(v) => sqlite_real(v, cell),
                Err(_) => SqlValue::Null,
            },
            _ => SqlValue::Null,
        }
    }
}

/// A TEXT cell: dates, times, UUIDs, JSON and decimals are stored as text.
/// Text that does not parse as `cell` stays a `String`.
#[cfg(feature = "sqlite")]
fn sqlite_text(row: &sqlx::sqlite::SqliteRow, i: usize, cell: Cell) -> SqlValue {
    use sqlx::Row as _;
    let typed = match cell {
        Cell::DateTime => row
            .try_get_unchecked::<chrono::DateTime<chrono::Utc>, _>(i)
            .ok()
            .map(SqlValue::DateTime),
        Cell::Date => row
            .try_get_unchecked::<chrono::NaiveDate, _>(i)
            .ok()
            .map(SqlValue::Date),
        Cell::Time => row
            .try_get_unchecked::<chrono::NaiveTime, _>(i)
            .ok()
            .map(SqlValue::Time),
        _ => None,
    };
    if let Some(v) = typed {
        return v;
    }
    let Ok(s) = row.try_get_unchecked::<String, _>(i) else {
        return SqlValue::Null;
    };
    match cell {
        Cell::Uuid => uuid::Uuid::parse_str(&s).map_or(SqlValue::String(s), SqlValue::Uuid),
        Cell::Json => serde_json::from_str(&s).map_or(SqlValue::String(s), SqlValue::Json),
        Cell::Decimal => s.parse().map_or(SqlValue::String(s), SqlValue::Decimal),
        Cell::ScaledDecimal(spec) => s
            .parse()
            .map_or(SqlValue::String(s), |d| SqlValue::Decimal(spec.rescale(d))),
        _ => SqlValue::String(s),
    }
}

/// An INTEGER cell; a value too wide for the declared type stays `I64`.
#[cfg(feature = "sqlite")]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn sqlite_int(v: i64, cell: Cell) -> SqlValue {
    match cell {
        Cell::Bool => SqlValue::Bool(v != 0),
        Cell::I16 => i16::try_from(v).map_or(SqlValue::I64(v), SqlValue::I16),
        Cell::I32 => i32::try_from(v).map_or(SqlValue::I64(v), SqlValue::I32),
        Cell::F32 => SqlValue::F32(v as f32),
        Cell::F64 => SqlValue::F64(v as f64),
        Cell::Decimal => SqlValue::Decimal(v.into()),
        Cell::ScaledDecimal(spec) => rescaled(sqlite_int(v, Cell::Decimal), spec),
        _ => SqlValue::I64(v),
    }
}

/// A REAL cell. A NUMERIC column stores a decimal as REAL when it fits.
#[cfg(feature = "sqlite")]
#[allow(clippy::cast_possible_truncation)]
fn sqlite_real(v: f64, cell: Cell) -> SqlValue {
    match cell {
        Cell::F32 => SqlValue::F32(v as f32),
        Cell::Decimal => {
            rust_decimal::Decimal::try_from(v).map_or(SqlValue::F64(v), SqlValue::Decimal)
        }
        Cell::ScaledDecimal(spec) => rescaled(sqlite_real(v, Cell::Decimal), spec),
        _ => SqlValue::F64(v),
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    /// A `Decimal` model does not build with `sqlite`, so its cells are
    /// checked here: NUMERIC keeps a decimal as INTEGER, REAL or TEXT.
    #[test]
    fn sqlite_decimal_cells_read_as_decimal() {
        let d = |s: &str| SqlValue::Decimal(s.parse().unwrap());
        assert_eq!(sqlite_int(3, Cell::Decimal), d("3"));
        assert_eq!(sqlite_real(12.34, Cell::Decimal), d("12.34"));
        assert_eq!(sqlite_real(12.34, Cell::Dynamic), SqlValue::F64(12.34));
        assert_eq!(sqlite_int(70_000, Cell::I16), SqlValue::I64(70_000));
    }

    /// A sized field's cell prints at its scale, as PG and MySQL send it.
    #[test]
    fn sqlite_scaled_decimal_cells_print_at_scale() {
        let cell = Cell::ScaledDecimal(crate::core::DecimalSpec::new(10, 2));
        let text = |v: SqlValue| match v {
            SqlValue::Decimal(d) => d.to_string(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text(sqlite_real(12.5, cell)), "12.50");
        assert_eq!(text(sqlite_int(3, cell)), "3.00");
    }
}
