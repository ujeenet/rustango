//! Many rows in one call: insert, and insert or update by a unique key.

use serde_json::{Map, Value};

use super::{DynModel, DynModelError};
use rustango::core::{BulkInsertQuery, ConflictClause};
use rustango::sql::{atomic, DialectKind, Pool};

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
    /// of two rows with the same key the last one wins.
    ///
    /// # Errors
    /// [`DynModelError::NotUnique`] when no index makes `by` unique, or on
    /// MySQL and MariaDB when another one could match first; else as
    /// [`Self::insert_many`].
    pub async fn upsert_many(
        &self,
        rows: &[Map<String, Value>],
        by: &[&str],
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        let by = self.unique_key(by)?;
        self.write_many(rows, Some(by), pool).await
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
            let written = |c: &String| self.schema.field_by_column(c).is_some_and(Self::writable);
            let mut others = self.links.unique.iter().filter(|u| !same(u));
            if let Some(other) = others.find(|u| u.iter().all(written)) {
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
                        match set.is_empty() {
                            true => ConflictClause::DoNothing,
                            false => ConflictClause::do_update(by.to_vec(), set),
                        }
                    });
                    out.push((given, q));
                }
            }
        }
        Ok(out.into_iter().map(|(_, q)| q).collect())
    }

    async fn write_many(
        &self,
        rows: &[Map<String, Value>],
        by: Option<Vec<&'static str>>,
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        self.on(pool)?;
        let batches = self.batches(rows, by.as_deref())?;
        if batches.is_empty() {
            return Ok(0);
        }
        let (model, on) = (self.clone(), pool.clone());
        atomic(pool, move |_tx| {
            Box::pin(async move {
                for q in batches {
                    model.on(&on)?.insert_many(q).await?;
                }
                Ok::<_, DynModelError>(())
            })
        })
        .await?;
        Ok(rows.len() as u64)
    }
}
