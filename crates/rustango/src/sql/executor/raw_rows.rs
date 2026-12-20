//! Rows of a raw query read by the database's own column types, with no
//! Rust struct: reports and SQL built at run time.

use std::sync::Arc;

use super::decode::RawReader;
use super::{run_on, BindParams, ExecError, ReusableExecutor};
use crate::core::SqlValue;

/// The result of [`raw_query_rows`]: its column names, also with no rows,
/// and its rows.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RawRows {
    columns: Arc<[String]>,
    rows: Vec<RawRow>,
}

impl RawRows {
    /// The column names, in `SELECT` order.
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The rows, in result order.
    #[must_use]
    pub fn rows(&self) -> &[RawRow] {
        &self.rows
    }

    /// How many rows came back.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

impl IntoIterator for RawRows {
    type Item = RawRow;
    type IntoIter = std::vec::IntoIter<RawRow>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

/// One row of [`RawRows`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RawRow {
    columns: Arc<[String]>,
    values: Vec<SqlValue>,
}

impl RawRow {
    /// The value of the first column called `column`; `None` when there is none.
    /// An SQL `NULL` is `Some(SqlValue::Null)`.
    #[must_use]
    pub fn get(&self, column: &str) -> Option<&SqlValue> {
        let i = self.columns.iter().position(|c| c == column)?;
        self.values.get(i)
    }

    /// The values, in column order.
    #[must_use]
    pub fn values(&self) -> &[SqlValue] {
        &self.values
    }

    /// The values by value, in column order.
    #[must_use]
    pub fn into_values(self) -> Vec<SqlValue> {
        self.values
    }

    /// The row as a JSON object. Decimals, dates and UUIDs become strings,
    /// bytes a list of numbers. Of two columns with one name the first stays.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::with_capacity(self.values.len());
        for (name, v) in self.columns.iter().zip(&self.values) {
            map.entry(name.clone())
                .or_insert_with(|| v.clone().into_json().unwrap_or_default());
        }
        map.into()
    }
}

/// Raw SQL whose columns you do not know up front: each cell is read by the
/// type the database reports, as a [`SqlValue`]. With a known shape use
/// [`raw_query_on`](super::raw_query_on).
///
/// `executor` is a `&Pool` (it joins an open [`atomic`](super::atomic) block),
/// a `&mut PoolTx` or a `&mut PoolConn`.
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::raw_query_rows;
/// let report = raw_query_rows("SELECT id, email FROM users", vec![], pool).await?;
/// println!("{}", report.columns().join(","));
/// for row in report.rows() {
///     println!("{:?}", row.get("email"));
/// }
/// # Ok(()) }
/// ```
///
/// What each backend reports: MySQL has no boolean, so one reads as `0` or
/// `1`. SQLite has no decimal type, and gives the number or text it stored.
///
/// # Errors
/// [`ExecError`] if the driver rejects the SQL, or a cell has a type with no
/// [`SqlValue`] (a PostgreSQL `interval`): cast that column to text.
pub async fn raw_query_rows<E: ReusableExecutor>(
    sql: &str,
    binds: Vec<SqlValue>,
    mut executor: E,
) -> Result<RawRows, ExecError> {
    use super::SqlExecutor as _;
    let params = BindParams::check(executor.again().dialect(), binds)?;
    executor.raw_rows(sql, params).await
}

/// The rows of `sql` on one connection, and its column names: from the rows,
/// or from the prepared statement when there are none.
pub(super) async fn on_one_conn<E: ReusableExecutor>(
    exec: &mut E,
    sql: &str,
    params: BindParams,
) -> Result<RawRows, ExecError> {
    let mut reader = RawReader::default();
    let rows = run_on(exec.again(), sql, params, |row| reader.list(row)).await?;
    let columns: Arc<[String]> = match reader.into_names() {
        Some(names) => names.into(),
        None => exec.columns(sql).await?.into(),
    };
    let rows = rows
        .into_iter()
        .map(|values| RawRow {
            columns: Arc::clone(&columns),
            values,
        })
        .collect();
    Ok(RawRows { columns, rows })
}

/// The column names `sql` returns. After a run on the same connection this
/// is the cached statement: no round trip, and no argument type to guess.
pub(super) async fn statement_columns<'c, E, DB>(
    exec: E,
    sql: &str,
) -> Result<Vec<String>, ExecError>
where
    DB: sqlx::Database,
    E: sqlx::Executor<'c, Database = DB>,
{
    use sqlx::{Column as _, Statement as _};
    let sql = crate::sql::audited::statement(sql.to_owned());
    let stmt = exec.prepare(sql).await?;
    Ok(stmt.columns().iter().map(|c| c.name().to_owned()).collect())
}
