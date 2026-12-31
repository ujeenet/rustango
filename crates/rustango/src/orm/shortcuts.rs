//! The model shortcut traits: `Post::find(1, &pool)`, `Post::all(&pool)`,
//! `post.refresh_from_db(&pool)` and the rest.
//!
//! `#[derive(Model)]` implements them; bring them into scope with
//! `use rustango::prelude::*;`. Only the write core (`objects`, `insert`,
//! `save`, `save_if`, `delete` and their `_on` / `_tx` forms) is inherent.
//!
//! - [`ModelShortcuts`](crate::orm::shortcuts::ModelShortcuts): every model.
//! - [`PkShortcuts`](crate::orm::shortcuts::PkShortcuts): models with a primary key.
//! - [`SoftDeleteShortcuts`](crate::orm::shortcuts::SoftDeleteShortcuts): models with a
//!   `soft_delete` column.
//!
//! A field or inherent method of the same name wins over a shortcut; the
//! shortcut stays reachable fully qualified:
//!
//! ```
//! use rustango::prelude::*;
//!
//! #[derive(Model)]
//! #[rustango(table = "shortcuts_doc_tally")]
//! pub struct Tally {
//!     #[rustango(primary_key)]
//!     pub id: Auto<i64>,
//!     pub count: i64,
//! }
//!
//! async fn rows(pool: &rustango::sql::Pool) -> Result<i64, rustango::sql::ExecError> {
//!     let _typed = Tally::count; // the column
//!     <Tally as ModelShortcuts>::count(pool).await // the shortcut
//! }
//! # fn main() {}
//! ```
//!
//! A model without a primary key has no [`PkShortcuts`](crate::orm::shortcuts::PkShortcuts):
//!
//! ```compile_fail,E0599
//! use rustango::prelude::*;
//!
//! #[derive(Model)]
//! #[rustango(table = "shortcuts_doc_log")]
//! pub struct Log {
//!     pub line: String,
//! }
//!
//! async fn one(pool: &rustango::sql::Pool) {
//!     let _ = Log::find(1_i64, pool).await;
//! }
//! # fn main() {}
//! ```
//!
//! New methods may land on these traits in a minor release. When one
//! clashes with a method of another trait in scope (E0034), call it as
//! `<T as ModelShortcuts>::method`.

use crate::core::{Model, SqlValue, TypedFieldList};
use crate::query::QuerySet;
use crate::sql;
use crate::sql::{
    CounterPool as _, DecodeModel, ExecError, ExistsPool as _, FetcherPool as _, FlatScalar,
    HasPkValue, Pool, SqlExecutor,
};
use std::collections::HashSet;
use std::future::Future;

/// The row-not-found error the throwing shortcuts return.
pub(crate) fn not_found() -> ExecError {
    ExecError::Driver(sqlx::Error::RowNotFound)
}

/// Seals the shortcut traits: only `#[derive(Model)]` implements it.
#[doc(hidden)]
pub trait __Sealed {}

/// Backs [`PkShortcuts::upsert`]: only models with an `Auto` primary key.
#[doc(hidden)]
pub trait __Upsert {
    fn __rustango_upsert(
        &mut self,
        pool: &Pool,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;
    fn __rustango_upsert_on<'c, E: SqlExecutor<'c>>(
        &mut self,
        executor: E,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;
}

/// Backs [`PkShortcuts::insert_or_ignore`]: only models without `audit`.
#[doc(hidden)]
pub trait __InsertOrIgnore {
    fn __rustango_insert_or_ignore(
        &mut self,
        pool: &Pool,
    ) -> impl Future<Output = Result<bool, ExecError>> + Send;
}

/// Shortcuts on every `#[derive(Model)]` type.
///
/// The bulk writes are generated per model (audit, `Auto` read-back);
/// the reads are thin wrappers over `QuerySet::<Self>::default()`, so a
/// model's global scopes apply and soft-deleted rows stay hidden.
pub trait ModelShortcuts: __Sealed + Model + DecodeModel + Sync + Sized + 'static {
    /// Every row. Loads the whole table: page or stream large ones.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn all(pool: &Pool) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().fetch(pool)
    }

    /// The first row by primary key, if any.
    ///
    /// # Errors
    /// As `QuerySet::first`.
    fn first(pool: &Pool) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().first(pool)
    }

    /// The row with the highest primary key, if any.
    ///
    /// # Errors
    /// As `QuerySet::last`.
    fn last(pool: &Pool) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().last(pool)
    }

    /// [`Self::first`], erroring on an empty table.
    ///
    /// # Errors
    /// As [`Self::first`]; a not-found error
    /// ([`ExecError::is_not_found`]) when the table is empty.
    fn first_or_fail(pool: &Pool) -> impl Future<Output = Result<Self, ExecError>> + Send {
        let first = QuerySet::<Self>::default().first(pool);
        async move { first.await?.ok_or_else(not_found) }
    }

    /// [`Self::first`], or `fallback()` when the table is empty.
    ///
    /// # Errors
    /// As [`Self::first`].
    fn first_or<F>(pool: &Pool, fallback: F) -> impl Future<Output = Result<Self, ExecError>>
    where
        F: FnOnce() -> Self,
    {
        let first = QuerySet::<Self>::default().first(pool);
        async move { Ok(first.await?.unwrap_or_else(fallback)) }
    }

    /// The first row where field `col` equals `val`.
    ///
    /// # Errors
    /// As `QuerySet::first`.
    fn first_where(
        col: &str,
        val: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().filter(col, val).first(pool)
    }

    /// The one row where field `col` equals `val`.
    ///
    /// # Errors
    /// A not-found error when no row matches, `MultipleRowsReturned`
    /// when several do; otherwise as
    /// [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn sole(
        col: &str,
        val: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<Self, ExecError>> + Send {
        let rows = QuerySet::<Self>::default().filter(col, val).fetch(pool);
        async move {
            let mut rows = rows.await?;
            match rows.len() {
                0 => Err(not_found()),
                1 => Ok(rows.remove(0)),
                n => Err(ExecError::__multiple_rows_returned(
                    "sole",
                    Self::SCHEMA.name,
                    n,
                )),
            }
        }
    }

    /// Up to `n` rows, in no set order.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn take(n: i64, pool: &Pool) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().limit(n).fetch(pool)
    }

    /// Page `page` (from 1) of `per_page` rows, by `LIMIT` / `OFFSET`.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn for_page(
        page: i64,
        per_page: i64,
        pool: &Pool,
    ) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        let offset = crate::query::list_params::page_offset(page, per_page);
        QuerySet::<Self>::default()
            .limit(per_page)
            .offset(offset)
            .fetch(pool)
    }

    /// [`Self::for_page`] and the total row count: `(rows, total)`, two queries.
    ///
    /// # Errors
    /// As [`Self::for_page`] and [`Self::count`].
    fn paginate(
        page: i64,
        per_page: i64,
        pool: &Pool,
    ) -> impl Future<Output = Result<(Vec<Self>, i64), ExecError>> + Send {
        async move {
            let total = QuerySet::<Self>::default().count(pool).await?;
            let rows = <Self as ModelShortcuts>::for_page(page, per_page, pool).await?;
            Ok((rows, total))
        }
    }

    /// `n` rows in random order: a full scan and sort, no index helps.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn random_n(n: i64, pool: &Pool) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default()
            .order_random()
            .limit(n)
            .fetch(pool)
    }

    /// One random row; see [`Self::random_n`].
    ///
    /// # Errors
    /// As [`Self::random_n`].
    fn random(pool: &Pool) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        let rows = <Self as ModelShortcuts>::random_n(1, pool);
        async move { Ok(rows.await?.into_iter().next()) }
    }

    /// Every row, ascending by field `field`.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn oldest(
        field: &str,
        pool: &Pool,
    ) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default()
            .order_by(&[(field, false)])
            .fetch(pool)
    }

    /// Every row, descending by field `field`.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn newest(
        field: &str,
        pool: &Pool,
    ) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default()
            .order_by(&[(field, true)])
            .fetch(pool)
    }

    /// The row with the largest non-NULL `field` (a field name).
    ///
    /// # Errors
    /// As `QuerySet::latest`.
    fn latest(
        field: &str,
        pool: &Pool,
    ) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().latest(field, pool)
    }

    /// The row with the smallest non-NULL `field`.
    ///
    /// # Errors
    /// As `QuerySet::earliest`.
    fn earliest(
        field: &str,
        pool: &Pool,
    ) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().earliest(field, pool)
    }

    /// `SELECT COUNT(*)` over the table.
    ///
    /// # Errors
    /// As [`CounterPool::count`](crate::sql::CounterPool::count).
    fn count(pool: &Pool) -> impl Future<Output = Result<i64, ExecError>> + Send {
        QuerySet::<Self>::default().count(pool)
    }

    /// `true` when the table has a row.
    ///
    /// # Errors
    /// As [`ExistsPool::exists`](crate::sql::ExistsPool::exists).
    fn exists(pool: &Pool) -> impl Future<Output = Result<bool, ExecError>> + Send {
        QuerySet::<Self>::default().exists(pool)
    }

    /// `true` when the table is empty.
    ///
    /// # Errors
    /// As [`Self::exists`].
    fn doesnt_exist(pool: &Pool) -> impl Future<Output = Result<bool, ExecError>> + Send {
        let any = QuerySet::<Self>::default().exists(pool);
        async move { any.await.map(|e| !e) }
    }

    /// Field `col` of the first row.
    ///
    /// # Errors
    /// `UnknownField` for a name that is no field; otherwise as
    /// `ValuesFlatQuerySet::first`.
    fn value<U: FlatScalar>(
        col: &str,
        pool: &Pool,
    ) -> impl Future<Output = Result<Option<U>, ExecError>> + Send {
        let col = crate::sql::model_shortcuts::resolve_col::<Self>(col);
        async move {
            QuerySet::<Self>::default()
                .values_list_flat(col?)
                .first::<U>(pool)
                .await
        }
    }

    /// One column of every row; `Option<_>` for a nullable one.
    ///
    /// # Errors
    /// As `ValuesFlatQuerySet::fetch`.
    fn pluck<U: FlatScalar>(
        col: &'static str,
        pool: &Pool,
    ) -> impl Future<Output = Result<Vec<U>, ExecError>> + Send {
        QuerySet::<Self>::default()
            .values_list_flat(col)
            .fetch::<U>(pool)
    }

    /// The model's SQL table name.
    #[must_use]
    fn table_name() -> &'static str {
        Self::SCHEMA.table
    }

    /// The primary key's SQL column, `None` without one.
    #[must_use]
    fn primary_key_column() -> Option<&'static str> {
        Self::SCHEMA.primary_key().map(|f| f.column)
    }

    /// Insert `rows` in one statement, or in chunks inside one transaction
    /// past the bind cap. A database-filled `Auto` must be `Unset` on every
    /// row or `Set` on every row; it is read back from `RETURNING` (MySQL
    /// has none and leaves it unset). An audited model writes one `create`
    /// audit row per row in the same transaction. Empty `rows` is a no-op.
    ///
    /// # Errors
    /// [`ExecError`] for validation, mixed `Auto` rows, SQL or driver failures.
    fn bulk_insert(
        rows: &mut [Self],
        pool: &Pool,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;

    /// [`Self::bulk_insert`] on any [`SqlExecutor`]. An audited model
    /// refuses it: use [`Self::bulk_insert`].
    ///
    /// # Errors
    /// As [`Self::bulk_insert`].
    fn bulk_insert_on<'c, E: SqlExecutor<'c>>(
        rows: &mut [Self],
        executor: E,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;

    /// Insert `rows`, updating `update_cols` on a conflict over the unique
    /// `target` columns. MySQL refuses a `target` that is not the table's
    /// only unique key. Rows repeating a key: the last wins. An audited
    /// model writes a `create` or `update` audit row per row; MySQL
    /// refuses that. Empty `rows` is a no-op.
    ///
    /// # Errors
    /// [`ExecError`] for validation, SQL or driver failures.
    fn bulk_upsert(
        rows: &[Self],
        target: &[&'static str],
        update_cols: &[&'static str],
        pool: &Pool,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;

    /// [`Self::bulk_upsert`] on any [`SqlExecutor`]. An audited model is refused.
    ///
    /// # Errors
    /// As [`Self::bulk_upsert`].
    fn bulk_upsert_on<'c, E: SqlExecutor<'c>>(
        rows: &[Self],
        target: &[&'static str],
        update_cols: &[&'static str],
        executor: E,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;

    /// Insert `rows`, skipping each one that hits a unique constraint.
    ///
    /// # Errors
    /// As [`Self::bulk_upsert`].
    fn bulk_insert_or_ignore(
        rows: &[Self],
        pool: &Pool,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;

    /// [`Self::bulk_insert_or_ignore`] on any [`SqlExecutor`]. An audited
    /// model is refused.
    ///
    /// # Errors
    /// As [`Self::bulk_insert_or_ignore`].
    fn bulk_insert_or_ignore_on<'c, E: SqlExecutor<'c>>(
        rows: &[Self],
        executor: E,
    ) -> impl Future<Output = Result<(), ExecError>> + Send;
}

/// Shortcuts on models with a primary key. Writes keyed on the PK ignore
/// global scopes, as `save` and `delete` do.
pub trait PkShortcuts: ModelShortcuts + HasPkValue {
    /// The row whose primary key is `pk`, `None` when there is none.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn find(
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send {
        // `where_key` fits an integer to the key's width.
        let rows = QuerySet::<Self>::default()
            .where_key(pk)
            .limit(1)
            .fetch(pool);
        async move { Ok(rows.await?.into_iter().next()) }
    }

    /// [`Self::find`], erroring when no row matches.
    ///
    /// # Errors
    /// As [`Self::find`]; a not-found error ([`ExecError::is_not_found`])
    /// when no row matches.
    fn find_or_fail(
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<Self, ExecError>> + Send {
        let row = <Self as PkShortcuts>::find(pk, pool);
        async move { row.await?.ok_or_else(not_found) }
    }

    /// [`Self::find`], or `fallback()` when no row matches.
    ///
    /// # Errors
    /// As [`Self::find`].
    fn find_or<F>(
        pk: impl Into<SqlValue>,
        pool: &Pool,
        fallback: F,
    ) -> impl Future<Output = Result<Self, ExecError>>
    where
        F: FnOnce() -> Self,
    {
        let row = <Self as PkShortcuts>::find(pk, pool);
        async move { Ok(row.await?.unwrap_or_else(fallback)) }
    }

    /// [`Self::find_or`], also telling whether the row was found (`true`)
    /// or built by `fallback` (`false`).
    ///
    /// # Errors
    /// As [`Self::find`].
    fn find_or_new<F>(
        pk: impl Into<SqlValue>,
        pool: &Pool,
        fallback: F,
    ) -> impl Future<Output = Result<(Self, bool), ExecError>>
    where
        F: FnOnce() -> Self,
    {
        let row = <Self as PkShortcuts>::find(pk, pool);
        async move {
            Ok(match row.await? {
                Some(row) => (row, true),
                None => (fallback(), false),
            })
        }
    }

    /// [`Self::find_or_new`] that also saves the `fallback` row, through
    /// [`get_or_create`](crate::sql::get_or_create): a soft-deleted row
    /// with key `pk` is refused, never duplicated or overwritten.
    ///
    /// # Errors
    /// As [`Self::find`] and `insert`; [`ExecError::SoftDeleted`] when the
    /// row with key `pk` is soft-deleted.
    fn find_or_insert<F>(
        pk: impl Into<SqlValue>,
        pool: &Pool,
        fallback: F,
    ) -> impl Future<Output = Result<(Self, bool), ExecError>>
    where
        F: FnOnce() -> Self;

    /// Every row whose primary key is in `pks`, in table order; a key
    /// with no row is skipped.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn find_many<V>(
        pks: impl IntoIterator<Item = V>,
        pool: &Pool,
    ) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send
    where
        V: Into<SqlValue>,
    {
        let values: Vec<SqlValue> = pks.into_iter().map(Into::into).collect();
        async move {
            if values.is_empty() {
                return Ok(Vec::new());
            }
            let Some(pk) = Self::SCHEMA.primary_key() else {
                return Ok(Vec::new());
            };
            let key = format!("{}__in", pk.name);
            let batches = sql::__rustango_in_batches::<Self>(values, pool)?;
            let split = batches.len() > 1;
            let mut rows = Vec::new();
            for keys in batches {
                rows.extend(
                    QuerySet::<Self>::default()
                        .filter(&key, SqlValue::List(keys))
                        .fetch(pool)
                        .await?,
                );
            }
            if split {
                rows = sql::__rustango_dedupe_by_pk(rows);
            }
            Ok(rows)
        }
    }

    /// [`Self::find_many`], erroring when any key matches no row. A key
    /// counts as found when the database matches it, so keys the
    /// collation folds together (`abc` / `ABC` on MySQL) pass.
    ///
    /// # Errors
    /// As [`Self::find_many`]; a not-found error when a key matches no row.
    fn find_many_or_fail<V>(
        pks: impl IntoIterator<Item = V>,
        pool: &Pool,
    ) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send
    where
        V: Into<SqlValue>,
    {
        let values: Vec<SqlValue> = pks.into_iter().map(Into::into).collect();
        async move {
            if values.is_empty() {
                return Ok(Vec::new());
            }
            let mut seen = HashSet::new();
            let keys: Vec<SqlValue> = values
                .iter()
                .filter(|v| seen.insert(v.to_display_string()))
                .cloned()
                .collect();
            let rows = <Self as PkShortcuts>::find_many(values, pool).await?;
            let found: HashSet<String> = rows
                .iter()
                .map(|r| r.__rustango_pk_value_impl().to_display_string())
                .collect();
            // A key with no exact twin among the rows may still match one
            // under the column's collation: the database decides.
            for key in keys {
                if found.contains(&key.to_display_string()) {
                    continue;
                }
                if !QuerySet::<Self>::default()
                    .where_key(key)
                    .exists(pool)
                    .await?
                {
                    return Err(not_found());
                }
            }
            Ok(rows)
        }
    }

    /// `true` when a row with primary key `pk` exists; reads no row.
    ///
    /// # Errors
    /// As [`ExistsPool::contains_pk`](crate::sql::ExistsPool::contains_pk).
    fn contains_pk(
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<bool, ExecError>> + Send {
        let pk: SqlValue = pk.into();
        QuerySet::<Self>::default().contains_pk(pool, pk)
    }

    /// Every row in batches of `n` by `LIMIT` / `OFFSET` in primary-key
    /// order, `cb` once per batch; an `Err` from `cb` stops and is
    /// returned. OFFSET is O(N²): prefer [`Self::chunk_by_id`] on big tables.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch), or `cb`'s error.
    fn chunk<F, Fut>(n: i64, pool: &Pool, mut cb: F) -> impl Future<Output = Result<(), ExecError>>
    where
        F: FnMut(Vec<Self>) -> Fut,
        Fut: Future<Output = Result<(), ExecError>>,
    {
        async move {
            // The field name: `filter` / `order_by` take fields, not columns.
            let Some(pk) = Self::SCHEMA.primary_key() else {
                return Ok(());
            };
            let mut offset: i64 = 0;
            loop {
                let rows: Vec<Self> = QuerySet::<Self>::default()
                    .order_by(&[(pk.name, false)])
                    .limit(n)
                    .offset(offset)
                    .fetch(pool)
                    .await?;
                if rows.is_empty() {
                    return Ok(());
                }
                let len = rows.len() as i64;
                cb(rows).await?;
                if len < n {
                    return Ok(());
                }
                offset += n;
            }
        }
    }

    /// [`Self::chunk`] by keyset (`WHERE pk > last LIMIT n`): O(N) in
    /// total, for any orderable key.
    ///
    /// # Errors
    /// As [`Self::chunk`].
    fn chunk_by_id<F, Fut>(
        n: i64,
        pool: &Pool,
        mut cb: F,
    ) -> impl Future<Output = Result<(), ExecError>>
    where
        F: FnMut(Vec<Self>) -> Fut,
        Fut: Future<Output = Result<(), ExecError>>,
    {
        async move {
            let Some(pk) = Self::SCHEMA.primary_key() else {
                return Ok(());
            };
            let key = format!("{}__gt", pk.name);
            let mut last_seen: Option<SqlValue> = None;
            loop {
                let mut qs = QuerySet::<Self>::default();
                if let Some(v) = last_seen.take() {
                    qs = qs.filter(key.as_str(), v);
                }
                let rows: Vec<Self> = qs
                    .order_by(&[(pk.name, false)])
                    .limit(n)
                    .fetch(pool)
                    .await?;
                let len = rows.len() as i64;
                let Some(max_pk) = rows.last().map(HasPkValue::__rustango_pk_value_impl) else {
                    return Ok(());
                };
                cb(rows).await?;
                if len < n {
                    return Ok(());
                }
                last_seen = Some(max_pk);
            }
        }
    }

    /// [`Self::chunk_by_id`] with `cb` once per row.
    ///
    /// # Errors
    /// As [`Self::chunk`].
    fn each<F, Fut>(
        batch: i64,
        pool: &Pool,
        mut cb: F,
    ) -> impl Future<Output = Result<(), ExecError>>
    where
        F: FnMut(Self) -> Fut,
        Fut: Future<Output = Result<(), ExecError>>,
    {
        async move {
            let Some(pk) = Self::SCHEMA.primary_key() else {
                return Ok(());
            };
            let key = format!("{}__gt", pk.name);
            let mut last_seen: Option<SqlValue> = None;
            loop {
                let mut qs = QuerySet::<Self>::default();
                if let Some(v) = last_seen.take() {
                    qs = qs.filter(key.as_str(), v);
                }
                let rows: Vec<Self> = qs
                    .order_by(&[(pk.name, false)])
                    .limit(batch)
                    .fetch(pool)
                    .await?;
                let len = rows.len() as i64;
                let Some(max_pk) = rows.last().map(HasPkValue::__rustango_pk_value_impl) else {
                    return Ok(());
                };
                for row in rows {
                    cb(row).await?;
                }
                if len < batch {
                    return Ok(());
                }
                last_seen = Some(max_pk);
            }
        }
    }

    /// This row's primary key as a [`SqlValue`].
    #[must_use]
    fn get_key(&self) -> SqlValue {
        self.__rustango_pk_value_impl()
    }

    /// `true` when `other` has the same primary key.
    fn is(&self, other: &Self) -> bool;

    /// `false` when `other` has the same primary key.
    fn is_not(&self, other: &Self) -> bool {
        !<Self as PkShortcuts>::is(self, other)
    }

    /// This row re-read by its primary key, as a new value; `None` when
    /// it is gone.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn fresh(&self, pool: &Pool) -> impl Future<Output = Result<Option<Self>, ExecError>> + Send;

    /// Re-read this row by its primary key and overwrite every field.
    ///
    /// # Errors
    /// As [`Self::fresh`]; a not-found error ([`ExecError::is_not_found`])
    /// when the row is gone.
    fn refresh_from_db(
        &mut self,
        pool: &Pool,
    ) -> impl Future<Output = Result<(), ExecError>> + Send {
        async move {
            *self = <Self as PkShortcuts>::fresh(self, pool)
                .await?
                .ok_or_else(not_found)?;
            Ok(())
        }
    }

    /// A clone ready to insert: an `Auto` primary key is reset to `Unset`,
    /// any other key is kept (set a new one first). Timestamps are kept.
    #[must_use]
    fn replicate(&self) -> Self;

    /// `UPDATE … SET col = col + by` on this row; `self` is not changed.
    /// Returns the rows written (0 when the row is gone).
    ///
    /// # Errors
    /// `UnknownField` for a name that is no field; otherwise as
    /// [`UpdaterPool::execute`](crate::sql::UpdaterPool::execute).
    fn increment(
        &self,
        col: &str,
        by: i64,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// [`Self::increment`] by `-by`.
    ///
    /// # Errors
    /// As [`Self::increment`].
    fn decrement(
        &self,
        col: &str,
        by: i64,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send {
        <Self as PkShortcuts>::increment(self, col, -by, pool)
    }

    /// `UPDATE … SET col = col + by` on every row.
    ///
    /// # Errors
    /// As [`Self::increment`].
    fn increment_each(
        col: &str,
        by: i64,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// [`Self::increment_each`] by `-by`.
    ///
    /// # Errors
    /// As [`Self::increment`].
    fn decrement_each(
        col: &str,
        by: i64,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send {
        <Self as PkShortcuts>::increment_each(col, -by, pool)
    }

    /// `UPDATE` only the named fields (or columns) of this row, by PK; the
    /// others stay. An empty list is a no-op. An `Unset` `Auto` key or a key with
    /// no row is `RowNotFound`. On an audited model the diff covers only
    /// these fields.
    ///
    /// # Errors
    /// As `save`, plus `UnknownField` for a name that is no field.
    fn save_partial(
        &mut self,
        fields: &[&str],
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// [`Self::save_partial`] with typed columns: `(Post::title, Post::slug)`.
    ///
    /// # Errors
    /// As [`Self::save_partial`].
    fn save_partial_typed<L: TypedFieldList<Self>>(
        &mut self,
        fields: L,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send {
        let names = fields.rust_field_names();
        async move {
            let refs: Vec<&str> = names.iter().copied().collect();
            <Self as PkShortcuts>::save_partial(self, &refs, pool).await
        }
    }

    /// Write per-row values of the named fields (or columns) for every
    /// object, matched by primary key, all or none. The key itself cannot
    /// be updated. Empty `objs` or `fields` is a no-op. Returns the rows
    /// written.
    ///
    /// # Errors
    /// `UnknownField` / `BulkUpdatePrimaryKey` for a bad name; otherwise
    /// [`ExecError`] for SQL or driver failures.
    fn bulk_update(
        objs: &[Self],
        fields: &[&str],
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// `UPDATE … SET set_col = set_val WHERE where_col = where_val`.
    ///
    /// # Errors
    /// As [`UpdaterPool::execute`](crate::sql::UpdaterPool::execute).
    fn update_where(
        where_col: &str,
        where_val: impl Into<SqlValue>,
        set_col: &str,
        set_val: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// `UPDATE … SET set_col = set_val` on every row.
    ///
    /// # Errors
    /// As [`UpdaterPool::execute`](crate::sql::UpdaterPool::execute).
    fn update_all(
        set_col: &str,
        set_val: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// `DELETE … WHERE where_col = where_val`; returns the rows deleted.
    /// `where_col` takes a lookup, such as `views__gte`, as a filter does.
    ///
    /// # Errors
    /// As [`delete_pool`](crate::sql::delete_pool).
    fn delete_where(
        where_col: &str,
        where_val: impl Into<SqlValue>,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// Delete every row whose primary key is in `pks`, all or none.
    /// Empty `pks` is a no-op.
    ///
    /// # Errors
    /// As [`delete_pool`](crate::sql::delete_pool).
    fn destroy<V>(
        pks: impl IntoIterator<Item = V>,
        pool: &Pool,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send
    where
        V: Into<SqlValue>;

    /// `DELETE FROM <table>`; returns the rows deleted. Each FK's
    /// `ON DELETE` applies; no per-row signals; one audit entry. For
    /// tests and fixture resets.
    ///
    /// # Errors
    /// As [`truncate`](crate::sql::truncate).
    fn truncate(pool: &Pool) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// [`Self::truncate`], also emptying every table that references
    /// this one, transitively.
    ///
    /// # Errors
    /// As [`truncate_cascade`](crate::sql::truncate_cascade).
    fn truncate_cascade(pool: &Pool) -> impl Future<Output = Result<(), ExecError>> + Send;

    /// Insert this row, or update the row it conflicts with (the first
    /// `unique_together`, else the PK), reading the `Auto` fields back.
    /// Only on models with an `Auto` primary key.
    ///
    /// # Errors
    /// As `insert`.
    fn upsert(&mut self, pool: &Pool) -> impl Future<Output = Result<(), ExecError>> + Send
    where
        Self: __Upsert,
    {
        <Self as __Upsert>::__rustango_upsert(self, pool)
    }

    /// [`Self::upsert`] on any [`SqlExecutor`]. An audited model refuses it.
    ///
    /// # Errors
    /// As [`Self::upsert`].
    fn upsert_on<'c, E: SqlExecutor<'c>>(
        &mut self,
        executor: E,
    ) -> impl Future<Output = Result<(), ExecError>> + Send
    where
        Self: __Upsert,
    {
        <Self as __Upsert>::__rustango_upsert_on(self, executor)
    }

    /// Insert this row, or skip it on a unique-constraint conflict:
    /// `Ok(true)` when written. A skipped row keeps its `Auto` fields
    /// `Unset`. Not on audited models.
    ///
    /// # Errors
    /// As `insert`.
    fn insert_or_ignore(
        &mut self,
        pool: &Pool,
    ) -> impl Future<Output = Result<bool, ExecError>> + Send
    where
        Self: __InsertOrIgnore,
    {
        <Self as __InsertOrIgnore>::__rustango_insert_or_ignore(self, pool)
    }
}

/// Shortcuts on `#[rustango(soft_delete)]` models.
pub trait SoftDeleteShortcuts: PkShortcuts {
    /// Stamp this row's `soft_delete` column with now; `self` takes it.
    ///
    /// # Errors
    /// As [`UpdaterPool::execute`](crate::sql::UpdaterPool::execute).
    fn soft_delete(&mut self, pool: &Pool) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// [`Self::soft_delete`] on any [`SqlExecutor`]. An audited model refuses it.
    ///
    /// # Errors
    /// As [`Self::soft_delete`].
    fn soft_delete_on<'c, E: SqlExecutor<'c>>(
        &mut self,
        executor: E,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// Clear this row's `soft_delete` column.
    ///
    /// # Errors
    /// As [`Self::soft_delete`].
    fn restore(&mut self, pool: &Pool) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// [`Self::restore`] on any [`SqlExecutor`]. An audited model refuses it.
    ///
    /// # Errors
    /// As [`Self::restore`].
    fn restore_on<'c, E: SqlExecutor<'c>>(
        &mut self,
        executor: E,
    ) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// Delete this row for good, as `delete` does.
    ///
    /// # Errors
    /// As `delete`.
    fn force_delete(&self, pool: &Pool) -> impl Future<Output = Result<u64, ExecError>> + Send;

    /// `true` when this row is soft-deleted.
    fn trashed(&self) -> bool;

    /// Every row not soft-deleted.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn active(pool: &Pool) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().active().fetch(pool)
    }

    /// Every soft-deleted row.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn only_trashed(pool: &Pool) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().only_trashed().fetch(pool)
    }

    /// Every row, soft-deleted or not.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`](crate::sql::FetcherPool::fetch).
    fn with_trashed(pool: &Pool) -> impl Future<Output = Result<Vec<Self>, ExecError>> + Send {
        QuerySet::<Self>::default().with_trashed().fetch(pool)
    }
}
