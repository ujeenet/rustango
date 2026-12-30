//! Audit entries for the rows of a runtime model, which no derive made: they
//! are read as JSON, and `audit_track` names their columns.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::cascade::locked_values;
use super::{
    current_source, diff_changes, emit_many_tx, mask_secret, pk_in, snapshot_changes, AuditOp,
    PendingEntry, BULK_AUDIT_CHUNK,
};
use crate::core::{
    BulkInsertQuery, BulkUpdateQuery, ConflictClause, DeleteQuery, Expr, FieldSchema, InsertQuery,
    LockMode, ModelEntry, ModelSchema, OrderItem, SelectQuery, SqlValue, UpdateQuery, WhereExpr,
};
use crate::sql::{DialectKind, ExecError, PoolTx};

/// Whether each write of `model` leaves an entry: a runtime model with
/// `audit_track`. A derived one has recorders of its own.
pub(crate) fn audits(model: &ModelSchema) -> bool {
    !model.managed && model.audit_track.is_some() && ModelEntry::for_schema(model).is_none()
}

/// One row as an entry keeps it.
struct Row {
    /// Its primary key as text.
    key: String,
    values: Vec<(&'static str, Value)>,
}

impl Row {
    fn entry(&self, model: &ModelSchema, op: AuditOp) -> PendingEntry {
        let changes = snapshot_changes(&self.values);
        PendingEntry::new(model.table, self.key.clone(), op, current_source(), changes)
    }

    /// The entry of an update that left the row like this; `None` when it
    /// changed nothing.
    fn updated(&self, model: &ModelSchema, before: &Self) -> Option<PendingEntry> {
        let changes = diff_changes(&before.values, &self.values);
        (changes != serde_json::json!({})).then(|| {
            let (key, by) = (self.key.clone(), current_source());
            PendingEntry::new(model.table, key, AuditOp::Update, by, changes)
        })
    }
}

fn key_of(model: &'static ModelSchema) -> Result<&'static FieldSchema, ExecError> {
    model
        .primary_key()
        .ok_or(ExecError::MissingPrimaryKey { table: model.table })
}

/// The matching rows by primary key, a secret as a mark that it is set.
async fn read(
    tx: &mut PoolTx<'_>,
    model: &'static ModelSchema,
    rows: WhereExpr,
) -> Result<Vec<Row>, ExecError> {
    let pk = key_of(model)?;
    let names = model.audit_track.unwrap_or_default();
    let kept = |f: &&FieldSchema| names.is_empty() || names.contains(&f.name);
    let tracked: Vec<&'static FieldSchema> = model.scalar_fields().filter(kept).collect();
    let mut cells = tracked.clone();
    if !cells.iter().any(|f| f.column == pk.column) {
        cells.push(pk);
    }
    let mut select = SelectQuery::new(model).where_clause(rows);
    select.projection = Some(cells.iter().map(|f| f.column).collect());
    select.order_by = vec![OrderItem::column(pk.column, false)];
    // Also a second time: MySQL reads what is stored now only under a lock.
    select.lock_mode = Some(LockMode {
        silent_on_sqlite: true,
        ..LockMode::default()
    });
    let found = crate::sql::select_rows_as_json_strict_tx(tx, &select, &cells).await?;
    let row = |json: Value| {
        let value = |f: &&'static FieldSchema| {
            let v = &json[f.name];
            let v = if f.stores_credential() {
                mask_secret(v)
            } else {
                v.clone()
            };
            (f.name, v)
        };
        Row {
            key: match &json[pk.name] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            values: tracked.iter().map(value).collect(),
        }
    };
    Ok(found.into_iter().map(row).collect())
}

/// The primary keys of the matching rows, in the order of [`read`], locked.
async fn keys(
    tx: &mut PoolTx<'_>,
    model: &'static ModelSchema,
    rows: WhereExpr,
) -> Result<Vec<SqlValue>, ExecError> {
    let pk = key_of(model)?.column;
    let mut select = SelectQuery::new(model).where_clause(rows);
    select.order_by = vec![OrderItem::column(pk, false)];
    locked_values(tx, select, pk).await
}

/// The rows matching `rows` with their `Delete` entries, locked in `tx`: what
/// a derived model's `AuditedCascade` gives.
pub(super) async fn cascade_rows(
    tx: &mut PoolTx<'_>,
    model: &'static ModelSchema,
    rows: WhereExpr,
) -> Result<Vec<(SqlValue, PendingEntry)>, ExecError> {
    let keys = keys(tx, model, rows).await?;
    let mut out = Vec::with_capacity(keys.len());
    for part in keys.chunks(BULK_AUDIT_CHUNK) {
        let found = read(tx, model, pk_in(model, part.to_vec())?).await?;
        let entries = found.iter().map(|r| r.entry(model, AuditOp::Delete));
        out.extend(part.iter().cloned().zip(entries));
    }
    Ok(out)
}

/// Write an `op` entry for each new or linked row of `pks`.
pub(super) async fn record(
    tx: &mut PoolTx<'_>,
    model: &'static ModelSchema,
    pks: &[SqlValue],
    op: AuditOp,
) -> Result<(), ExecError> {
    for part in pks.chunks(BULK_AUDIT_CHUNK) {
        let rows = read(tx, model, pk_in(model, part.to_vec())?).await?;
        if rows.len() != part.len() {
            return Err(ExecError::AuditUnsupported {
                table: model.table,
                reason: "a written row was not found by its primary key",
            });
        }
        let entries: Vec<_> = rows.iter().map(|r| r.entry(model, op)).collect();
        emit_many_tx(tx, &entries).await?;
    }
    Ok(())
}

/// Run `query` with an entry for each row it changes. A soft delete or a
/// restore keeps the whole row: its stamp is seldom a tracked column.
pub(crate) async fn update(
    tx: &mut PoolTx<'_>,
    query: &UpdateQuery,
    op: AuditOp,
) -> Result<u64, ExecError> {
    query.validate()?;
    let model = query.model;
    let pk = key_of(model)?.column;
    let keys = keys(tx, model, query.where_clause.clone()).await?;
    // The rows are read again by key, so one that moves must say where to.
    let moved = match query.set.iter().find(|a| a.column == pk) {
        None => None,
        Some(a) => match &a.value {
            Expr::Literal(v) if keys.len() <= 1 => Some(v.clone()),
            _ => {
                return Err(ExecError::AuditUnsupported {
                    table: model.table,
                    reason: "a bulk update cannot change the primary key",
                })
            }
        },
    };
    let mut affected = 0;
    for part in keys.chunks(BULK_AUDIT_CHUNK) {
        let these = pk_in(model, part.to_vec())?;
        let before = read(tx, model, these.clone()).await?;
        let part = UpdateQuery::new(model, query.set.clone(), these.clone());
        affected += crate::sql::update_tx(&part, tx).await?;
        let now = match &moved {
            Some(to) => pk_in(model, vec![to.clone()])?,
            None => these,
        };
        let after = read(tx, model, now).await?;
        let both = after.iter().zip(&before);
        let entries: Vec<_> = both
            .filter_map(|(a, b)| match op {
                AuditOp::Update => a.updated(model, b),
                _ => Some(a.entry(model, op)),
            })
            .collect();
        emit_many_tx(tx, &entries).await?;
    }
    Ok(affected)
}

/// Run `query`, whose rows start with their key, with an entry for each row it
/// changes.
pub(crate) async fn update_many(
    tx: &mut PoolTx<'_>,
    query: &BulkUpdateQuery,
) -> Result<u64, ExecError> {
    let model = query.model;
    let mut affected = 0;
    for part in query.rows.chunks(BULK_AUDIT_CHUNK) {
        let keys = part.iter().map(|row| row[0].clone()).collect();
        let these = pk_in(model, keys)?;
        let before = read(tx, model, these.clone()).await?;
        let part = BulkUpdateQuery::new(model, query.update_columns.clone(), part.to_vec());
        affected += crate::sql::bulk_update_on(&part, &mut *tx).await?;
        let after = read(tx, model, these).await?;
        let both = after.iter().zip(&before);
        let entries: Vec<_> = both.filter_map(|(a, b)| a.updated(model, b)).collect();
        emit_many_tx(tx, &entries).await?;
    }
    Ok(affected)
}

/// Run `query` with an entry for each row it deletes.
pub(crate) async fn delete(tx: &mut PoolTx<'_>, query: &DeleteQuery) -> Result<u64, ExecError> {
    let model = query.model;
    let mut affected = 0;
    let keys = keys(tx, model, query.where_clause.clone()).await?;
    for part in keys.chunks(BULK_AUDIT_CHUNK) {
        let these = pk_in(model, part.to_vec())?;
        let rows = (these.clone(), these);
        affected += super::remove_rows_tx(tx, model, rows, None).await?;
    }
    Ok(affected)
}

/// Run `query` with a `Create` entry for each row. MySQL gives back no keys of
/// many rows, so there each row is a statement.
pub(crate) async fn insert_many(
    tx: &mut PoolTx<'_>,
    query: &BulkInsertQuery,
) -> Result<(), ExecError> {
    let model = query.model;
    let pks = if tx.dialect().supports_returning() {
        crate::sql::bulk_insert_pks_tx(tx, query).await?
    } else {
        let pk = key_of(model)?;
        let mut pks = Vec::with_capacity(query.rows.len());
        for row in &query.rows {
            let one = InsertQuery::new(model, query.columns.clone(), row.clone())
                .returning(vec![pk.column]);
            let returned = crate::sql::insert_returning_tx(&one, tx).await?;
            pks.push(crate::sql::inserted_pk(&one, &returned, pk)?);
        }
        pks
    };
    record(tx, model, &pks, AuditOp::Create).await
}

/// The rows matching any of `parts`, by key, locked.
async fn read_all(
    tx: &mut PoolTx<'_>,
    model: &'static ModelSchema,
    parts: &[WhereExpr],
) -> Result<HashMap<String, Row>, ExecError> {
    let mut found = HashMap::new();
    for part in parts {
        for row in read(tx, model, part.clone()).await? {
            found.insert(row.key.clone(), row);
        }
    }
    Ok(found)
}

/// Run `query`, an insert that updates the row with the same key; `same`
/// finds those rows, in parts. An entry says what happened to each.
pub(crate) async fn upsert(
    tx: &mut PoolTx<'_>,
    query: BulkInsertQuery,
    same: &[WhereExpr],
) -> Result<(), ExecError> {
    let model = query.model;
    let locks_new_keys = tx.dialect().kind() != DialectKind::Postgres;
    let mut before = read_all(tx, model, same).await?;
    if locks_new_keys || before.len() >= query.rows.len() {
        crate::sql::executor::bulk_insert_owned_on(query, &mut *tx).await?;
    } else {
        // PostgreSQL locks no key that is not there yet, so another writer may
        // add it after the look above. First add what is new, then look again.
        let mut fresh = query.clone();
        fresh.on_conflict = Some(ConflictClause::DoNothing);
        let added = crate::sql::bulk_insert_pks_tx(tx, &fresh).await?;
        if added.len() < query.rows.len() {
            before = read_all(tx, model, same).await?;
            for part in added.chunks(BULK_AUDIT_CHUNK) {
                for row in read(tx, model, pk_in(model, part.to_vec())?).await? {
                    before.remove(&row.key);
                }
            }
            crate::sql::executor::bulk_insert_owned_on(query, &mut *tx).await?;
        }
    }
    let mut told = HashSet::new();
    for part in same {
        let mut entries = Vec::new();
        for row in read(tx, model, part.clone()).await? {
            if told.insert(row.key.clone()) {
                entries.extend(match before.get(&row.key) {
                    Some(was) => row.updated(model, was),
                    None => Some(row.entry(model, AuditOp::Create)),
                });
            }
        }
        emit_many_tx(tx, &entries).await?;
    }
    Ok(())
}
