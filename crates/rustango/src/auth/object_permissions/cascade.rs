//! A hard delete may not take, through `ON DELETE CASCADE`, rows the request
//! could not delete itself, nor set, through `SET NULL` / `SET DEFAULT`, rows
//! it could not change.

use axum::http::request::Parts;

use super::{Hooks, Verdict};
use crate::core::{CountQuery, GlobalScope, ModelSchema, SelectQuery, WhereExpr};
use crate::sql::{ExecError, PoolTx};

pub(crate) use crate::orm::audit::cascade::Cascaded;

/// The tables a hard delete of `model` rows may reach, with what it does
/// there: a caller checks its own `perm()` on each before the delete.
pub(crate) fn cascade_tables(model: &ModelSchema) -> Vec<(&'static str, Cascaded)> {
    crate::orm::audit::cascade::cascade_tables(model.table)
}

/// The first table a hard delete of `rows` would reach that the request may
/// not delete from (or, for a set FK, change): one in `denied` holding a
/// reached row, or a reached row outside its global and queryset scopes or
/// refused by its "view" hook or the hook of the reach's `perm()`. Read
/// locked in `tx`, before the delete.
pub(crate) async fn cascade_refusal(
    tx: &mut PoolTx<'_>,
    (parts, hooks): (&Parts, Hooks),
    model: &'static ModelSchema,
    rows: WhereExpr,
    denied: &[(&'static str, Cascaded)],
) -> Result<Option<(&'static str, Cascaded)>, ExecError> {
    for (child, reached, how) in
        crate::orm::audit::cascade::cascaded_rows(tx, model, rows, true).await?
    {
        let total =
            crate::sql::count_rows_on(&mut *tx, &CountQuery::new(child, reached.clone())).await?;
        if total == 0 {
            continue;
        }
        if denied.contains(&(child.table, how)) {
            return Ok(Some((child.table, how)));
        }
        // A trashed child still goes with its parent: judge it, don't hide it.
        let mut scope = child.global_scope_exprs(&[GlobalScope::SOFT_DELETE]);
        scope.extend(hooks.scope_where(child.table, parts));
        if scope.is_empty() && !hooks.judges(child.table, Some(how.perm())) {
            continue;
        }
        let mut q = SelectQuery::new(child).where_clause(reached);
        for s in scope {
            q.where_clause.push_and(s);
        }
        let judged = hooks
            .judge_locked_rows(tx, parts, q, Some(how.perm()))
            .await?;
        let allowed = judged
            .iter()
            .filter(|(_, v)| *v == Verdict::Allowed)
            .count();
        if i64::try_from(allowed).unwrap_or(i64::MAX) < total {
            return Ok(Some((child.table, how)));
        }
    }
    Ok(None)
}

/// What a refused cascade answers, naming the child table and the `perm` it lacks.
pub(crate) fn refusal_message(table: &str, perm: &str) -> String {
    format!("permission denied: the delete would also {perm} rows of `{table}`")
}
