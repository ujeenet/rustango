//! `.values()` and `.values_list()`: fetch chosen columns as plain
//! data instead of decoding whole models.
//!
//! [`super::decode`] turns cells into `SqlValue`s; the `fetch_values_*`
//! functions shape the rows into dicts, tuples or a flat list.

use super::{run_on, ExecError, RowRef, SqlExecutor};
use crate::core::{AggregateQuery, SelectQuery, SqlValue};
use crate::sql::Pool;
use crate::sql::{DecodeModel, UpdaterPool as _};

use super::decode::{Declared, RowReader, TypedCol};
use crate::core::joins::joined_key;

/// Cells of a value row: the projection, then each join's columns. Any
/// after them are DISTINCT's ORDER BY helpers, which the row drops.
fn values_width(query: &SelectQuery) -> usize {
    let own = query
        .projection
        .as_ref()
        .map_or_else(|| query.model.scalar_fields().count(), Vec::len);
    own + query.joins.iter().map(|j| j.project.len()).sum::<usize>()
}

/// The model columns a SELECT emits first: its projection, else every
/// field, then each join's projected `alias__col`.
fn select_model_cols(query: &SelectQuery) -> Vec<TypedCol> {
    let model = query.model;
    // A projected `alias.col` reads back as `alias__col`, typed by its join.
    let typed = |c: &'static str| match c.split_once('.') {
        None => (c.into(), model.field_by_column(c).map(Declared::of)),
        Some((alias, col)) => {
            let target = query.joins.iter().find(|j| j.alias == alias);
            let field = target.and_then(|j| j.target.field_by_column(col));
            (joined_key(alias, col).into(), field.map(Declared::of))
        }
    };
    let mut cols: Vec<TypedCol> = match &query.projection {
        Some(cols) => cols.iter().copied().map(typed).collect(),
        None => model.scalar_fields().map(|f| typed(f.column)).collect(),
    };
    for j in &query.joins {
        cols.extend(j.project.iter().map(|&c| {
            let field = j.target.field_by_column(c);
            (joined_key(j.alias, c).into(), field.map(Declared::of))
        }));
    }
    cols
}

/// An aggregate's group columns and expressions, then its totals, as projected.
/// A joined `alias.col` comes back as `alias__col`, typed by the joined model.
/// Totals take [`total_type`]'s type; a sized Decimal reads at its
/// scale. A relation aggregate is typed by its child table's column.
///
/// [`total_type`]: crate::core::value_type::total_type
fn aggregate_cols(query: &AggregateQuery) -> Vec<TypedCol> {
    use crate::core::value_type::{read_type, total_type, ValueType};
    use crate::core::{AggregateExpr, Expr, FieldType, RelAggKind};
    let model = query.model;
    let derived = query.source.iter().flat_map(|s| s.joins.iter());
    let joins = query
        .joins
        .iter()
        .chain(derived)
        .map(|j| (j.alias, j.target));
    let field = |col: &str| crate::core::aggregate_field(model, joins.clone(), col);
    let find = |alias: Option<&str>, col: &str| match alias {
        None => field(col),
        Some(alias) => field(&format!("{alias}.{col}")),
    };
    let groups = query.group_by.iter().map(|&col| {
        let label = match col.split_once('.') {
            None => col.into(),
            Some((alias, c)) => joined_key(alias, c).into(),
        };
        (label, field(col).map(Declared::of))
    });
    let exprs = query
        .group_by_exprs
        .iter()
        .filter_map(|g| Some((g.alias.clone()?, read_type(&g.expr, &find))));
    let related = |e: &Expr| match e {
        // A scalar subquery has one column.
        Expr::AggregateSubquery(q) => aggregate_cols(q).pop()?.1,
        Expr::RelAggregate {
            kind,
            column: Some(c),
            table,
            ..
        } => {
            let entry = crate::core::ModelEntry::for_table(table);
            let t = ValueType::of(entry?.schema.field_by_column(c)?);
            match kind {
                RelAggKind::Sum => (t.ty == FieldType::Decimal).then_some(t),
                RelAggKind::Max | RelAggKind::Min => Some(t),
                RelAggKind::Avg | RelAggKind::Count => None,
            }
        }
        _ => None,
    };
    let totals = query.aggregates.iter().map(|(alias, expr)| {
        let declared = match expr {
            AggregateExpr::RelatedAggregate(e) => related(e),
            _ => total_type(expr, &find),
        };
        (alias.clone(), declared)
    });
    groups.chain(exprs).chain(totals).collect()
}

/// Run a [`SelectQuery`] with a projection and return each row as a
/// map from column name to value. Backs
/// [`crate::query::ValuesQuerySet::fetch`].
///
/// # Errors
/// SQL compilation or driver failure.
pub async fn fetch_values_dict(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
    fetch_values_dict_on(pool, query).await
}

async fn fetch_values_dict_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &SelectQuery,
) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
    let stmt = exec.render(|d| d.compile_select(query))?;
    let mut reader = RowReader::new(|| select_model_cols(query), values_width(query));
    run_on(
        exec,
        &stmt.sql,
        stmt.params,
        move |row| Ok(reader.dict(row)),
    )
    .await
}

/// `fetch_values_dict` for an [`AggregateQuery`]: each row comes
/// back keyed by output-column alias. Backs
/// [`crate::query::AggregateBuilder::fetch`].
///
/// It goes through [`Pool`], so `.annotate(…)` works on every
/// backend. [`crate::query::AggregateBuilder::fetch_on`] does the same
/// on any [`SqlExecutor`].
///
/// # Errors
/// SQL compilation or driver failure.
pub async fn fetch_aggregate_dict(
    query: &AggregateQuery,
    pool: &Pool,
) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
    fetch_aggregate_dict_on(pool, query).await
}

pub(super) async fn fetch_aggregate_dict_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &AggregateQuery,
) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
    let stmt = exec.render(|d| d.compile_aggregate(query))?;
    let mut reader = RowReader::new(|| aggregate_cols(query), usize::MAX);
    run_on(
        exec,
        &stmt.sql,
        stmt.params,
        move |row| Ok(reader.dict(row)),
    )
    .await
}

/// [`fetch_aggregate_dict_on`], where a cell that does not read is an error.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn fetch_aggregate_strict_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &AggregateQuery,
) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
    let stmt = exec.render(|d| d.compile_aggregate(query))?;
    let mut reader = RowReader::new(|| aggregate_cols(query), usize::MAX);
    run_on(exec, &stmt.sql, stmt.params, move |row| {
        Ok(reader.strict_dict(row)?)
    })
    .await
}

/// Run a [`SelectQuery`] with a projection and return each row as a
/// `Vec<SqlValue>` in the projection's column order. Backs
/// [`crate::query::ValuesListQuerySet::fetch`].
///
/// # Errors
/// SQL compilation or driver failure.
pub async fn fetch_values_list(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Vec<Vec<SqlValue>>, ExecError> {
    fetch_values_list_on(pool, query).await
}

pub(crate) async fn fetch_values_list_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &SelectQuery,
) -> Result<Vec<Vec<SqlValue>>, ExecError> {
    let stmt = exec.render(|d| d.compile_select(query))?;
    let mut reader = RowReader::new(|| select_model_cols(query), values_width(query));
    run_on(
        exec,
        &stmt.sql,
        stmt.params,
        move |row| Ok(reader.list(row)),
    )
    .await
}

/// The bound `.values_list_flat::<U>(…)` needs on Postgres. With the
/// feature off it is an empty blanket impl, so such builds compile.
/// See [`super::MaybePgFromRow`].
#[cfg(feature = "postgres")]
pub trait MaybePgScalar:
    for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>
{
}
#[cfg(feature = "postgres")]
impl<T> MaybePgScalar for T where
    T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>
{
}
#[cfg(not(feature = "postgres"))]
pub trait MaybePgScalar {}
#[cfg(not(feature = "postgres"))]
impl<T> MaybePgScalar for T {}

#[cfg(feature = "mysql")]
pub trait MaybeMyScalar: for<'r> sqlx::Decode<'r, sqlx::MySql> + sqlx::Type<sqlx::MySql> {}
#[cfg(feature = "mysql")]
impl<T> MaybeMyScalar for T where T: for<'r> sqlx::Decode<'r, sqlx::MySql> + sqlx::Type<sqlx::MySql> {}
#[cfg(not(feature = "mysql"))]
pub trait MaybeMyScalar {}
#[cfg(not(feature = "mysql"))]
impl<T> MaybeMyScalar for T {}

#[cfg(feature = "sqlite")]
pub trait MaybeSqliteScalar:
    for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>
{
}
#[cfg(feature = "sqlite")]
impl<T> MaybeSqliteScalar for T where
    T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>
{
}
#[cfg(not(feature = "sqlite"))]
pub trait MaybeSqliteScalar {}
#[cfg(not(feature = "sqlite"))]
impl<T> MaybeSqliteScalar for T {}

mod flat_sealed {
    pub trait Sealed {}
}

/// A type the flat `values_list` / `pluck` / `value` decode can return.
/// Sealed; `Option<T>` reads NULL as `None`, a bare `T` errors on NULL.
/// `u8`–`u64` need a build without `postgres`.
pub trait FlatScalar: flat_sealed::Sealed + Send + Unpin + Sized {
    #[doc(hidden)]
    type Cell: MaybePgScalar + MaybeMyScalar + MaybeSqliteScalar + Send + Unpin;
    #[doc(hidden)]
    fn from_cell(cell: Self::Cell) -> Self;
    #[doc(hidden)]
    fn from_null(column: &str) -> Result<Self, sqlx::Error>;
    /// The value at a sized decimal column's scale; only a `Decimal` changes.
    #[doc(hidden)]
    #[must_use]
    fn rescaled(self, _spec: crate::core::DecimalSpec) -> Self {
        self
    }
}

/// The error PG and MySQL raise themselves, so all three agree.
fn unexpected_null(column: &str) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: format!("{column:?}"),
        source: Box::new(sqlx::error::UnexpectedNullError),
    }
}

macro_rules! flat_scalar {
    ($($t:ty),* $(,)?) => {$(
        impl flat_sealed::Sealed for $t {}
        impl flat_sealed::Sealed for Option<$t> {}
        impl FlatScalar for $t {
            type Cell = $t;
            fn from_cell(cell: $t) -> Self {
                cell
            }
            fn from_null(column: &str) -> Result<Self, sqlx::Error> {
                Err(unexpected_null(column))
            }
        }
        impl FlatScalar for Option<$t> {
            type Cell = $t;
            fn from_cell(cell: $t) -> Self {
                Some(cell)
            }
            fn from_null(_: &str) -> Result<Self, sqlx::Error> {
                Ok(None)
            }
        }
    )*};
}

flat_scalar!(
    i8,
    i16,
    i32,
    i64,
    f32,
    f64,
    bool,
    String,
    Vec<u8>,
    serde_json::Value,
    chrono::DateTime<chrono::Utc>,
    chrono::NaiveDateTime,
    chrono::NaiveDate,
    chrono::NaiveTime,
);
impl flat_sealed::Sealed for rust_decimal::Decimal {}
impl flat_sealed::Sealed for Option<rust_decimal::Decimal> {}
impl FlatScalar for rust_decimal::Decimal {
    type Cell = DecimalCell;
    fn from_cell(cell: DecimalCell) -> Self {
        cell.0
    }
    fn from_null(column: &str) -> Result<Self, sqlx::Error> {
        Err(unexpected_null(column))
    }
    fn rescaled(self, spec: crate::core::DecimalSpec) -> Self {
        spec.rescale(self)
    }
}
impl FlatScalar for Option<rust_decimal::Decimal> {
    type Cell = DecimalCell;
    fn from_cell(cell: DecimalCell) -> Self {
        Some(cell.0)
    }
    fn from_null(_: &str) -> Result<Self, sqlx::Error> {
        Ok(None)
    }
    fn rescaled(self, spec: crate::core::DecimalSpec) -> Self {
        self.map(|d| spec.rescale(d))
    }
}
// sqlx-postgres has no unsigned decode (MySQL reads them from UNSIGNED columns).
#[cfg(not(feature = "postgres"))]
flat_scalar!(u8, u16, u32, u64);

/// The one place a UUID cell is decoded. MySQL keeps it as `CHAR(36)` text,
/// and sqlx's `Uuid` there wants 16 raw bytes.
#[doc(hidden)]
pub struct UuidCell(uuid::Uuid);

#[cfg(feature = "postgres")]
impl sqlx::Type<sqlx::Postgres> for UuidCell {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <uuid::Uuid as sqlx::Type<sqlx::Postgres>>::type_info()
    }
    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <uuid::Uuid as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}
#[cfg(feature = "postgres")]
impl<'r> sqlx::Decode<'r, sqlx::Postgres> for UuidCell {
    fn decode(v: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        <uuid::Uuid as sqlx::Decode<sqlx::Postgres>>::decode(v).map(Self)
    }
}
#[cfg(feature = "mysql")]
impl sqlx::Type<sqlx::MySql> for UuidCell {
    fn type_info() -> sqlx::mysql::MySqlTypeInfo {
        <uuid::fmt::Hyphenated as sqlx::Type<sqlx::MySql>>::type_info()
    }
    fn compatible(ty: &sqlx::mysql::MySqlTypeInfo) -> bool {
        <uuid::fmt::Hyphenated as sqlx::Type<sqlx::MySql>>::compatible(ty)
    }
}
#[cfg(feature = "mysql")]
impl<'r> sqlx::Decode<'r, sqlx::MySql> for UuidCell {
    fn decode(v: sqlx::mysql::MySqlValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        <uuid::fmt::Hyphenated as sqlx::Decode<sqlx::MySql>>::decode(v).map(|h| Self(h.into_uuid()))
    }
}
#[cfg(feature = "sqlite")]
impl sqlx::Type<sqlx::Sqlite> for UuidCell {
    fn type_info() -> sqlx::sqlite::SqliteTypeInfo {
        <uuid::Uuid as sqlx::Type<sqlx::Sqlite>>::type_info()
    }
    fn compatible(ty: &sqlx::sqlite::SqliteTypeInfo) -> bool {
        <uuid::Uuid as sqlx::Type<sqlx::Sqlite>>::compatible(ty)
    }
}
#[cfg(feature = "sqlite")]
impl<'r> sqlx::Decode<'r, sqlx::Sqlite> for UuidCell {
    fn decode(v: sqlx::sqlite::SqliteValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        // sqlx binds 16 raw bytes, but a column default or raw SQL may store text.
        let bytes = <&[u8] as sqlx::Decode<sqlx::Sqlite>>::decode(v)?;
        let u = match std::str::from_utf8(bytes) {
            Ok(text) if bytes.len() != 16 => uuid::Uuid::parse_str(text)?,
            _ => uuid::Uuid::from_slice(bytes)?,
        };
        Ok(Self(u))
    }
}

/// The one place a `Decimal` cell is decoded. sqlx-sqlite has no `Decimal`,
/// and a SQLite `NUMERIC` cell holds INTEGER, REAL or TEXT.
#[doc(hidden)]
pub struct DecimalCell(pub(crate) rust_decimal::Decimal);

#[cfg(feature = "postgres")]
impl sqlx::Type<sqlx::Postgres> for DecimalCell {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <rust_decimal::Decimal as sqlx::Type<sqlx::Postgres>>::type_info()
    }
    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <rust_decimal::Decimal as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}
#[cfg(feature = "postgres")]
impl<'r> sqlx::Decode<'r, sqlx::Postgres> for DecimalCell {
    fn decode(v: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        <rust_decimal::Decimal as sqlx::Decode<sqlx::Postgres>>::decode(v).map(Self)
    }
}
#[cfg(feature = "mysql")]
impl sqlx::Type<sqlx::MySql> for DecimalCell {
    fn type_info() -> sqlx::mysql::MySqlTypeInfo {
        <rust_decimal::Decimal as sqlx::Type<sqlx::MySql>>::type_info()
    }
    fn compatible(ty: &sqlx::mysql::MySqlTypeInfo) -> bool {
        <rust_decimal::Decimal as sqlx::Type<sqlx::MySql>>::compatible(ty)
    }
}
#[cfg(feature = "mysql")]
impl<'r> sqlx::Decode<'r, sqlx::MySql> for DecimalCell {
    fn decode(v: sqlx::mysql::MySqlValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        let text = <&str as sqlx::Decode<sqlx::MySql>>::decode(v)?;
        Ok(Self(crate::sql::mysql::decimal_from_text(text)?))
    }
}
#[cfg(feature = "sqlite")]
impl sqlx::Type<sqlx::Sqlite> for DecimalCell {
    fn type_info() -> sqlx::sqlite::SqliteTypeInfo {
        <f64 as sqlx::Type<sqlx::Sqlite>>::type_info()
    }
    fn compatible(_: &sqlx::sqlite::SqliteTypeInfo) -> bool {
        true
    }
}
#[cfg(feature = "sqlite")]
impl<'r> sqlx::Decode<'r, sqlx::Sqlite> for DecimalCell {
    fn decode(v: sqlx::sqlite::SqliteValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        use rust_decimal::Decimal;
        use sqlx::{TypeInfo as _, ValueRef as _};
        let d = match v.type_info().name() {
            "INTEGER" => Decimal::from(<i64 as sqlx::Decode<sqlx::Sqlite>>::decode(v)?),
            "REAL" => Decimal::try_from(<f64 as sqlx::Decode<sqlx::Sqlite>>::decode(v)?)?,
            _ => {
                let s = <&str as sqlx::Decode<sqlx::Sqlite>>::decode(v)?.trim();
                s.parse::<Decimal>()
                    .or_else(|_| Decimal::from_scientific(s))?
            }
        };
        Ok(Self(d))
    }
}

impl flat_sealed::Sealed for uuid::Uuid {}
impl flat_sealed::Sealed for Option<uuid::Uuid> {}
impl FlatScalar for uuid::Uuid {
    type Cell = UuidCell;
    fn from_cell(cell: UuidCell) -> Self {
        cell.0
    }
    fn from_null(column: &str) -> Result<Self, sqlx::Error> {
        Err(unexpected_null(column))
    }
}
impl FlatScalar for Option<uuid::Uuid> {
    type Cell = UuidCell;
    fn from_cell(cell: UuidCell) -> Self {
        Some(cell.0)
    }
    fn from_null(_: &str) -> Result<Self, sqlx::Error> {
        Ok(None)
    }
}

// A `TextEnum` decodes through its own sqlx impls, which the derive emits.
impl<E: crate::core::TextEnum> flat_sealed::Sealed for E {}
impl<E: crate::core::TextEnum> flat_sealed::Sealed for Option<E> {}
impl<E> FlatScalar for E
where
    E: crate::core::TextEnum + MaybePgScalar + MaybeMyScalar + MaybeSqliteScalar,
{
    type Cell = E;
    fn from_cell(cell: E) -> Self {
        cell
    }
    fn from_null(column: &str) -> Result<Self, sqlx::Error> {
        Err(unexpected_null(column))
    }
}
impl<E> FlatScalar for Option<E>
where
    E: crate::core::TextEnum + MaybePgScalar + MaybeMyScalar + MaybeSqliteScalar,
{
    type Cell = E;
    fn from_cell(cell: E) -> Self {
        Some(cell)
    }
    fn from_null(_: &str) -> Result<Self, sqlx::Error> {
        Ok(None)
    }
}

impl<T> flat_sealed::Sealed for sqlx::types::Json<T> {}
impl<T> flat_sealed::Sealed for Option<sqlx::types::Json<T>> {}
impl<T> FlatScalar for sqlx::types::Json<T>
where
    T: serde::de::DeserializeOwned + Send + Unpin + 'static,
{
    type Cell = Self;
    fn from_cell(cell: Self) -> Self {
        cell
    }
    fn from_null(column: &str) -> Result<Self, sqlx::Error> {
        Err(unexpected_null(column))
    }
}
impl<T> FlatScalar for Option<sqlx::types::Json<T>>
where
    T: serde::de::DeserializeOwned + Send + Unpin + 'static,
{
    type Cell = sqlx::types::Json<T>;
    fn from_cell(cell: Self::Cell) -> Self {
        Some(cell)
    }
    fn from_null(_: &str) -> Result<Self, sqlx::Error> {
        Ok(None)
    }
}

#[cfg(test)]
mod flat_scalar_tests {
    fn is_flat<U: super::FlatScalar>() {}

    /// The types `pluck_pairs` decoded before `FlatScalar` narrowed it.
    #[test]
    fn small_ints_and_json_are_flat_scalars() {
        is_flat::<i8>();
        is_flat::<Option<i8>>();
        is_flat::<sqlx::types::Json<Vec<String>>>();
        is_flat::<Option<sqlx::types::Json<Vec<String>>>>();
    }

    #[cfg(not(feature = "postgres"))]
    #[test]
    fn unsigned_ints_are_flat_scalars_without_postgres() {
        is_flat::<u8>();
        is_flat::<u16>();
        is_flat::<u32>();
        is_flat::<Option<u64>>();
    }

    /// `pluck::<Decimal>` compiled before `FlatScalar`; keep it that way.
    #[test]
    fn decimal_is_a_flat_scalar() {
        is_flat::<rust_decimal::Decimal>();
        is_flat::<Option<rust_decimal::Decimal>>();
    }
}

/// Decode column 0, checking NULL first: sqlx-sqlite reads NULL as `0`.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
fn decode_flat<R, U>(row: &R) -> Result<U, sqlx::Error>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    U: FlatScalar,
    U::Cell: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    decode_cell(row, 0)
}

/// Decode column `index` the same NULL-checked way.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
fn decode_cell<R, U>(row: &R, index: usize) -> Result<U, sqlx::Error>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    U: FlatScalar,
    U::Cell: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    use sqlx::Column as _;
    if super::row_to_json::cell_is_null(row, index) {
        let name = row.columns().get(index).map(|c| c.name().to_owned());
        return U::from_null(name.as_deref().unwrap_or("?"));
    }
    row.try_get::<U::Cell, _>(index).map(U::from_cell)
}

/// Decode the named column of a MySQL row through [`FlatScalar`], for
/// macro-emitted code; a missing column is an error, not NULL.
///
/// # Errors
/// The driver's decode error, or NULL for a bare `U`.
#[cfg(feature = "mysql")]
#[doc(hidden)]
pub fn try_get_flat_my<U: FlatScalar>(
    row: &crate::sql::MyReturningRow,
    name: &str,
) -> Result<U, sqlx::Error> {
    use sqlx::{Row as _, ValueRef as _};
    if row.try_get_raw(name)?.is_null() {
        return U::from_null(name);
    }
    row.try_get::<U::Cell, _>(name).map(U::from_cell)
}

#[cfg(not(feature = "mysql"))]
#[doc(hidden)]
#[allow(clippy::missing_errors_doc)]
pub fn try_get_flat_my<U>(row: &crate::sql::MyReturningRow, _name: &str) -> Result<U, sqlx::Error> {
    match *row {}
}

/// Decode the named column of any backend's row through [`FlatScalar`], for
/// macro-emitted code (a `Decimal` field, which sqlx-sqlite cannot decode).
///
/// # Errors
/// The driver's decode error, or NULL for a bare `U`.
#[doc(hidden)]
pub fn try_get_flat<R, U>(row: &R, name: &str) -> Result<U, sqlx::Error>
where
    R: sqlx::Row,
    for<'n> &'n str: sqlx::ColumnIndex<R>,
    U: FlatScalar,
    U::Cell: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    use sqlx::ValueRef as _;
    if row.try_get_raw(name)?.is_null() {
        return U::from_null(name);
    }
    row.try_get::<U::Cell, _>(name).map(U::from_cell)
}

/// Column `i` of `row`, for a by-position decoder. A failure names the
/// column as a by-name read would.
///
/// # Errors
/// The driver's decode error.
#[doc(hidden)]
#[inline]
pub fn try_get_at<'r, R, T>(
    row: &'r R,
    at: crate::sql::ByPosition,
    i: usize,
    name: &str,
) -> Result<T, sqlx::Error>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    T: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    let cell = if at.types_checked() {
        row.try_get_unchecked(i)
    } else {
        row.try_get(i)
    };
    cell.map_err(|e| match e {
        sqlx::Error::ColumnDecode { source, .. } => sqlx::Error::ColumnDecode {
            index: format!("{name:?}"),
            source,
        },
        e => e,
    })
}

/// Whether column `i` of `row` takes `T`, as sqlx's per-cell check decides.
#[doc(hidden)]
#[must_use]
pub fn column_takes<R, T>(row: &R, i: usize) -> bool
where
    R: sqlx::Row,
    T: sqlx::Type<R::Database>,
{
    use sqlx::{Column as _, TypeInfo as _};
    row.columns().get(i).is_some_and(|c| {
        let ty = c.type_info();
        ty.is_null() || T::compatible(ty)
    })
}

/// [`try_get_flat`] at a sized decimal field's scale, for macro-emitted code.
///
/// # Errors
/// As [`try_get_flat`].
#[doc(hidden)]
pub fn try_get_flat_scaled<R, U>(
    row: &R,
    name: &str,
    spec: crate::core::DecimalSpec,
) -> Result<U, sqlx::Error>
where
    R: sqlx::Row,
    for<'n> &'n str: sqlx::ColumnIndex<R>,
    U: FlatScalar,
    U::Cell: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    try_get_flat::<R, U>(row, name).map(|v| v.rescaled(spec))
}

/// SQLite twin of [`try_get_flat_my`]: a UUID a column default wrote is TEXT.
///
/// # Errors
/// The driver's decode error, or NULL for a bare `U`.
#[cfg(feature = "sqlite")]
#[doc(hidden)]
pub fn try_get_flat_sqlite<U: FlatScalar>(
    row: &crate::sql::SqliteReturningRow,
    name: &str,
) -> Result<U, sqlx::Error> {
    use sqlx::{Row as _, ValueRef as _};
    if row.try_get_raw(name)?.is_null() {
        return U::from_null(name);
    }
    row.try_get::<U::Cell, _>(name).map(U::from_cell)
}

#[cfg(not(feature = "sqlite"))]
#[doc(hidden)]
#[allow(clippy::missing_errors_doc)]
pub fn try_get_flat_sqlite<U>(
    row: &crate::sql::SqliteReturningRow,
    _name: &str,
) -> Result<U, sqlx::Error> {
    match *row {}
}

/// Decode a `(K, V)` row, each cell NULL-checked.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
fn decode_pair<R, K, V>(row: &R) -> Result<(K, V), sqlx::Error>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    K: FlatScalar,
    V: FlatScalar,
    K::Cell: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    V::Cell: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    Ok((decode_cell(row, 0)?, decode_cell(row, 1)?))
}

/// Run a one-column [`SelectQuery`] and decode each row's only cell
/// into `U` — the flat form of `.values_list()`.
///
/// # Errors
/// SQL compilation or driver failure, including a decode error when
/// `U` does not match the column's type or a bare `U` meets NULL.
pub async fn fetch_values_flat<U: FlatScalar>(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Vec<U>, ExecError> {
    fetch_values_flat_on(pool, query).await
}

pub(crate) async fn fetch_values_flat_on<'c, U: FlatScalar, E: SqlExecutor<'c>>(
    exec: E,
    query: &SelectQuery,
) -> Result<Vec<U>, ExecError> {
    let stmt = exec.render(|d| d.compile_select(query))?;
    let spec = col_spec(&select_model_cols(query), 0);
    run_on(exec, &stmt.sql, stmt.params, |row| {
        let v: U = match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => decode_flat(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => decode_flat(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => decode_flat(r),
        }?;
        Ok(at_scale(v, spec))
    })
    .await
}

/// The decimal size of result column `i`'s field, if it has one.
fn col_spec(cols: &[TypedCol], i: usize) -> Option<crate::core::DecimalSpec> {
    cols.get(i).and_then(|(_, d)| d.and_then(|d| d.scale))
}

/// `v` at a sized decimal column's scale; one branch per row otherwise.
fn at_scale<U: FlatScalar>(v: U, spec: Option<crate::core::DecimalSpec>) -> U {
    match spec {
        Some(spec) => v.rescaled(spec),
        None => v,
    }
}

/// [`fetch_values_flat_on`] for a one-column [`AggregateQuery`].
async fn fetch_aggregate_flat_on<'c, U: FlatScalar, E: SqlExecutor<'c>>(
    exec: E,
    query: &AggregateQuery,
) -> Result<Vec<U>, ExecError> {
    let stmt = exec.render(|d| d.compile_aggregate(query))?;
    let spec = col_spec(&aggregate_cols(query), 0);
    run_on(exec, &stmt.sql, stmt.params, |row| {
        let v: U = match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => decode_flat(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => decode_flat(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => decode_flat(r),
        }?;
        Ok(at_scale(v, spec))
    })
    .await
}

/// Run a two-column [`SelectQuery`] and decode each row into
/// `(K, V)`. Backs [`crate::query::QuerySet::pluck_pairs`].
///
/// # Errors
/// SQL compilation or driver failure, including a decode error when
/// `K` or `V` does not match its column's type.
pub async fn fetch_values_pairs<K, V>(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Vec<(K, V)>, ExecError>
where
    K: FlatScalar,
    V: FlatScalar,
{
    let stmt = pool.render(|d| d.compile_select(query))?;
    let cols = select_model_cols(query);
    let (ks, vs) = (col_spec(&cols, 0), col_spec(&cols, 1));
    run_on(pool, &stmt.sql, stmt.params, |row| {
        let (k, v): (K, V) = match row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres(r) => decode_pair(r),
            #[cfg(feature = "mysql")]
            RowRef::Mysql(r) => decode_pair(r),
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite(r) => decode_pair(r),
        }?;
        Ok((at_scale(k, ks), at_scale(v, vs)))
    })
    .await
}

// Bridge methods on the values builders so callers chain `.fetch(&pool)`.

impl<T: crate::core::Model> crate::query::ValuesQuerySet<T> {
    /// Run the projection and return one map per row.
    ///
    /// # Errors
    /// - [`ExecError::Query`] when the SQL fails to compile, for
    ///   example on a misspelled column.
    /// - [`ExecError::Driver`] for driver, network or decode failures.
    pub async fn fetch(
        self,
        pool: &Pool,
    ) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
        let q = self.compile()?;
        fetch_values_dict(&q, pool).await
    }
}

impl<T: crate::core::Model> crate::query::ValuesQuerySet<T> {
    /// [`Self::fetch`] on a [`SqlExecutor`], e.g. a held [`crate::sql::PoolConn`]
    /// or a schema-mode tenant's connection, which holds its `search_path`.
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn fetch_on<'c, E: SqlExecutor<'c>>(
        self,
        exec: E,
    ) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
        let q = self.compile()?;
        fetch_values_dict_on(exec, &q).await
    }
}

impl<T: crate::core::Model> crate::query::AggregateBuilder<T> {
    /// Run the aggregate query and return one map per row, keyed by
    /// output-column name.
    ///
    /// This backs every `.aggregate()` and `.annotate(…)` chain,
    /// including [`crate::query::QuerySet::annotate_count`] and its
    /// siblings, where each row carries the parent's own columns plus
    /// the derived one.
    ///
    /// # Errors
    /// - [`ExecError::Query`] when the SQL fails to compile, for
    ///   example on an unknown relation or a bad GROUP BY.
    /// - [`ExecError::Driver`] for driver, network or decode failures.
    pub async fn fetch(
        self,
        pool: &Pool,
    ) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
        let q = self.compile()?;
        fetch_aggregate_dict(&q, pool).await
    }

    /// [`Self::fetch`] on a [`SqlExecutor`]. See
    /// [`crate::query::QuerySet::fetch_on`].
    ///
    /// ```ignore
    /// SetLog::objects()
    ///     .values(&["member_id"])
    ///     .annotate("total", sum("volume").into())
    ///     .fetch_on(&mut conn)
    ///     .await?;
    /// ```
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn fetch_on<'c, E: SqlExecutor<'c>>(
        self,
        exec: E,
    ) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError> {
        let q = self.compile()?;
        fetch_aggregate_dict_on(exec, &q).await
    }
}

impl<T: crate::core::Model> crate::query::ValuesListQuerySet<T> {
    /// Execute the projection and return rows as `Vec<Vec<SqlValue>>`.
    ///
    /// # Errors
    /// As [`crate::query::ValuesQuerySet::fetch`].
    pub async fn fetch(self, pool: &Pool) -> Result<Vec<Vec<SqlValue>>, ExecError> {
        let q = self.compile()?;
        fetch_values_list(&q, pool).await
    }

    /// [`Self::fetch`] on a [`SqlExecutor`].
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn fetch_on<'c, E: SqlExecutor<'c>>(
        self,
        exec: E,
    ) -> Result<Vec<Vec<SqlValue>>, ExecError> {
        let q = self.compile()?;
        fetch_values_list_on(exec, &q).await
    }
}

impl<T: crate::core::Model> crate::query::QuerySet<T> {
    /// Read one column from the matching rows into a `Vec<U>`.
    ///
    /// ```ignore
    /// let titles: Vec<String> = Post::objects()
    ///     .filter("published", true)
    ///     .pluck::<String>("title", &pool).await?;
    /// ```
    ///
    /// `U` is a [`FlatScalar`]: `i64`, `String`, `bool`, `f64` and the
    /// like, or `Option<_>` of one for a nullable column. Unlike `Model::pluck`, this respects the queryset's
    /// filters, ordering and limits.
    ///
    /// # Errors
    /// As [`crate::query::ValuesFlatQuerySet::fetch`].
    pub async fn pluck<U>(self, col: &'static str, pool: &Pool) -> Result<Vec<U>, ExecError>
    where
        U: FlatScalar,
    {
        self.values_list_flat(col).fetch::<U>(pool).await
    }

    /// [`Self::pluck`] of the primary key, whose name comes from the
    /// model's schema so the call site need not repeat it.
    ///
    /// ```ignore
    /// let ids: Vec<i64> = Post::objects()
    ///     .filter("published", true)
    ///     .pks::<i64>(&pool).await?;
    /// ```
    ///
    /// # Errors
    /// `ExecError::Query(QueryError::UnknownField)` when the model
    /// has no primary key, otherwise as [`Self::pluck`].
    pub async fn pks<K>(self, pool: &Pool) -> Result<Vec<K>, ExecError>
    where
        K: FlatScalar,
    {
        let pk_col = T::SCHEMA.primary_key().map(|f| f.column).ok_or_else(|| {
            ExecError::Query(crate::core::QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: "<pk>".to_string(),
            })
        })?;
        self.pluck::<K>(pk_col, pool).await
    }

    /// Read two columns from the matching rows into `Vec<(K, V)>`.
    /// Collect it into a map at the call site if you want lookups.
    /// The key column comes first, matching the tuple.
    ///
    /// ```ignore
    /// let pairs: Vec<(i64, String)> = Post::objects()
    ///     .filter("published", true)
    ///     .pluck_pairs::<i64, String>("id", "title", &pool).await?;
    /// let map: std::collections::BTreeMap<_, _> = pairs.into_iter().collect();
    /// ```
    ///
    /// # Errors
    /// As [`crate::sql::FetcherPool::fetch`], plus a decode error
    /// when `K` or `V` does not match its column's type.
    pub async fn pluck_pairs<K, V>(
        self,
        key_col: &'static str,
        value_col: &'static str,
        pool: &Pool,
    ) -> Result<Vec<(K, V)>, ExecError>
    where
        K: FlatScalar,
        V: FlatScalar,
    {
        let q = self.values_list(&[key_col, value_col]).compile()?;
        fetch_values_pairs::<K, V>(&q, pool).await
    }

    /// Read one column from the first matching row, or `None` when
    /// nothing matches. The query carries `LIMIT 1`, so the database
    /// does not build rows you will not read.
    ///
    /// ```ignore
    /// let email: Option<String> = User::objects()
    ///     .filter("id", 1_i64)
    ///     .value::<String>("email", &pool).await?;
    /// ```
    ///
    /// Unlike `Model::value`, this respects the queryset's filters
    /// and ordering when picking the row.
    ///
    /// # Errors
    /// As [`crate::query::ValuesFlatQuerySet::first`].
    pub async fn value<U>(self, col: &'static str, pool: &Pool) -> Result<Option<U>, ExecError>
    where
        U: FlatScalar,
    {
        self.values_list_flat(col).first::<U>(pool).await
    }

    /// Render this queryset to SQL in the pool's dialect, without
    /// running it. Handy for debugging, logging and snapshot tests.
    ///
    /// It is the text [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch)
    /// sends, with placeholders in place of the bound values. Use
    /// [`Self::to_compiled`] when you need those too, or
    /// [`Self::to_sql_with_binds`] to read them in the text.
    ///
    /// ```ignore
    /// let sql = Post::objects()
    ///     .filter("published", true)
    ///     .order_by(&[("created_at", true)])
    ///     .limit(10)
    ///     .to_sql(&pool)?;
    /// // -> "SELECT … FROM \"post\" WHERE \"published\" = $1 …"
    /// ```
    ///
    /// # Errors
    /// [`ExecError::Query`] when the queryset fails to compile, and
    /// [`ExecError::Sql`] from the dialect's writer.
    pub fn to_sql(self, pool: &Pool) -> Result<String, ExecError> {
        Ok(self.to_compiled(pool)?.sql)
    }

    /// [`Self::to_sql`] with each bound value written in place of its
    /// placeholder, for a log line or a debug session.
    ///
    /// **For reading only: never run this text.** The values are not
    /// escaped for every server mode, and one the text cannot hold (bytes)
    /// is only described.
    ///
    /// The values are shown as they are, so passwords and tokens you filter
    /// by are in the text too. Log [`Self::to_sql`] where that matters.
    ///
    /// ```no_run
    /// # use rustango::sql::{ExecError, Pool};
    /// # #[derive(rustango::Model)]
    /// # #[rustango(table = "post")]
    /// # pub struct Post {
    /// #     #[rustango(primary_key)]
    /// #     id: i64,
    /// #     published: bool,
    /// # }
    /// # fn show(pool: &Pool) -> Result<(), ExecError> {
    /// let sql = Post::objects().filter("published", true).to_sql_with_binds(pool)?;
    /// // -> "SELECT … FROM \"post\" WHERE \"published\" = TRUE"
    /// # Ok(()) }
    /// # fn main() {}
    /// ```
    ///
    /// # Errors
    /// As [`Self::to_sql`].
    pub fn to_sql_with_binds(self, pool: &Pool) -> Result<String, ExecError> {
        Ok(self.to_compiled(pool)?.with_binds_shown(pool.dialect()))
    }

    /// `SELECT SUM(col)` over the matching rows, or `Ok(None)` when
    /// none match. `col` is a typed column (`Post::views`) or a field
    /// name. `Model::sum` is this over the default queryset.
    ///
    /// # Errors
    /// As [`crate::sql::fetch_aggregate_pool`], plus
    /// `ExecError::Query(QueryError::UnknownField)` when the model
    /// has no such column.
    pub async fn sum<U>(
        self,
        col: impl crate::core::ColumnOf<'_, T>,
        pool: &Pool,
    ) -> Result<Option<U>, ExecError>
    where
        Option<U>: FlatScalar,
    {
        self.queryset_aggregate_one::<U>(col.field_name(), crate::core::AggregateExpr::Sum, pool)
            .await
    }

    /// Fetch one page of rows and the matching total, as
    /// `(rows, total)`. Unlike `Model::paginate`, the total counts
    /// only rows the queryset's filters match.
    ///
    /// It runs two queries, a `COUNT(*)` and the page itself, both
    /// with the same WHERE clause.
    ///
    /// `page` starts at 1, so `paginate(1, 10)` gives the first ten
    /// rows and `paginate(2, 10)` the next ten. An unordered queryset
    /// pages in PK order.
    ///
    /// # Errors
    /// As [`crate::sql::CounterPool::count`] and
    /// [`crate::sql::FetcherPool::fetch`].
    pub async fn paginate(
        self,
        page: i64,
        per_page: i64,
        pool: &Pool,
    ) -> Result<(Vec<T>, i64), ExecError>
    where
        T: crate::core::Model + crate::sql::DecodeModel,
    {
        use crate::sql::{CounterPool as _, FetcherPool as _};
        let total = <crate::query::QuerySet<T> as ::core::clone::Clone>::clone(&self)
            .count(pool)
            .await?;
        let offset = crate::query::list_params::page_offset(page, per_page);
        let rows = self
            .ordered_or_by_pk()
            .limit(per_page)
            .offset(offset)
            .fetch(pool)
            .await?;
        Ok((rows, total))
    }

    /// [`Self::sum`] as an average.
    ///
    /// # Errors
    /// As [`Self::sum`].
    pub async fn avg<U>(
        self,
        col: impl crate::core::ColumnOf<'_, T>,
        pool: &Pool,
    ) -> Result<Option<U>, ExecError>
    where
        Option<U>: FlatScalar,
    {
        self.queryset_aggregate_one::<U>(col.field_name(), crate::core::AggregateExpr::Avg, pool)
            .await
    }

    /// [`Self::sum`] as a minimum.
    ///
    /// # Errors
    /// As [`Self::sum`].
    pub async fn min<U>(
        self,
        col: impl crate::core::ColumnOf<'_, T>,
        pool: &Pool,
    ) -> Result<Option<U>, ExecError>
    where
        Option<U>: FlatScalar,
    {
        self.queryset_aggregate_one::<U>(col.field_name(), crate::core::AggregateExpr::Min, pool)
            .await
    }

    /// [`Self::sum`] as a maximum.
    ///
    /// # Errors
    /// As [`Self::sum`].
    pub async fn max<U>(
        self,
        col: impl crate::core::ColumnOf<'_, T>,
        pool: &Pool,
    ) -> Result<Option<U>, ExecError>
    where
        Option<U>: FlatScalar,
    {
        self.queryset_aggregate_one::<U>(col.field_name(), crate::core::AggregateExpr::Max, pool)
            .await
    }

    /// Shared body of `sum`, `avg`, `min` and `max`. It checks the
    /// column against the model, moves the queryset's filters into
    /// the aggregate's WHERE clause, and returns the one value.
    async fn queryset_aggregate_one<U>(
        self,
        col: &str,
        build: fn(&'static str) -> crate::core::AggregateExpr,
        pool: &Pool,
    ) -> Result<Option<U>, ExecError>
    where
        Option<U>: FlatScalar,
    {
        let col_static = crate::sql::model_shortcuts::resolve_col::<T>(col)?;
        let Some(select_q) = self.compile_unless_none()? else {
            return Ok(None);
        };
        // One aggregate column, so the tuple decode lines up.
        let aggregate_q = crate::core::AggregateQuery::over_select(
            select_q,
            vec![("v".into(), build(col_static))],
        );
        // Decoded as `FlatScalar`: sqlx-sqlite has no `Decimal`.
        let rows: Vec<Option<U>> = fetch_aggregate_flat_on(pool, &aggregate_q).await?;
        Ok(rows.into_iter().next().flatten())
    }

    /// [`Self::to_sql`] plus the bound parameters, as a
    /// [`crate::sql::CompiledStatement`]. Its `Debug` shows the text and how
    /// many values there are, not the values; read those with `params()`.
    ///
    /// # Errors
    /// As [`Self::to_sql`].
    pub fn to_compiled(self, pool: &Pool) -> Result<crate::sql::CompiledStatement, ExecError> {
        let q = self.compile()?;
        let stmt = pool.render(|d| d.compile_select(&q))?;
        Ok(stmt)
    }
}

impl<T> crate::query::QuerySet<T>
where
    T: crate::core::Model + DecodeModel,
{
    /// `UPDATE … SET col = col + by` over the matching rows.
    /// Returns the number of rows affected. Unlike
    /// `Model::increment_each`, this respects the queryset's
    /// filters, so you can bump a counter on some rows only.
    ///
    /// A negative `by` subtracts; [`Self::decrement`] reads better
    /// at the call site.
    ///
    /// ```ignore
    /// Post::objects()
    ///     .filter("published", true)
    ///     .increment("views", 1, &pool)
    ///     .await?;
    /// ```
    ///
    /// # Errors
    /// As [`UpdaterPool::execute`](crate::sql::UpdaterPool::execute),
    /// plus [`ExecError::Query`] with `QueryError::UnknownField` when
    /// `col` is not a declared field on `T`.
    pub async fn increment(self, col: &str, by: i64, pool: &Pool) -> Result<u64, ExecError> {
        let col_static = crate::sql::model_shortcuts::resolve_col::<T>(col)?;
        self.update()
            .set_expr(
                col,
                crate::sql::model_shortcuts::add_signed_expr(col_static, by),
            )
            .execute(pool)
            .await
    }

    /// [`Self::increment`] the other way, subtracting `by`.
    ///
    /// ```ignore
    /// User::objects()
    ///     .filter("vip", true)
    ///     .decrement("credits", 10, &pool)
    ///     .await?;
    /// ```
    ///
    /// # Errors
    /// As [`Self::increment`].
    pub async fn decrement(self, col: &str, by: i64, pool: &Pool) -> Result<u64, ExecError> {
        self.increment(col, -by, pool).await
    }
}

impl<T: crate::core::Model> crate::query::ValuesFlatQuerySet<T> {
    /// Run the one-column projection and decode each cell into `U`.
    ///
    /// # Errors
    /// As [`crate::query::ValuesQuerySet::fetch`], plus a decode
    /// error when `U` does not match the column's type.
    pub async fn fetch<U>(self, pool: &Pool) -> Result<Vec<U>, ExecError>
    where
        U: FlatScalar,
    {
        let q = self.compile()?;
        fetch_values_flat::<U>(&q, pool).await
    }

    /// Return the first row's cell, or `None` when nothing matches.
    /// It adds `LIMIT 1`, so unlike [`Self::fetch`] the database
    /// does not build rows you will not read.
    ///
    /// ```ignore
    /// let name: Option<String> = User::objects()
    ///     .filter("id", 1_i64)
    ///     .values_list_flat("name")
    ///     .first::<String>(&pool).await?;
    /// ```
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn first<U>(self, pool: &Pool) -> Result<Option<U>, ExecError>
    where
        U: FlatScalar,
    {
        self.first_on(pool).await
    }

    /// [`Self::fetch`] on a [`SqlExecutor`].
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn fetch_on<'c, U: FlatScalar>(
        self,
        exec: impl SqlExecutor<'c>,
    ) -> Result<Vec<U>, ExecError> {
        let q = self.compile()?;
        fetch_values_flat_on(exec, &q).await
    }

    /// [`Self::first`] on a [`SqlExecutor`].
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn first_on<'c, U: FlatScalar>(
        self,
        exec: impl SqlExecutor<'c>,
    ) -> Result<Option<U>, ExecError> {
        // Rebuild with `LIMIT 1`. `compile()` consumes `self.qs`, so
        // the limit has to go on through the builder.
        let col = self.col;
        let qs = self.qs.limit(1);
        let q = crate::query::ValuesFlatQuerySet { qs, col }.compile()?;
        let rows: Vec<U> = fetch_values_flat_on(exec, &q).await?;
        Ok(rows.into_iter().next())
    }
}
