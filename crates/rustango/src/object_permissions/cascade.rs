//! A hard delete may not take, through `ON DELETE CASCADE`, rows the request
//! could not delete itself.

use axum::http::request::Parts;

use super::{Hooks, Verdict};
use crate::core::{CountQuery, ModelSchema, SelectQuery, WhereExpr};
use crate::sql::{ExecError, PoolTx};

/// The tables a hard delete of `model` rows may cascade into: a caller
/// checks its own `delete` permission on each before the delete.
pub(crate) fn cascade_tables(model: &ModelSchema) -> Vec<&'static str> {
    crate::audit::cascade::cascade_tables(model.table)
}

/// The first table a hard delete of `rows` would cascade into that the
/// request may not delete from: one in `denied` holding a reached row, or a
/// reached row outside its global and queryset scopes or refused by its
/// "view" or "delete" hook. Read locked in `tx`, before the delete.
pub(crate) async fn cascade_refusal(
    tx: &mut PoolTx<'_>,
    (parts, hooks): (&Parts, Hooks),
    model: &'static ModelSchema,
    rows: WhereExpr,
    denied: &[&'static str],
) -> Result<Option<&'static str>, ExecError> {
    for (child, reached) in crate::audit::cascade::cascaded_rows(tx, model, rows).await? {
        let total =
            crate::sql::count_rows_on(&mut *tx, &CountQuery::new(child, reached.clone())).await?;
        if total == 0 {
            continue;
        }
        if denied.contains(&child.table) {
            return Ok(Some(child.table));
        }
        let mut scope = child.global_scope_exprs(&[]);
        scope.extend(hooks.scope_where(child.table, parts));
        if scope.is_empty() && !hooks.judges(child.table, Some("delete")) {
            continue;
        }
        let mut q = SelectQuery::new(child).where_clause(reached);
        for s in scope {
            q.where_clause.push_and(s);
        }
        let judged = hooks
            .judge_locked_rows(tx, parts, q, Some("delete"))
            .await?;
        let allowed = judged
            .iter()
            .filter(|(_, v)| *v == Verdict::Allowed)
            .count();
        if i64::try_from(allowed).unwrap_or(i64::MAX) < total {
            return Ok(Some(child.table));
        }
    }
    Ok(None)
}

/// What a refused cascade answers, naming the child table.
pub(crate) fn refusal_message(table: &str) -> String {
    format!("permission denied: the delete would also delete rows of `{table}`")
}
