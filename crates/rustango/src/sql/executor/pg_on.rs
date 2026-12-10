//! The Postgres `INSERT … RETURNING` on any sqlx executor, behind
//! [`super::SqlExecutor::insert_returning`].

use sqlx::postgres::{PgArguments, PgRow};
use sqlx::query::Query;

use std::borrow::Cow;

use super::bind_pg;
use super::ExecError;
use super::Postgres;
use crate::core::InsertQuery;
use crate::sql::Dialect as _;

/// Like [`insert_returning_pool`](crate::sql::insert_returning_pool)
/// but accepts any sqlx executor.
///
/// # Errors
/// [`ExecError`] if `returning` is empty, the query is invalid, or the
/// driver rejects it.
pub(crate) async fn pg_insert_returning<'c, E>(
    executor: E,
    held: &crate::sql::temp::Held,
    query: Cow<'_, InsertQuery>,
    names: Option<crate::sql::SchemaNames>,
) -> Result<PgRow, ExecError>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    if query.returning.is_empty() {
        return Err(ExecError::EmptyReturning);
    }
    query.validate()?;
    let stmt = crate::sql::schema_alias::render_in(names, || Postgres.compile_insert_cow(query))?;
    let q: Query<'_, sqlx::Postgres, PgArguments> = crate::sql::audited::query(stmt.sql);
    let q = bind_pg(q, stmt.params, held)?;
    let row = q.fetch_one(executor).await?;
    Ok(row)
}
