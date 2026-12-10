//! Shared internals for the model shortcuts (`value`, `increment`,
//! `increment_each`). Each one builds a `QuerySet`, so the model's global
//! scopes apply.
//!
//! These functions are **hidden from the public API** — the shortcut
//! traits in [`crate::orm::shortcuts`] are the user-facing surface.

use crate::core::{Expr, Model, QueryError, SqlValue, UpdateQuery, F};
use crate::query::QuerySet;
use crate::sql::executor::{DecodeModel, UpdaterPool as _};
use crate::sql::{ExecError, Pool};

/// Resolve a runtime `&str` column name to the SCHEMA-registered
/// `&'static str` for use in `F()` expressions and the strongly-
/// typed builder API.
///
/// Surfaces unknown columns as
/// `ExecError::Query(QueryError::UnknownField)` keyed by the
/// model's SCHEMA name. Used by the macro-emitted shortcuts
/// (`value` / `increment` / `increment_each`) — kept in one place so the error
/// message + field-not-found mapping stays consistent.
///
/// # Errors
/// `ExecError::Query(QueryError::UnknownField)` when the model
/// has no field with that name.
pub fn resolve_col<T: Model>(col: &str) -> Result<&'static str, ExecError> {
    Ok(T::SCHEMA
        .field(col)
        .ok_or_else(|| {
            ExecError::Query(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: col.to_string(),
            })
        })?
        .column)
}

/// Build a `<col_static> + signed_by` expression. Subtracts when
/// `signed_by` is negative. Used by [`increment_one_pool`] /
/// [`increment_all_query`] to construct the SET clause without
/// re-doing the `F() + Literal()` boilerplate per-model.
#[must_use]
pub fn add_signed_expr(col_static: &'static str, signed_by: i64) -> Expr {
    F(col_static) + Expr::Literal(SqlValue::I64(signed_by))
}

/// Apply `col = col + by` (signed) on the single row whose primary
/// key equals `this_pk`. Backs the `Model::increment` /
/// `Model::decrement` instance methods.
///
/// `pk_field` is the model's primary-key field name as a `&'static
/// str` so the macro can pass `stringify!(#pk_ident)`.
///
/// # Errors
/// As [`UpdaterPool::execute`](crate::sql::UpdaterPool::execute);
/// or [`ExecError::Query`] with `QueryError::UnknownField` when `col`
/// does not match any model field.
pub async fn increment_one_pool<T>(
    pk_field: &'static str,
    this_pk: SqlValue,
    col: &str,
    by: i64,
    pool: &Pool,
) -> Result<u64, ExecError>
where
    T: Model + DecodeModel,
{
    increment_one::<T>(pk_field, this_pk, col, by)?
        .execute(pool)
        .await
}

/// [`increment_one_pool`] on any [`SqlExecutor`](crate::sql::SqlExecutor).
/// An audited model is refused, as by every `_on` write.
///
/// # Errors
/// As [`increment_one_pool`]; [`ExecError::AuditUnsupported`] on an
/// audited model.
pub async fn increment_one_on<'c, T, E>(
    pk_field: &'static str,
    this_pk: SqlValue,
    col: &str,
    by: i64,
    exec: E,
) -> Result<u64, ExecError>
where
    T: Model + Send,
    E: crate::sql::SqlExecutor<'c>,
{
    increment_one::<T>(pk_field, this_pk, col, by)?
        .execute_on(exec)
        .await
}

/// The `col = col + by` UPDATE of the row with primary key `this_pk`.
fn increment_one<T: Model>(
    pk_field: &'static str,
    this_pk: SqlValue,
    col: &str,
    by: i64,
) -> Result<crate::query::UpdateBuilder<T>, ExecError> {
    let col_static = resolve_col::<T>(col)?;
    // Keyed by a row the caller holds, so a trashed row is still written.
    Ok(QuerySet::<T>::default()
        .with_trashed()
        .filter(pk_field, this_pk)
        .update()
        .set_expr(col, add_signed_expr(col_static, by)))
}

/// `UPDATE … SET col = col + by` (signed) over the whole table. Backs
/// `Model::increment_each` / `decrement_each`.
///
/// # Errors
/// As [`resolve_col`], plus the update compile.
pub fn increment_all_query<T: Model>(col: &str, by: i64) -> Result<UpdateQuery, ExecError> {
    let col_static = resolve_col::<T>(col)?;
    Ok(QuerySet::<T>::default()
        .update()
        .set_expr(col, add_signed_expr(col_static, by))
        .compile()?)
}
