//! Many rows in one call: insert, and insert or update by a unique key.

use serde_json::{Map, Value};

use super::{DynModel, DynModelError};
use rustango::__dynmodels::Cell;
use rustango::core::{
    BulkInsertQuery, ConflictClause, Filter, LockMode, Op, SelectQuery, SqlValue, WhereExpr,
};
use rustango::sql::{atomic, DialectKind, Pool};

/// Keys in one look for deleted rows.
const KEYS: usize = 200;

impl DynModel {
    /// Insert every row, or none. Returns how many.
    ///
    /// # Errors
    /// [`DynModelError::Row`] with the number of the first wrong row, else as
    /// [`Self::insert`].
    pub async fn insert_many(
        &self,
        rows: &[Map<String, Value>],
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        self.write_many(rows, None, pool).await
    }

    /// Insert every row, or update the one that has the same `by`: the key, or
    /// the columns of one unique index. A row needs a value in each of those,
    /// and every column an insert needs. Only the columns it names are updated;
    /// of two rows with the same key the last one wins. A row that is marked as
    /// deleted is not touched.
    ///
    /// # Errors
    /// [`DynModelError::NotUnique`] when no index makes `by` unique, or on
    /// MySQL and MariaDB when another one could match first; else as
    /// [`Self::insert_many`]; [`DynModelError::Deleted`] is the reason for a row
    /// whose key a deleted one has.
    pub async fn upsert_many(
        &self,
        rows: &[Map<String, Value>],
        by: &[&str],
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        self.check_writable()?;
        let by = self.unique_key(by)?;
        self.write_many(rows, Some(by), pool).await
    }

    /// The columns of each index that lets no two rows be alike.
    #[cfg(feature = "console")]
    pub(crate) fn unique_columns(&self) -> &[Vec<String>] {
        &self.links.unique
    }

    /// `by` as columns, when no two rows can share them.
    pub(crate) fn unique_key(&self, by: &[&str]) -> Result<Vec<&'static str>, DynModelError> {
        let refuse = |why: String| DynModelError::NotUnique {
            table: self.table().to_owned(),
            why,
        };
        let mut key = Vec::with_capacity(by.len());
        for name in by {
            let f = self.field_named(name)?;
            if !Self::writable(f) {
                return Err(refuse(format!("`{name}` is not written: use another key")));
            }
            key.push(f.column);
        }
        let same = |columns: &Vec<String>| {
            columns.len() == key.len() && columns.iter().all(|c| key.contains(&c.as_str()))
        };
        if key.is_empty() || !self.links.unique.iter().any(same) {
            return Err(refuse(format!(
                "two rows may have the same `{}`: add a unique index first",
                by.join(", ")
            )));
        }
        // There the database updates whatever unique index a row hits.
        if self.pin.kind() == DialectKind::Mysql {
            // Only a number that the server gives is never the one of another row.
            let numbered = |c: &String| {
                let field = self.schema.field_by_column(c);
                field.is_some_and(|f| f.primary_key && f.auto)
            };
            let mut others = self.links.unique.iter().filter(|u| !same(u));
            if let Some(other) = others.find(|u| !u.iter().any(numbered)) {
                return Err(refuse(format!(
                    "`{}` is unique too, and MySQL could update that row instead",
                    other.join(", ")
                )));
            }
        }
        Ok(key)
    }

    /// The statements for `rows`: one for each run of rows with the same columns.
    pub(crate) fn batches<'a>(
        &self,
        rows: impl IntoIterator<Item = &'a Map<String, Value>>,
        by: Option<&[&'static str]>,
    ) -> Result<Vec<BulkInsertQuery>, DynModelError> {
        let mut out: Vec<(Vec<&'static str>, BulkInsertQuery)> = Vec::new();
        for (i, row) in rows.into_iter().enumerate() {
            let one = || -> Result<_, DynModelError> {
                let members = self.members(row)?;
                let given = self.columns().filter(|f| members.has(f));
                let given: Vec<_> = given.map(|f| f.column).collect();
                let values = members.insert_values(self.schema, Self::writable)?;
                let empty = |c: &&&str| {
                    let mut values = values.iter();
                    values.all(|(n, v)| *n != **c || matches!(v, rustango::core::SqlValue::Null))
                };
                if let Some(c) = by.and_then(|by| by.iter().find(empty)) {
                    let field = (*c).to_owned();
                    return Err(rustango::forms::FormError::Missing { field }.into());
                }
                Ok((given, values))
            };
            let (given, values) = one().map_err(|why| DynModelError::Row {
                row: i + 1,
                why: Box::new(why),
            })?;
            let (columns, values): (Vec<_>, Vec<_>) = values.into_iter().unzip();
            match out.last_mut() {
                Some((g, q)) if *g == given && q.columns == columns => q.rows.push(values),
                _ => {
                    let mut q = BulkInsertQuery::new(self.schema, columns, vec![values]);
                    q.on_conflict = by.map(|by| {
                        let set: Vec<_> =
                            given.iter().copied().filter(|c| !by.contains(c)).collect();
                        // Only the key: `DO NOTHING` would also hide a clash
                        // with another unique index.
                        let set = if set.is_empty() { by.to_vec() } else { set };
                        ConflictClause::do_update(by.to_vec(), set)
                    });
                    out.push((given, q));
                }
            }
        }
        Ok(out.into_iter().map(|(_, q)| q).collect())
    }

    /// Run `batches` in the open transaction, which an error must end.
    pub(crate) async fn save_batches(
        &self,
        batches: Vec<BulkInsertQuery>,
        by: Option<&[&'static str]>,
        pool: &Pool,
    ) -> Result<(), DynModelError> {
        let mut before = 0;
        for q in batches {
            let same = match by {
                Some(by) if self.schema.audit_track.is_some() => {
                    let parts = q.rows.chunks(KEYS);
                    parts.map(|rows| same_key(&q.columns, rows, by)).collect()
                }
                _ => Vec::new(),
            };
            let Some((by, deleted)) = by.zip(self.schema.soft_delete_column) else {
                self.on(pool)?.insert_many(q, same).await?;
                continue;
            };
            let mark = matches!(&q.on_conflict, Some(ConflictClause::DoUpdate { update_columns, .. })
                if update_columns.contains(&deleted));
            let (columns, rows) = (q.columns.clone(), q.rows.clone());
            // A row that sets the mark hides what was there. For any other the
            // look comes after, when the rows are locked by this write.
            if mark {
                self.refuse_deleted(&columns, &rows, by, before, pool)
                    .await?;
            }
            self.on(pool)?.insert_many(q, same).await?;
            if !mark {
                self.refuse_deleted(&columns, &rows, by, before, pool)
                    .await?;
            }
            before += rows.len();
        }
        Ok(())
    }

    /// The first of `rows` whose `by` a deleted row has is an error.
    async fn refuse_deleted(
        &self,
        columns: &[&'static str],
        rows: &[Vec<SqlValue>],
        by: &[&'static str],
        before: usize,
        pool: &Pool,
    ) -> Result<(), DynModelError> {
        for (i, chunk) in rows.chunks(KEYS).enumerate() {
            if !self.any_deleted(columns, chunk, by, pool).await? {
                continue;
            }
            for (j, row) in chunk.iter().enumerate() {
                let row = std::slice::from_ref(row);
                if self.any_deleted(columns, row, by, pool).await? {
                    let table = self.table().to_owned();
                    return Err(DynModelError::Row {
                        row: before + i * KEYS + j + 1,
                        why: Box::new(DynModelError::Deleted { table }),
                    });
                }
            }
        }
        Ok(())
    }

    async fn any_deleted(
        &self,
        columns: &[&'static str],
        rows: &[Vec<SqlValue>],
        by: &[&'static str],
        pool: &Pool,
    ) -> Result<bool, DynModelError> {
        let deleted = self.schema.soft_delete_column.expect("asked for one");
        let deleted = self.field_named(deleted)?;
        let mut q = SelectQuery::new(self.schema);
        q.where_clause = same_key(columns, rows, by);
        q.projection = Some(vec![deleted.column]);
        let mut lock = LockMode::default();
        lock.silent_on_sqlite = true;
        q.lock_mode = Some(lock);
        let rows = self.on(pool)?.rows(&q, &[Cell::of(deleted)]).await?;
        Ok(rows.iter().any(|r| !r[deleted.name].is_null()))
    }

    async fn write_many(
        &self,
        rows: &[Map<String, Value>],
        by: Option<Vec<&'static str>>,
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        self.check_writable()?;
        self.on(pool)?;
        let batches = self.batches(rows, by.as_deref())?;
        if batches.is_empty() {
            return Ok(0);
        }
        let (model, on) = (self.clone(), pool.clone());
        atomic(pool, move |_tx| {
            Box::pin(async move { model.save_batches(batches, by.as_deref(), &on).await })
        })
        .await?;
        Ok(rows.len() as u64)
    }
}

/// The stored rows with the same `by` as one of `rows`.
fn same_key(columns: &[&'static str], rows: &[Vec<SqlValue>], by: &[&'static str]) -> WhereExpr {
    let of = |row: &Vec<SqlValue>, c: &str| {
        let at = columns.iter().position(|n| *n == c);
        row[at.expect("a row has its key")].clone()
    };
    match by {
        [one] => {
            let values = rows.iter().map(|r| of(r, one)).collect();
            Filter::new(one, Op::In, SqlValue::List(values)).into()
        }
        _ => WhereExpr::Or(
            rows.iter()
                .map(|r| {
                    let parts = by.iter().map(|c| Filter::new(c, Op::Eq, of(r, c)).into());
                    WhereExpr::And(parts.collect())
                })
                .collect(),
        ),
    }
}
