//! Writes on any [`SqlExecutor`]: the one statement-level path the
//! derive's `_on` and `_tx` methods share.

use std::borrow::Cow;

use super::{write_on, ExecError, InsertReturningPool, SqlExecutor};
use crate::core::{BulkInsertQuery, DeleteQuery, InsertQuery, UpdateQuery};

/// INSERT `query` on `executor`.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn insert_on<'c, E: SqlExecutor<'c>>(
    query: &InsertQuery,
    executor: E,
) -> Result<(), ExecError> {
    insert_cow_on(executor, Cow::Borrowed(query)).await
}

/// [`insert_on`] that moves `query`'s values into the statement.
#[doc(hidden)]
pub async fn insert_owned_on<'c, E: SqlExecutor<'c>>(
    query: InsertQuery,
    executor: E,
) -> Result<(), ExecError> {
    insert_cow_on(executor, Cow::Owned(query)).await
}

async fn insert_cow_on<'c, E: SqlExecutor<'c>>(
    executor: E,
    query: Cow<'_, InsertQuery>,
) -> Result<(), ExecError> {
    query.validate()?;
    let stmt = executor.render(|d| d.compile_insert_cow(query))?;
    write_on(executor, &stmt.sql, stmt.params).await.map(drop)
}

/// INSERT `query` on `executor` and read back its `RETURNING` row (MySQL:
/// the new auto id).
///
/// # Errors
/// [`ExecError::EmptyReturning`] without a `RETURNING` list, else as
/// [`insert_on`].
pub async fn insert_returning_on<'c, E: SqlExecutor<'c>>(
    query: InsertQuery,
    executor: E,
) -> Result<InsertReturningPool, ExecError> {
    if query.returning.is_empty() {
        return Err(ExecError::EmptyReturning);
    }
    query.validate()?;
    executor.insert_returning(query).await
}

/// UPDATE `query` on `executor`; returns the rows it changed.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn update_on<'c, E: SqlExecutor<'c>>(
    query: &UpdateQuery,
    executor: E,
) -> Result<u64, ExecError> {
    query.validate()?;
    let stmt = executor.render(|d| d.compile_update(query))?;
    write_on(executor, &stmt.sql, stmt.params).await
}

/// DELETE `query` on `executor`, with its junction and cascade statements.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it;
/// [`ExecError::AuditUnsupported`] when a raw sqlx executor would cascade
/// into an audited model it cannot audit.
pub async fn delete_on<'c, E: SqlExecutor<'c>>(
    query: &DeleteQuery,
    executor: E,
) -> Result<u64, ExecError> {
    let plan = executor.render(|d| crate::sql::compile_delete_plan(d, query))?;
    if plan.is_one_statement() {
        return write_on(executor, &plan.owner.sql, plan.owner.params).await;
    }
    if !executor.runs_plans() {
        if plan.cascade.is_some() {
            return Err(ExecError::AuditUnsupported {
                table: query.model.table,
                reason: "a raw sqlx executor cannot audit the rows this delete cascades to; \
                         use a Pool, PoolConn or PoolTx",
            });
        }
        // Postgres folds the junction cleanup into the one statement.
        if plan.links.is_empty() {
            return write_on(executor, &plan.owner.sql, plan.owner.params).await;
        }
    }
    executor.run_delete_plan(plan).await
}

/// Bulk INSERT `query` on `executor`, one statement per bind-sized chunk
/// in one transaction; returns its `RETURNING` rows in row order.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it; rows
/// asked of MySQL, or several chunks on a raw sqlx executor, are refused.
pub async fn bulk_insert_on<'c, E: SqlExecutor<'c>>(
    query: &BulkInsertQuery,
    executor: E,
) -> Result<Vec<InsertReturningPool>, ExecError> {
    if query.rows.is_empty() {
        return Ok(Vec::new());
    }
    bulk_insert_owned_on(query.clone(), executor).await
}

/// [`bulk_insert_on`] that moves `query`'s values into the statements.
///
/// # Errors
/// As [`bulk_insert_on`].
#[doc(hidden)]
pub async fn bulk_insert_owned_on<'c, E: SqlExecutor<'c>>(
    mut query: BulkInsertQuery,
    executor: E,
) -> Result<Vec<InsertReturningPool>, ExecError> {
    if query.rows.is_empty() {
        return Ok(Vec::new());
    }
    // MySQL has no RETURNING; a temp table's load needs nothing back.
    if !executor.dialect().supports_returning() || query.model.temporary {
        query.returning.clear();
    }
    executor.bulk_insert(query).await
}
