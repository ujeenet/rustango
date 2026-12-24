//! A write may only point an FK at a target row the writer can see.
//! Shared by the ViewSet, the admin and the template views; each brings its own scope.

use std::collections::HashSet;

use serde_json::Value;

use crate::core::{FieldSchema, Filter, ModelSchema, Op, SelectQuery, SqlValue, WhereExpr};
use crate::sql::{ExecError, Pool, PoolTx};

/// The rows of a table one writer may point at.
#[derive(Clone)]
pub(crate) struct TargetRows {
    pub(crate) model: &'static ModelSchema,
    /// The column that names a row.
    pub(crate) on: &'static FieldSchema,
    pub(crate) scope: Vec<WhereExpr>,
    /// The caller's gate judges the whole target row (the admin "view" hook).
    pub(crate) gated: bool,
}

impl TargetRows {
    /// Whether some rows may be out of the writer's reach.
    pub(crate) fn narrows(&self) -> bool {
        self.gated || !self.scope.is_empty()
    }

    /// What a read of the target needs: the whole row when gated.
    fn fields(&self) -> Vec<&'static FieldSchema> {
        if self.gated {
            self.model.scalar_fields().collect()
        } else {
            vec![self.on]
        }
    }

    /// `SELECT` of the target row `value` names, inside the scope.
    fn probe(&self, value: &SqlValue) -> SelectQuery {
        let mut q = SelectQuery::by_pk(self.model, self.on.column, value.clone());
        q.where_clause = narrow(q.where_clause, self.scope.clone());
        q
    }

    /// The keys among `asked` in reach, as [`SqlValue::to_display_string`]
    /// spells them; `admits` judges a gated row. One read per bind-cap batch.
    pub(crate) async fn admitted(
        &self,
        pool: &Pool,
        mut tx: Option<&mut PoolTx<'_>>,
        asked: Vec<SqlValue>,
        admits: impl Fn(&Value) -> bool,
    ) -> Result<HashSet<String>, ExecError> {
        let mut keys = HashSet::new();
        if asked.is_empty() {
            return Ok(keys);
        }
        let mut base = SelectQuery::new(self.model);
        base.where_clause = narrow(base.where_clause, self.scope.clone());
        for batch in crate::sql::select_key_batches(pool.dialect(), &base, false, asked)? {
            let mut q = SelectQuery::by_pk_in(self.model, self.on.column, batch);
            q.where_clause = narrow(q.where_clause, self.scope.clone());
            for row in read_all(pool, tx.as_deref_mut(), &q, &self.fields()).await? {
                if !self.gated || admits(&row) {
                    keys.insert(key_text(&row, self.on));
                }
            }
        }
        Ok(keys)
    }
}

/// An FK whose target hides rows from this writer.
pub(crate) struct FkTarget {
    pub(crate) field: &'static FieldSchema,
    pub(crate) rows: TargetRows,
}

impl FkTarget {
    /// `None` unless `field` is an FK and `scope` (filters, gated) of its
    /// target hides rows; others need no read.
    pub(crate) fn of(
        field: &'static FieldSchema,
        scope: impl FnOnce(&'static ModelSchema) -> (Vec<WhereExpr>, bool),
    ) -> Option<Self> {
        let (crate::core::Relation::Fk { to, on } | crate::core::Relation::O2O { to, on }) =
            field.relation?;
        let model = crate::core::ModelEntry::for_table(to)?.schema;
        let on = model.field_by_column(on)?;
        let (scope, gated) = scope(model);
        let rows = TargetRows {
            model,
            on,
            scope,
            gated,
        };
        rows.narrows().then_some(Self { field, rows })
    }

    /// An FK of `owner` with no row in reach: a key that exists and one that
    /// does not get the same answer. The target is never read.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn closed(owner: &'static ModelSchema, field: &'static FieldSchema) -> Self {
        let rows = TargetRows {
            model: owner,
            on: field,
            // An empty `IN` matches no row.
            scope: vec![WhereExpr::Predicate(Filter::new(
                field.column,
                Op::In,
                SqlValue::List(Vec::new()),
            ))],
            gated: false,
        };
        Self { field, rows }
    }
}

/// `expr` narrowed by `extra`. An empty `extra` returns `expr`
/// unchanged, so a ViewSet with no backends builds the same SQL.
pub(crate) fn narrow(expr: WhereExpr, extra: Vec<WhereExpr>) -> WhereExpr {
    if extra.is_empty() {
        return expr;
    }
    let mut all = vec![expr];
    all.extend(extra);
    WhereExpr::And(all)
}

/// The FKs among `fields` whose target hides rows from this request: its row
/// scope, its "view" hook, and `extra` filters per field.
#[cfg(feature = "admin")]
pub(crate) fn hooked_targets(
    fields: impl IntoIterator<Item = &'static FieldSchema>,
    (parts, hooks): (
        &axum::http::request::Parts,
        crate::auth::object_permissions::Hooks,
    ),
    extra: impl Fn(&'static FieldSchema, &'static ModelSchema) -> Vec<WhereExpr>,
) -> Vec<FkTarget> {
    fields
        .into_iter()
        .filter_map(|field| {
            FkTarget::of(field, |model| {
                let mut scope = hooks.row_scope(model, parts);
                scope.extend(extra(field, model));
                (scope, hooks.any(model.table, "view"))
            })
        })
        .collect()
}

/// One write [`first_hidden_in`] checks: its FK values and, on update, the
/// owner row's pk, so a value it already holds is kept.
pub(crate) struct FkWrite<'a> {
    pub(crate) values: &'a [(&'static str, SqlValue)],
    pub(crate) stored: Option<(&'static FieldSchema, &'a SqlValue)>,
}

/// `(index, field)` of the first FK among `writes` naming a row `targets`
/// hide, read on `tx` when the write holds one. On update, a write's
/// `stored` value inside `owner`'s scope is kept; `admits` judges a gated
/// target's row. Each target is read once for every value the writes
/// name; only a value that read did not admit is re-checked one by one.
pub(crate) async fn first_hidden_in(
    pool: &Pool,
    mut tx: Option<&mut PoolTx<'_>>,
    (owner, owner_scope): (&'static ModelSchema, &[WhereExpr]),
    targets: &[FkTarget],
    writes: &[FkWrite<'_>],
    admits: impl Fn(&FkTarget, &Value) -> bool,
) -> Result<Option<(usize, &'static FieldSchema)>, ExecError> {
    let linked = |w: &FkWrite<'_>, t: &FkTarget| {
        w.values
            .iter()
            .filter(|(c, v)| *c == t.field.column && !matches!(v, SqlValue::Null))
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>()
    };
    // Per target, the keys one IN read admitted.
    let mut seen: Vec<HashSet<String>> = Vec::with_capacity(targets.len());
    for target in targets {
        let mut keys = HashSet::new();
        let mut asked = Vec::new();
        for value in writes.iter().flat_map(|w| linked(w, target)) {
            if keys.insert(value.to_display_string()) {
                asked.push(value);
            }
        }
        let judge = |row: &Value| admits(target, row);
        let keys = target
            .rows
            .admitted(pool, tx.as_deref_mut(), asked, judge)
            .await?;
        seen.push(keys);
    }
    for (idx, write) in writes.iter().enumerate() {
        for (column, value) in write.values {
            if matches!(value, SqlValue::Null) {
                continue;
            }
            let Some((t, target)) = targets
                .iter()
                .enumerate()
                .find(|(_, t)| t.field.column == *column)
            else {
                continue;
            };
            // A key spelled another way (case, type) falls to the exact reads.
            if seen[t].contains(&value.to_display_string()) {
                continue;
            }
            if let Some((pk_field, pk)) = write.stored {
                // Unchanged: resending the stored parent is not a new link.
                // Inside the owner's scope: a row the writer cannot see holds nothing.
                let mut q = SelectQuery::by_pk(owner, pk_field.column, pk.clone());
                let mut held = owner_scope.to_vec();
                held.push(WhereExpr::Predicate(Filter::new(
                    *column,
                    Op::Eq,
                    value.clone(),
                )));
                q.where_clause = narrow(q.where_clause, held);
                if read_one(pool, tx.as_deref_mut(), &q, &[pk_field])
                    .await?
                    .is_some()
                {
                    continue;
                }
            }
            let row = read_one(
                pool,
                tx.as_deref_mut(),
                &target.rows.probe(value),
                &target.rows.fields(),
            )
            .await?;
            if !row.is_some_and(|row| !target.rows.gated || admits(target, &row)) {
                return Ok(Some((idx, target.field)));
            }
        }
    }
    Ok(None)
}

/// A read key as [`SqlValue::to_display_string`] spells it.
pub(crate) fn key_text(row: &Value, field: &FieldSchema) -> String {
    match row.get(field.name).or_else(|| row.get(field.column)) {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

async fn read_all(
    pool: &Pool,
    tx: Option<&mut PoolTx<'_>>,
    q: &SelectQuery,
    fields: &[&'static FieldSchema],
) -> Result<Vec<Value>, ExecError> {
    match tx {
        Some(tx) => crate::sql::select_rows_as_json_tx(tx, q, fields).await,
        None => crate::sql::select_rows_as_json(q, fields, pool).await,
    }
}

async fn read_one(
    pool: &Pool,
    tx: Option<&mut PoolTx<'_>>,
    q: &SelectQuery,
    fields: &[&'static FieldSchema],
) -> Result<Option<Value>, ExecError> {
    match tx {
        Some(tx) => crate::sql::select_one_row_as_json_tx(tx, q, fields).await,
        None => crate::sql::select_one_row_as_json(q, fields, pool).await,
    }
}
