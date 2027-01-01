//! Result cells to [`SqlValue`]. Each column gets a [`Cell`] once per
//! result set, so a cell costs one typed read instead of a chain of
//! failing ones, each of which built an sqlx error. The plan
//! follows the type the database reports or the model declares.

use std::borrow::Cow;
use std::collections::HashMap;

use super::RowRef;
#[cfg(feature = "postgres")]
use crate::core::{ArrayElem, RangeElem};
use crate::core::{DecimalSpec, FieldType, SqlValue};
#[cfg(feature = "postgres")]
use crate::sql::{range, HStore, Point, Range, Vector};
#[cfg(feature = "postgres")]
use sqlx::postgres::PgRow;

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
    /// A narrow integer MySQL calls a BIGINT (`MAX(n) OVER ()`); a value too
    /// large for it stays an `i64`.
    FitInt(FieldType),
    /// A bool MySQL calls a DECIMAL (`LAG(live, 1, ?)`).
    BoolDecimal,
    /// A sized `Decimal` field: read as `Decimal`, then at its scale.
    ScaledDecimal(DecimalSpec),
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
    /// An array, range, hstore, vector or point; see [`pg_only_value`].
    PgOnly(FieldType),
    /// An array of `FieldType`s that no model field has, as `array_agg` gives.
    PgList(FieldType),
    /// SQLite with no declared type: the cell's storage class decides.
    Dynamic,
}

/// A row type the values readers decode.
pub(super) trait DecodeRow: sqlx::Row {
    /// The decoder for column `i`, given the type its model declares.
    fn plan_cell(&self, i: usize, declared: Option<FieldType>) -> Cell;
    /// Column `i` read as `cell`. NULL or a failed read gives `Null`.
    ///
    /// # Errors
    /// An empty PG range: it is a value, and as NULL it would be lost.
    fn decode_cell(&self, i: usize, cell: Cell) -> Result<SqlValue, sqlx::Error>;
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
    /// column name (`SUM(x) AS flag`) is not that column.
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

    fn row<'a, R: DecodeRow>(
        &'a self,
        row: &'a R,
    ) -> impl Iterator<Item = Result<SqlValue, sqlx::Error>> + 'a {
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
            let v = v?;
            if v == SqlValue::Null && !super::row_to_json::cell_is_null(row, i) {
                return Err(unreadable(row, i));
            }
            Ok(v)
        })
    }

    /// The public type needs an owned key per cell; each map is sized up front.
    fn dict<R: DecodeRow>(&self, row: &R) -> Result<HashMap<String, SqlValue>, sqlx::Error> {
        let mut map = HashMap::with_capacity(self.names.len());
        for (name, v) in self.names.iter().zip(self.row(row)) {
            map.insert(name.clone(), v?);
        }
        Ok(map)
    }

    /// Sized up front too: collecting `Result`s would grow the list step by step.
    fn list<R: DecodeRow>(&self, row: &R) -> Result<Vec<SqlValue>, sqlx::Error> {
        let mut out = Vec::with_capacity(self.cells.len());
        for v in self.row(row) {
            out.push(v?);
        }
        Ok(out)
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
    pub(super) fn list(&mut self, row: RowRef<'_>) -> Result<Vec<SqlValue>, sqlx::Error> {
        match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => self.plan(r, false).list(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => self.plan(r, true).list(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => self.plan(r, true).list(r),
        }
    }

    /// The row as a map from column name to its first `width` cells.
    pub(super) fn dict(
        &mut self,
        row: RowRef<'_>,
    ) -> Result<HashMap<String, SqlValue>, sqlx::Error> {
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
fn scaled(cell: Cell, scale: Option<DecimalSpec>) -> Cell {
    match (cell, scale) {
        (Cell::Decimal, Some(spec)) => Cell::ScaledDecimal(spec),
        _ => cell,
    }
}

/// A decoded decimal at `spec`'s scale; NULL or unparsed text stays as is.
fn rescaled(v: SqlValue, spec: DecimalSpec) -> SqlValue {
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
    row.decode_cell(i, row.plan_cell(i, declared))
}

/// The first type in the list sqlx would decode a `ty` column as, or `$other`.
#[cfg(any(feature = "postgres", feature = "mysql"))]
macro_rules! first_compatible {
    ($db:ty, $ty:expr, [$($t:ty => $cell:expr),* $(,)?], $other:expr) => {
        $(
            if <$t as sqlx::Type<$db>>::compatible($ty) {
                $cell
            } else
        )*
        { $other }
    };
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

/// The PG-only type a `ty` column reads as.
#[cfg(feature = "postgres")]
fn pg_only_type(ty: &sqlx::postgres::PgTypeInfo) -> Option<FieldType> {
    first_compatible!(sqlx::Postgres, ty, [
        Vec<String> => Some(FieldType::Array(ArrayElem::Text)),
        Vec<i64> => Some(FieldType::Array(ArrayElem::BigInt)),
        Vec<i32> => Some(FieldType::Array(ArrayElem::Int)),
        Range<i32> => Some(FieldType::Range(RangeElem::Int)),
        Range<i64> => Some(FieldType::Range(RangeElem::BigInt)),
        Range<rust_decimal::Decimal> => Some(FieldType::Range(RangeElem::Numeric)),
        Range<chrono::NaiveDate> => Some(FieldType::Range(RangeElem::Date)),
        Range<chrono::DateTime<chrono::Utc>> => Some(FieldType::Range(RangeElem::DateTime)),
        HStore => Some(FieldType::HStore),
        // The size and the SRID are the value's own.
        Vector => Some(FieldType::Vector(0)),
        Point => Some(FieldType::Geometry(0)),
    ], None)
}

/// The element type of an array that [`pg_only_type`] does not name.
#[cfg(feature = "postgres")]
fn pg_list_type(ty: &sqlx::postgres::PgTypeInfo) -> Option<FieldType> {
    first_compatible!(sqlx::Postgres, ty, [
        Vec<bool> => Some(FieldType::Bool),
        Vec<i16> => Some(FieldType::I16),
        Vec<f32> => Some(FieldType::F32),
        Vec<f64> => Some(FieldType::F64),
        Vec<uuid::Uuid> => Some(FieldType::Uuid),
        Vec<rust_decimal::Decimal> => Some(FieldType::Decimal),
        Vec<chrono::NaiveDate> => Some(FieldType::Date),
        Vec<chrono::DateTime<chrono::Utc>> => Some(FieldType::DateTime),
    ], None)
}

/// Reads a [`Cell::PgList`] column.
#[cfg(feature = "postgres")]
fn pg_list(row: &PgRow, i: usize, elem: FieldType) -> Result<SqlValue, sqlx::Error> {
    match elem {
        FieldType::Bool => array::<bool, _>(row, i),
        FieldType::I16 => array::<i16, _>(row, i),
        FieldType::F32 => array::<f32, _>(row, i),
        FieldType::F64 => array::<f64, _>(row, i),
        FieldType::Uuid => array::<uuid::Uuid, _>(row, i),
        FieldType::Decimal => array::<rust_decimal::Decimal, _>(row, i),
        FieldType::Date => array::<chrono::NaiveDate, _>(row, i),
        FieldType::DateTime => array::<chrono::DateTime<chrono::Utc>, _>(row, i),
        _ => Ok(SqlValue::Null),
    }
}

/// An array column as a JSON array, its NULLs kept.
#[cfg(feature = "postgres")]
fn array<'r, T, I>(row: &'r PgRow, index: I) -> Result<SqlValue, sqlx::Error>
where
    I: sqlx::ColumnIndex<PgRow>,
    T: Into<SqlValue>,
    Vec<Option<T>>: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    let items = sqlx::Row::try_get::<Option<Vec<Option<T>>>, _>(row, index)?;
    let items = items.map(|v| v.into_iter().map(|e| e.map_or(SqlValue::Null, Into::into)));
    let json = items.and_then(|v| SqlValue::Array(v.collect()).into_json());
    Ok(json.map_or(SqlValue::Null, SqlValue::Json))
}

/// A column of the PG-only type `ty` as the value its model field gives. An
/// array reads as a JSON array, its NULLs kept.
#[cfg(feature = "postgres")]
pub(super) fn pg_only_value<I: sqlx::ColumnIndex<PgRow>>(
    row: &PgRow,
    index: I,
    ty: FieldType,
) -> Result<SqlValue, sqlx::Error> {
    fn read<'r, T, I>(row: &'r PgRow, index: I) -> Result<SqlValue, sqlx::Error>
    where
        I: sqlx::ColumnIndex<PgRow>,
        T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Into<SqlValue>,
    {
        let value = sqlx::Row::try_get::<Option<T>, _>(row, index)?;
        Ok(value.map_or(SqlValue::Null, Into::into))
    }
    match ty {
        FieldType::Array(ArrayElem::Text) => array::<String, _>(row, index),
        FieldType::Array(ArrayElem::Int) => array::<i32, _>(row, index),
        FieldType::Array(ArrayElem::BigInt) => array::<i64, _>(row, index),
        FieldType::Range(RangeElem::Int) => read::<Range<i32>, _>(row, index),
        FieldType::Range(RangeElem::BigInt) => read::<Range<i64>, _>(row, index),
        FieldType::Range(RangeElem::Numeric) => read::<Range<rust_decimal::Decimal>, _>(row, index),
        FieldType::Range(RangeElem::Date) => read::<Range<chrono::NaiveDate>, _>(row, index),
        FieldType::Range(RangeElem::DateTime) => {
            read::<Range<chrono::DateTime<chrono::Utc>>, _>(row, index)
        }
        FieldType::HStore => read::<HStore, _>(row, index),
        FieldType::Vector(_) => read::<Vector, _>(row, index),
        FieldType::Geometry(_) => read::<Point, _>(row, index),
        _ => Ok(SqlValue::Null),
    }
}

#[cfg(feature = "postgres")]
impl DecodeRow for PgRow {
    /// PG reports the exact column type, so it alone decides.
    fn plan_cell(&self, i: usize, _declared: Option<FieldType>) -> Cell {
        use sqlx::{Column as _, Row as _};
        let ty = self.column(i).type_info();
        first_compatible!(sqlx::Postgres, ty, [
            i64 => Cell::I64,
            i32 => Cell::I32,
            i16 => Cell::I16,
            f64 => Cell::F64,
            f32 => Cell::F32,
            bool => Cell::Bool,
            rust_decimal::Decimal => Cell::Decimal,
            uuid::Uuid => Cell::Uuid,
            chrono::DateTime<chrono::Utc> => Cell::DateTime,
            chrono::NaiveDateTime => Cell::NaiveDateTime,
            chrono::NaiveDate => Cell::Date,
            chrono::NaiveTime => Cell::Time,
            String => Cell::String,
            serde_json::Value => Cell::Json,
            Vec<u8> => Cell::Binary,
        ], pg_only_type(ty)
            .map(Cell::PgOnly)
            .or_else(|| pg_list_type(ty).map(Cell::PgList))
            .unwrap_or(Cell::Null))
    }

    fn decode_cell(&self, i: usize, cell: Cell) -> Result<SqlValue, sqlx::Error> {
        let value = match cell {
            Cell::Uuid => get(self, i).map(SqlValue::Uuid),
            Cell::PgOnly(ty) => match pg_only_value(self, i, ty) {
                Err(e) if range::is_empty_range(&e) => return Err(e),
                read => read.ok(),
            },
            Cell::PgList(elem) => pg_list(self, i, elem).ok(),
            Cell::ScaledDecimal(spec) => {
                return Ok(rescaled(self.decode_cell(i, Cell::Decimal)?, spec))
            }
            other => decode_common(self, i, other),
        };
        Ok(value.unwrap_or(SqlValue::Null))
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
            Some(FieldType::Bool) if ty.name() == "DECIMAL" => return Cell::BoolDecimal,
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
            Some(narrow @ (FieldType::I16 | FieldType::I32)) if ty.name() == "BIGINT" => {
                return Cell::FitInt(narrow)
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
            // A JSON column decodes neither as String nor as bytes.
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
            i64 => Cell::I64,
            f64 => Cell::F64,
            bool => Cell::Bool,
            rust_decimal::Decimal => Cell::Decimal,
            chrono::DateTime<chrono::Utc> => Cell::DateTime,
            chrono::NaiveDateTime => Cell::NaiveDateTime,
            chrono::NaiveDate => Cell::Date,
            chrono::NaiveTime => Cell::Time,
            String => Cell::String,
            Vec<u8> => Cell::Binary,
        ], Cell::Null)
    }

    fn decode_cell(&self, i: usize, cell: Cell) -> Result<SqlValue, sqlx::Error> {
        let value = match cell {
            Cell::U64 => get::<_, u64>(self, i).map(|v| {
                i64::try_from(v).map_or_else(|_| SqlValue::String(v.to_string()), SqlValue::I64)
            }),
            Cell::UuidText => get::<_, String>(self, i)
                .map(|s| uuid::Uuid::parse_str(&s).map_or(SqlValue::String(s), SqlValue::Uuid)),
            Cell::JsonText => get::<_, Vec<u8>>(self, i)
                .map(|b| serde_json::from_slice(&b).map_or(SqlValue::Binary(b), SqlValue::Json)),
            Cell::IntDecimal => get::<_, i64>(self, i).map(|n| SqlValue::Decimal(n.into())),
            Cell::BoolDecimal => get::<_, super::values::DecimalCell>(self, i)
                .map(|d| SqlValue::Bool(!d.0.is_zero())),
            Cell::FitInt(ty) => get::<_, i64>(self, i).map(|n| SqlValue::I64(n).fit_integer(ty)),
            Cell::Decimal => {
                get::<_, super::values::DecimalCell>(self, i).map(|d| SqlValue::Decimal(d.0))
            }
            Cell::ScaledDecimal(spec) => {
                return Ok(rescaled(self.decode_cell(i, Cell::Decimal)?, spec))
            }
            other => decode_common(self, i, other),
        };
        Ok(value.unwrap_or(SqlValue::Null))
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

    fn decode_cell(&self, i: usize, cell: Cell) -> Result<SqlValue, sqlx::Error> {
        Ok(sqlite_cell(self, i, cell))
    }
}

/// Read by the cell's storage class, then shape it by `cell`. Typed
/// reads use `try_get_unchecked`: sqlx checks the declared type, which
/// for an expression column is wrong (a scalar subquery reads as INTEGER).
#[cfg(feature = "sqlite")]
fn sqlite_cell(row: &sqlx::sqlite::SqliteRow, i: usize, cell: Cell) -> SqlValue {
    use sqlx::{Row as _, TypeInfo as _, ValueRef as _};
    let Ok(raw) = row.try_get_raw(i) else {
        return SqlValue::Null;
    };
    // A NULL would decode as `0`.
    if raw.is_null() {
        return SqlValue::Null;
    }
    match raw.type_info().name() {
        "TEXT" => sqlite_text(row, i, cell),
        "BLOB" => match row.try_get_unchecked::<Vec<u8>, _>(i) {
            // sqlx binds a Uuid as 16 raw bytes.
            Ok(b) if cell == Cell::Uuid && b.len() == 16 => {
                uuid::Uuid::from_slice(&b).map_or(SqlValue::Binary(b), SqlValue::Uuid)
            }
            Ok(b) => SqlValue::Binary(b),
            Err(_) => SqlValue::Null,
        },
        "INTEGER" => match row.try_get_unchecked::<i64, _>(i) {
            Ok(v) => sqlite_int(v, cell),
            Err(_) => SqlValue::Null,
        },
        "REAL" => match row.try_get_unchecked::<f64, _>(i) {
            Ok(v) => sqlite_real(v, cell),
            Err(_) => SqlValue::Null,
        },
        _ => SqlValue::Null,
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
        let cell = Cell::ScaledDecimal(DecimalSpec::new(10, 2));
        let text = |v: SqlValue| match v {
            SqlValue::Decimal(d) => d.to_string(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text(sqlite_real(12.5, cell)), "12.50");
        assert_eq!(text(sqlite_int(3, cell)), "3.00");
    }
}
