//! Many rows in one call: insert, insert the new ones, insert or update by a
//! unique key, and update by the primary key.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::{DynModel, DynModelError};
use rustango::__dynmodels::{self as seam, Cell, JsonBody, Savepoint};
use rustango::core::{
    BulkInsertQuery, BulkUpdateQuery, ConflictClause, FieldSchema, Filter, LockMode, Op,
    SelectQuery, SqlValue, WhereExpr,
};
use rustango::forms::FormError;
use rustango::sql::{atomic, atomic_retry, DialectKind, Pool, PoolTx, RetryOptions};

/// Keys in one look for rows that are there.
const KEYS: usize = 200;

/// What a call does with its rows.
#[derive(Clone)]
pub(crate) enum Many {
    Insert,
    /// Update the row with the same value in these columns, else insert.
    Upsert(Vec<&'static str>),
    /// Leave out a row whose value in these columns another one has.
    Missing(Vec<&'static str>),
    /// Update by the primary key.
    Update,
}

impl Many {
    /// The columns every row needs a value in.
    pub(crate) fn by(&self) -> &[&'static str] {
        match self {
            Self::Upsert(by) | Self::Missing(by) => by,
            Self::Insert | Self::Update => &[],
        }
    }
}

/// A row with its number, which starts at 1 and is told in an error.
pub(crate) type Numbered<'a> = (usize, &'a Map<String, Value>);

fn numbered(rows: &[Map<String, Value>]) -> Vec<Numbered<'_>> {
    rows.iter().enumerate().map(|(i, r)| (i + 1, r)).collect()
}

/// Rows with the same columns, for one statement.
#[derive(Clone)]
pub(crate) struct Batch {
    /// The columns the caller named.
    given: Vec<&'static str>,
    columns: Vec<&'static str>,
    numbers: Vec<usize>,
    rows: Vec<Vec<SqlValue>>,
}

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
        self.write_many(Many::Insert, rows, pool).await
    }

    /// [`Self::insert_many`] in your open transaction. A wrong row takes all of
    /// them back, and the transaction goes on.
    ///
    /// # Errors
    /// As [`Self::insert_many`].
    pub async fn insert_many_on(
        &self,
        rows: &[Map<String, Value>],
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        self.write_many_on(&Many::Insert, rows, tx).await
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
        let how = Many::Upsert(self.upsert_key(by)?);
        self.write_many(how, rows, pool).await
    }

    /// [`Self::upsert_many`] in your open transaction, as [`Self::insert_many_on`].
    ///
    /// # Errors
    /// As [`Self::upsert_many`].
    pub async fn upsert_many_on(
        &self,
        rows: &[Map<String, Value>],
        by: &[&str],
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        let how = Many::Upsert(self.upsert_key(by)?);
        self.write_many_on(&how, rows, tx).await
    }

    /// Insert the rows whose `by` no row has yet, and leave the others as they
    /// are; returns how many it inserted. `by` is the key, or the columns of one
    /// unique index. Of two new rows with the same `by` the first one wins.
    ///
    /// # Errors
    /// [`DynModelError::NotUnique`] when no index makes `by` unique; else as
    /// [`Self::insert_many`], also for a row that is taken by another unique
    /// index; [`DynModelError::Deleted`] is the reason for a row whose key a
    /// deleted one has.
    pub async fn insert_missing(
        &self,
        rows: &[Map<String, Value>],
        by: &[&str],
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        let how = Many::Missing(self.unique_key(by)?);
        self.on(pool)?;
        // A wrong value needs no connection to be found.
        if self.batches(&how, numbered(rows))?.is_empty() {
            return Ok(0);
        }
        let all = Arc::new((self.clone(), how, rows.to_vec()));
        atomic_retry(pool, RetryOptions::new(3), move |tx| {
            let all = all.clone();
            Box::pin(async move {
                let (model, how, rows) = &*all;
                model.write_many_on(how, rows, &mut *tx.lock().await?).await
            })
        })
        .await
    }

    /// [`Self::insert_missing`] in your open transaction, as
    /// [`Self::insert_many_on`].
    ///
    /// # Errors
    /// As [`Self::insert_missing`]. In a transaction that never sees the rows
    /// others add meanwhile, such as a repeatable-read one of PostgreSQL, such a
    /// row is a refused one.
    pub async fn insert_missing_on(
        &self,
        rows: &[Map<String, Value>],
        by: &[&str],
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        let how = Many::Missing(self.unique_key(by)?);
        self.write_many_on(&how, rows, tx).await
    }

    /// Set each row's own values in the row with its key: `{"id": 7, "stock":
    /// 3}`. All or none; returns how many rows are there. Of two with the same
    /// key the last one wins.
    ///
    /// # Errors
    /// [`DynModelError::Row`] with the number of the first wrong row: one
    /// without its key, with a value as [`Self::update`] refuses it, or
    /// [`DynModelError::Deleted`]; else as [`Self::update`].
    pub async fn update_many(
        &self,
        rows: &[Map<String, Value>],
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        self.write_many(Many::Update, rows, pool).await
    }

    /// [`Self::update_many`] in your open transaction, as [`Self::insert_many_on`].
    ///
    /// # Errors
    /// As [`Self::update_many`].
    pub async fn update_many_on(
        &self,
        rows: &[Map<String, Value>],
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        self.write_many_on(&Many::Update, rows, tx).await
    }

    /// The columns of each index that lets no two rows be alike.
    #[cfg(feature = "console")]
    pub(crate) fn unique_columns(&self) -> &[Vec<String>] {
        &self.links.unique
    }

    fn not_unique(&self, why: String) -> DynModelError {
        DynModelError::NotUnique {
            table: self.table().to_owned(),
            why,
        }
    }

    /// `by` as columns, when no two rows can share them.
    pub(crate) fn unique_key(&self, by: &[&str]) -> Result<Vec<&'static str>, DynModelError> {
        self.check_writable()?;
        let mut key = Vec::with_capacity(by.len());
        for name in by {
            let f = self.field_named(name)?;
            if !Self::writable(f) {
                return Err(self.not_unique(format!("`{name}` is not written: use another key")));
            }
            key.push(f.column);
        }
        if key.is_empty() || !self.links.unique.iter().any(|u| same(u, &key)) {
            return Err(self.not_unique(format!(
                "two rows may have the same `{}`: add a unique index first",
                by.join(", ")
            )));
        }
        Ok(key)
    }

    /// [`Self::unique_key`] for an insert or update in one statement.
    pub(crate) fn upsert_key(&self, by: &[&str]) -> Result<Vec<&'static str>, DynModelError> {
        let key = self.unique_key(by)?;
        // There the database updates whatever unique index a row hits.
        if self.pin.kind() == DialectKind::Mysql {
            // Only a number that the server gives is never the one of another row.
            let given = |c: &String| {
                let field = self.schema.field_by_column(c);
                field.is_some_and(|f| f.primary_key && f.auto)
            };
            let mut others = self.links.unique.iter().filter(|u| !same(u, &key));
            if let Some(other) = others.find(|u| !u.iter().any(given)) {
                return Err(self.not_unique(format!(
                    "`{}` is unique too, and MySQL could update that row instead",
                    other.join(", ")
                )));
            }
        }
        Ok(key)
    }

    /// The columns the caller named in `row`, all columns to write, and their
    /// values, checked.
    #[allow(clippy::type_complexity)]
    fn columns_of(
        &self,
        how: &Many,
        row: &Map<String, Value>,
    ) -> Result<(Vec<&'static str>, Vec<(&'static str, SqlValue)>), DynModelError> {
        let missing = |name: &str| FormError::Missing {
            field: name.to_owned(),
        };
        let (given, values) = if matches!(how, Many::Update) {
            let key = self.key()?;
            let mut row = row.clone();
            // No other write names a key that the server numbers.
            let id = row.remove(key.name).filter(|v| !v.is_null());
            let id = sql_value(key, &id.ok_or_else(|| missing(key.name))?)?;
            let set = self.assignments(&row)?;
            let set = set.into_iter().map(|a| match a.value {
                rustango::core::Expr::Literal(v) => (a.column, v),
                _ => unreachable!("a plain value is a literal"),
            });
            let values: Vec<_> = std::iter::once((key.column, id)).chain(set).collect();
            (values.iter().map(|(c, _)| *c).collect(), values)
        } else {
            let members = self.members(row)?;
            let given = self.columns().filter(|f| members.has(f));
            let values = members.insert_values(self.schema, Self::writable)?;
            (given.map(|f| f.column).collect(), values)
        };
        let empty = |c: &&&str| {
            let mut values = values.iter();
            values.all(|(n, v)| *n != **c || matches!(v, SqlValue::Null))
        };
        if let Some(c) = how.by().iter().find(empty) {
            return Err(missing(c).into());
        }
        // The statement checks them too, but does not say which row is wrong.
        for (column, value) in &values {
            if let Some(f) = self.schema.field_by_column(column) {
                rustango::core::validate_value(self.table(), f, value)?;
            }
        }
        Ok((given, values))
    }

    /// `rows` as statements: one for each run of rows with the same columns.
    pub(crate) fn batches<'a>(
        &self,
        how: &Many,
        rows: impl IntoIterator<Item = Numbered<'a>>,
    ) -> Result<Vec<Batch>, DynModelError> {
        self.check_writable()?;
        let mut out: Vec<Batch> = Vec::new();
        // One statement of an update sets each row once.
        let mut keys = HashSet::new();
        for (number, row) in rows {
            let columns = self.columns_of(how, row);
            let (given, values) = columns.map_err(|why| in_row(number, why))?;
            let (columns, values): (Vec<_>, Vec<_>) = values.into_iter().unzip();
            let again = matches!(how, Many::Update) && !keys.insert(format!("{:?}", values[0]));
            match out.last_mut() {
                Some(b) if b.given == given && b.columns == columns && !again => {
                    b.numbers.push(number);
                    b.rows.push(values);
                }
                _ => {
                    if again {
                        keys.clear();
                        keys.insert(format!("{:?}", values[0]));
                    }
                    out.push(Batch {
                        given,
                        columns,
                        numbers: vec![number],
                        rows: vec![values],
                    });
                }
            }
        }
        Ok(out)
    }

    /// Run `batches` in an open transaction, which an error must end or undo.
    pub(crate) async fn save(
        &self,
        how: &Many,
        batches: Vec<Batch>,
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        let by = match how {
            Many::Insert | Many::Missing(_) => Vec::new(),
            Many::Upsert(by) => by.clone(),
            Many::Update => vec![self.key()?.column],
        };
        let deleted = self.schema.soft_delete_column.filter(|_| !by.is_empty());
        let mut saved = 0;
        for mut batch in batches {
            if let Many::Missing(by) = how {
                self.leave_out_known(by, &mut batch, tx).await?;
            }
            if batch.rows.is_empty() {
                continue;
            }
            // A row that sets the mark hides what was there. For any other the
            // look comes after, when the rows are locked by this write.
            let marks = deleted.is_some_and(|d| batch.given.contains(&d));
            if marks {
                self.refuse_deleted(&batch, &by, tx).await?;
            }
            let look = (deleted.is_some() && !marks).then(|| batch.clone());
            saved += self.run_batch(how, batch, tx).await?;
            if let Some(batch) = look {
                self.refuse_deleted(&batch, &by, tx).await?;
            }
        }
        Ok(saved)
    }

    async fn run_batch(
        &self,
        how: &Many,
        batch: Batch,
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        let on = self.on(&mut *tx)?;
        let n = batch.rows.len() as u64;
        if matches!(how, Many::Update) {
            let set = batch.columns[1..].to_vec();
            if set.is_empty() {
                return Ok(0);
            }
            let q = BulkUpdateQuery::new(self.schema, set, batch.rows);
            return on.update_many(&q).await.map_err(|e| self.refused(e));
        }
        let same = match how {
            Many::Upsert(by) if self.schema.audit_track.is_some() => {
                let parts = batch.rows.chunks(KEYS);
                parts.map(|rows| batch.same(rows, by)).collect()
            }
            _ => Vec::new(),
        };
        let mut q = BulkInsertQuery::new(self.schema, batch.columns, batch.rows);
        if let Many::Upsert(by) = how {
            let set = batch.given.iter().copied().filter(|c| !by.contains(c));
            let set: Vec<_> = set.collect();
            // Only the key: `DO NOTHING` would also hide a clash with another
            // unique index.
            let set = if set.is_empty() { by.clone() } else { set };
            q.on_conflict = Some(ConflictClause::do_update(by.clone(), set));
        }
        on.insert_many(q, same).await.map_err(|e| self.refused(e))?;
        Ok(n)
    }

    /// Take the rows out whose `by` a row has already, or one before them.
    async fn leave_out_known(
        &self,
        by: &[&'static str],
        batch: &mut Batch,
        tx: &mut PoolTx<'_>,
    ) -> Result<(), DynModelError> {
        let mut seen = HashSet::new();
        let mut keep = Vec::with_capacity(batch.rows.len());
        for (rows, numbers) in batch.rows.chunks(KEYS).zip(batch.numbers.chunks(KEYS)) {
            let there = self.rows_with(batch, rows, by, false, tx).await?;
            for (row, number) in rows.iter().zip(numbers) {
                let key = batch.key(row, by);
                let known = there.iter().find(|(k, _)| *k == key);
                if known.is_some_and(|(_, deleted)| *deleted) {
                    return Err(in_row(*number, self.is_deleted()));
                }
                keep.push(known.is_none() && seen.insert(format!("{key:?}")));
            }
        }
        batch.keep(&keep);
        Ok(())
    }

    /// The first of the rows whose `by` a deleted row has is an error.
    async fn refuse_deleted(
        &self,
        batch: &Batch,
        by: &[&'static str],
        tx: &mut PoolTx<'_>,
    ) -> Result<(), DynModelError> {
        for (rows, numbers) in batch.rows.chunks(KEYS).zip(batch.numbers.chunks(KEYS)) {
            let there = self.rows_with(batch, rows, by, true, tx).await?;
            if !there.iter().any(|(_, deleted)| *deleted) {
                continue;
            }
            // The database says which one: it may not tell `A` from `a`.
            for (row, number) in rows.iter().zip(numbers) {
                let row = std::slice::from_ref(row);
                let there = self.rows_with(batch, row, by, true, tx).await?;
                if there.iter().any(|(_, deleted)| *deleted) {
                    return Err(in_row(*number, self.is_deleted()));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn is_deleted(&self) -> DynModelError {
        DynModelError::Deleted {
            table: self.table().to_owned(),
        }
    }

    /// The `by` of each row that has the one of a row of `rows`, and whether it
    /// is deleted. A locking look sees what others wrote meanwhile.
    async fn rows_with(
        &self,
        batch: &Batch,
        rows: &[Vec<SqlValue>],
        by: &[&'static str],
        lock: bool,
        tx: &mut PoolTx<'_>,
    ) -> Result<Vec<(Vec<SqlValue>, bool)>, DynModelError> {
        let mut read = by
            .iter()
            .map(|c| self.field_named(c))
            .collect::<Result<Vec<_>, _>>()?;
        let deleted = self.schema.soft_delete_column;
        if let Some(d) = deleted.filter(|d| !by.contains(d)) {
            read.push(self.field_named(d)?);
        }
        let mut q = SelectQuery::new(self.schema);
        q.where_clause = batch.same(rows, by);
        q.projection = Some(read.iter().map(|f| f.column).collect());
        q.lock_mode = lock.then(locked);
        let cells: Vec<_> = read.iter().map(|f| Cell::of(f)).collect();
        let found = self.on(&mut *tx)?.rows(&q, &cells).await?;
        let of = |row: &Value| {
            let key = read[..by.len()].iter().map(|f| sql_value(f, &row[f.name]));
            let deleted = deleted.is_some_and(|d| !row[d].is_null());
            Ok((key.collect::<Result<Vec<_>, DynModelError>>()?, deleted))
        };
        found.iter().map(of).collect()
    }

    /// All rows in one transaction. When the database refuses them, a second
    /// one goes by halves to the first wrong row.
    async fn write_many(
        &self,
        how: Many,
        rows: &[Map<String, Value>],
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        self.check_writable()?;
        self.on(pool)?;
        let batches = self.batches(&how, numbered(rows))?;
        if batches.is_empty() {
            return Ok(0);
        }
        let (model, first) = (self.clone(), how.clone());
        let (again, mut batches) = (self.retries(), batches);
        let done = atomic_retry(pool, retry(again), move |tx| {
            let batches = match again {
                true => batches.clone(),
                false => std::mem::take(&mut batches),
            };
            let (model, how) = (model.clone(), first.clone());
            Box::pin(async move { model.save(&how, batches, &mut *tx.lock().await?).await })
        })
        .await;
        let why = match done {
            Err(why) if why.is_refused() => why,
            done => return done,
        };
        let (model, rows) = (self.clone(), rows.to_vec());
        atomic(pool, move |tx| {
            Box::pin(async move {
                let mut tx = tx.lock().await?;
                model.in_halves(&how, &numbered(&rows), why, &mut tx).await
            })
        })
        .await
    }

    /// An audited write looks for its rows first, and on MySQL two such looks
    /// at once can lock each other out: the loser runs again.
    pub(crate) fn retries(&self) -> bool {
        self.schema.audit_track.is_some()
    }

    async fn write_many_on(
        &self,
        how: &Many,
        rows: &[Map<String, Value>],
        tx: &mut PoolTx<'_>,
    ) -> Result<u64, DynModelError> {
        self.check_writable()?;
        self.on(&mut *tx)?;
        let rows = numbered(rows);
        let why = match self.step(how, &rows, tx).await? {
            Ok(saved) => return Ok(saved),
            Err(why) => why,
        };
        let point = Savepoint::open(tx).await?;
        let done = self.in_halves(how, &rows, why, tx).await;
        match &done {
            Ok(_) => point.keep(tx).await?,
            // The first error says why, not a failed rollback.
            Err(_) => drop(point.undo(tx).await),
        }
        done
    }

    /// Save `rows`, or nothing. The inner error is a refusal: a part of the
    /// rows may still go in.
    async fn step(
        &self,
        how: &Many,
        rows: &[Numbered<'_>],
        tx: &mut PoolTx<'_>,
    ) -> Result<Result<u64, DynModelError>, DynModelError> {
        let batches = self.batches(how, rows.iter().copied())?;
        if batches.is_empty() {
            return Ok(Ok(0));
        }
        let point = Savepoint::open(tx).await?;
        match self.save(how, batches, tx).await {
            Ok(saved) => {
                point.keep(tx).await?;
                Ok(Ok(saved))
            }
            Err(why) => match point.undo(tx).await {
                Ok(()) if why.is_refused() => Ok(Err(why)),
                _ => Err(why),
            },
        }
    }

    /// Save `rows`, which the database refused together because of `why`, in
    /// parts up to the first wrong one.
    fn in_halves<'a>(
        &'a self,
        how: &'a Many,
        rows: &'a [Numbered<'a>],
        why: DynModelError,
        tx: &'a mut PoolTx<'_>,
    ) -> Pin<Box<dyn Future<Output = Result<u64, DynModelError>> + Send + 'a>> {
        Box::pin(async move {
            if let [one] = rows {
                if let Many::Missing(by) = how {
                    // Another writer was first, or the database finds two texts alike.
                    if why.is_taken() && self.is_there(by, *one, tx).await? {
                        return Ok(0);
                    }
                }
                return Err(in_row(one.0, why));
            }
            let (first, rest) = rows.split_at(rows.len() / 2);
            let mut saved = 0;
            for half in [first, rest] {
                saved += match self.step(how, half, tx).await? {
                    Ok(saved) => saved,
                    Err(why) => self.in_halves(how, half, why, tx).await?,
                };
            }
            Ok(saved)
        })
    }

    async fn is_there(
        &self,
        by: &[&'static str],
        (number, row): Numbered<'_>,
        tx: &mut PoolTx<'_>,
    ) -> Result<bool, DynModelError> {
        let how = Many::Missing(by.to_vec());
        let batches = self.batches(&how, [(number, row)])?;
        let there = self
            .rows_with(&batches[0], &batches[0].rows, by, true, tx)
            .await?;
        match there.first() {
            Some((_, true)) => Err(in_row(number, self.is_deleted())),
            found => Ok(found.is_some()),
        }
    }
}

impl Batch {
    /// The values of `row` in the columns `by`.
    fn key(&self, row: &[SqlValue], by: &[&str]) -> Vec<SqlValue> {
        let of = |c: &&str| {
            let at = self.columns.iter().position(|n| n == c);
            row[at.expect("a row has its key")].clone()
        };
        by.iter().map(of).collect()
    }

    /// Finds the stored rows with the same `by` as one of `rows`.
    fn same(&self, rows: &[Vec<SqlValue>], by: &[&'static str]) -> WhereExpr {
        match by {
            [one] => {
                let values = rows.iter().map(|r| self.key(r, by).remove(0)).collect();
                Filter::new(one, Op::In, SqlValue::List(values)).into()
            }
            _ => WhereExpr::Or(
                rows.iter()
                    .map(|r| {
                        let parts = by.iter().zip(self.key(r, by));
                        let parts = parts.map(|(c, v)| Filter::new(c, Op::Eq, v).into());
                        WhereExpr::And(parts.collect())
                    })
                    .collect(),
            ),
        }
    }

    fn keep(&mut self, keep: &[bool]) {
        let mut is = keep.iter();
        self.rows.retain(|_| *is.next().expect("one for each row"));
        let mut is = keep.iter();
        self.numbers
            .retain(|_| *is.next().expect("one for each row"));
    }
}

fn same(columns: &[String], key: &[&str]) -> bool {
    columns.len() == key.len() && columns.iter().all(|c| key.contains(&c.as_str()))
}

/// `value`, as JSON has it, as `field` binds it.
pub(crate) fn sql_value(field: &FieldSchema, value: &Value) -> Result<SqlValue, DynModelError> {
    let mut body = JsonBody::default();
    body.set(field, value);
    Ok(body.read(field)?.expect("it was just set"))
}

/// The rows found stay as they are until the transaction ends. SQLite has one
/// writer, so there it needs no lock.
pub(crate) fn locked() -> LockMode {
    let mut lock = LockMode::default();
    lock.silent_on_sqlite = true;
    lock
}

pub(crate) fn retry(again: bool) -> RetryOptions {
    RetryOptions::new(if again { 3 } else { 1 })
}

/// `why`, of the row `number`.
fn in_row(row: usize, why: DynModelError) -> DynModelError {
    match why {
        DynModelError::Row { .. } => why,
        why => DynModelError::Row {
            row,
            why: Box::new(why),
        },
    }
}

impl DynModelError {
    /// The database refused the values, so other rows may still go in.
    fn is_refused(&self) -> bool {
        match self {
            Self::BrokenRule { .. } => true,
            Self::Exec(e) => seam::refused_values(e, &[]).is_some(),
            _ => false,
        }
    }

    /// Another row has the same value in a unique column.
    pub(crate) fn is_taken(&self) -> bool {
        matches!(self, Self::Exec(e) if e.is_unique_violation())
    }
}
