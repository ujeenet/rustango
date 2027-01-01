//! One row found by a unique key, or made; safe when two calls run at once.

use std::sync::Arc;

use serde_json::{Map, Value};

use super::bulk::sql_value;
use super::{DynModel, DynModelError, DynRow};
use rustango::__dynmodels::Savepoint;
use rustango::core::{Filter, Op, SqlValue, WhereExpr};
use rustango::forms::FormError;
use rustango::sql::{atomic_retry, Pool, PoolTx, RetryOptions, SqlExecutor};

/// A row to find or make.
#[derive(Clone)]
struct Wanted {
    /// Its unique key.
    by: Vec<(&'static str, SqlValue)>,
    /// All it has when it is new.
    row: Map<String, Value>,
    /// What an update sets: all but the key.
    set: Map<String, Value>,
}

impl DynModel {
    /// The row with the values `by`, or a new one with these and `defaults`;
    /// `true` says that it is new. `by` names the key, or every column of one
    /// unique index, so two calls at once make one row.
    ///
    /// ```no_run
    /// # use rustango::sql::Pool;
    /// # use rustango_dynmodels::{DynModel, DynModelError};
    /// # use serde_json::{json, Map};
    /// # async fn red(colors: &DynModel, pool: &Pool) -> Result<(), DynModelError> {
    /// let by = Map::from_iter([("code".to_owned(), json!("red"))]);
    /// let defaults = Map::from_iter([("label".to_owned(), json!("Red"))]);
    /// let (row, is_new) = colors.get_or_create(&by, &defaults, pool).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`DynModelError::NotUnique`] when no index makes `by` unique;
    /// [`DynModelError::Deleted`] when a deleted row has it; else as
    /// [`Self::insert`].
    pub async fn get_or_create(
        &self,
        by: &Map<String, Value>,
        defaults: &Map<String, Value>,
        pool: &Pool,
    ) -> Result<(DynRow, bool), DynModelError> {
        let want = self.wanted(by, defaults)?;
        // Most calls find it, and need no transaction.
        if let Some(row) = self.look(&want, false, pool).await? {
            return Ok((row, false));
        }
        let all = Arc::new((self.clone(), want));
        atomic_retry(pool, RetryOptions::new(3), move |tx| {
            let all = all.clone();
            Box::pin(async move {
                let (model, want) = &*all;
                model.found_or_made(want, &mut *tx.lock().await?).await
            })
        })
        .await
    }

    /// [`Self::get_or_create`] in your open transaction, which goes on when the
    /// row is refused.
    ///
    /// # Errors
    /// As [`Self::get_or_create`]. In a transaction that never sees the rows
    /// others add meanwhile, such as a repeatable-read one of PostgreSQL, a lost
    /// race is the unique violation.
    pub async fn get_or_create_on(
        &self,
        by: &Map<String, Value>,
        defaults: &Map<String, Value>,
        tx: &mut PoolTx<'_>,
    ) -> Result<(DynRow, bool), DynModelError> {
        let want = self.wanted(by, defaults)?;
        self.found_or_made(&want, tx).await
    }

    /// Set `values` in the row with the values `by`, or insert a row with both;
    /// `true` says that it is new. `by` is as for [`Self::get_or_create`], and a
    /// new row needs every column that an insert needs.
    ///
    /// # Errors
    /// As [`Self::get_or_create`].
    pub async fn update_or_create(
        &self,
        by: &Map<String, Value>,
        values: &Map<String, Value>,
        pool: &Pool,
    ) -> Result<(DynRow, bool), DynModelError> {
        let all = Arc::new((self.clone(), self.wanted(by, values)?));
        atomic_retry(pool, RetryOptions::new(3), move |tx| {
            let all = all.clone();
            Box::pin(async move {
                let (model, want) = &*all;
                model.changed_or_made(want, &mut *tx.lock().await?).await
            })
        })
        .await
    }

    /// [`Self::update_or_create`] in your open transaction, as
    /// [`Self::get_or_create_on`].
    ///
    /// # Errors
    /// As [`Self::get_or_create_on`].
    pub async fn update_or_create_on(
        &self,
        by: &Map<String, Value>,
        values: &Map<String, Value>,
        tx: &mut PoolTx<'_>,
    ) -> Result<(DynRow, bool), DynModelError> {
        let want = self.wanted(by, values)?;
        self.changed_or_made(&want, tx).await
    }

    fn wanted(
        &self,
        by: &Map<String, Value>,
        more: &Map<String, Value>,
    ) -> Result<Wanted, DynModelError> {
        let names: Vec<&str> = by.keys().map(String::as_str).collect();
        let mut key = Vec::with_capacity(names.len());
        for column in self.unique_key(&names)? {
            let field = self.field_named(column)?;
            if by[column].is_null() {
                let field = column.to_owned();
                return Err(FormError::Missing { field }.into());
            }
            key.push((column, sql_value(field, &by[column])?));
        }
        let mut set = more.clone();
        set.retain(|c, _| !by.contains_key(c));
        // A wrong value is one also when the row is there.
        self.members(&set)?;
        let mut row = set.clone();
        row.extend(by.clone());
        Ok(Wanted { by: key, row, set })
    }

    /// The row with the key of `want`. A locking look sees what others wrote
    /// meanwhile.
    async fn look<'c, E: SqlExecutor<'c>>(
        &self,
        want: &Wanted,
        lock: bool,
        exec: E,
    ) -> Result<Option<DynRow>, DynModelError> {
        let rows = self.objects().with_trashed().where_raw(want.test());
        let rows = if lock { rows.locked() } else { rows };
        let row = rows.first_on(exec).await?;
        let mark = self.schema.soft_delete_column;
        let deleted = |r: &DynRow| mark.is_some_and(|c| r.get(c).is_some_and(|v| !v.is_null()));
        if row.as_ref().is_some_and(deleted) {
            return Err(self.is_deleted());
        }
        Ok(row)
    }

    async fn found_or_made(
        &self,
        want: &Wanted,
        tx: &mut PoolTx<'_>,
    ) -> Result<(DynRow, bool), DynModelError> {
        if let Some(row) = self.look(want, false, &mut *tx).await? {
            return Ok((row, false));
        }
        let why = match self.made(want, tx).await? {
            Ok(row) => return Ok((row, true)),
            Err(why) => why,
        };
        // Taken by the call that was first, or in another unique column.
        match self.look(want, true, &mut *tx).await? {
            Some(row) => Ok((row, false)),
            None => Err(why),
        }
    }

    async fn changed_or_made(
        &self,
        want: &Wanted,
        tx: &mut PoolTx<'_>,
    ) -> Result<(DynRow, bool), DynModelError> {
        if self.look(want, false, &mut *tx).await?.is_some() {
            if let Some(row) = self.changed(want, tx).await? {
                return Ok((row, false));
            }
        }
        let why = match self.made(want, tx).await? {
            Ok(row) => return Ok((row, true)),
            Err(why) => why,
        };
        if self.look(want, true, &mut *tx).await?.is_none() {
            return Err(why);
        }
        let row = self.changed(want, tx).await?;
        Ok((row.ok_or(why)?, false))
    }

    /// The row with its new values; `None` when it is gone.
    async fn changed(
        &self,
        want: &Wanted,
        tx: &mut PoolTx<'_>,
    ) -> Result<Option<DynRow>, DynModelError> {
        if !want.set.is_empty() {
            let rows = self.objects().where_raw(want.test());
            let point = Savepoint::open(tx).await?;
            if let Err(why) = rows.update_on(&want.set, &mut *tx).await {
                drop(point.undo(tx).await);
                return Err(why);
            }
            point.keep(tx).await?;
        }
        // An update that changes nothing leaves the old view of a snapshot.
        self.look(want, true, tx).await
    }

    /// The new row. The inner error says that another row has one of its
    /// unique values.
    async fn made(
        &self,
        want: &Wanted,
        tx: &mut PoolTx<'_>,
    ) -> Result<Result<DynRow, DynModelError>, DynModelError> {
        let point = Savepoint::open(tx).await?;
        match self.insert_on(&want.row, &mut *tx).await {
            Ok(row) => {
                point.keep(tx).await?;
                Ok(Ok(row))
            }
            // The first error says why, not a failed rollback.
            Err(why) => match point.undo(tx).await {
                Ok(()) if why.is_taken() => Ok(Err(why)),
                _ => Err(why),
            },
        }
    }
}

impl Wanted {
    fn test(&self) -> WhereExpr {
        let is = |(c, v): &(&'static str, SqlValue)| Filter::new(c, Op::Eq, v.clone()).into();
        WhereExpr::And(self.by.iter().map(is).collect())
    }
}
