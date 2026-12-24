//! `get_or_create` / `update_or_create` helpers.
//!
//! Extracted from `executor/mod.rs` as part of #116 step 2. Both
//! helpers go through `FetcherPool::fetch` then either return
//! the existing row or invoke the caller's `create_fn` / `update_fn`
//! closure.

use super::{
    atomic, select_rows_tx_with_related, select_rows_with_related_on, DecodeModel, ExecError,
    FetcherPool, PoolTx, SqlExecutor,
};
use crate::core::{Model, SelectQuery};
use crate::sql::Pool;

/// v0.45 — `get_or_create`. Runs the queryset; if it
/// matches exactly one row return `(row, false)`; if it matches none
/// invoke `create_fn` to materialize a new instance + insert it and
/// return `(created, true)`. Matching multiple rows is a
/// programming error and returns
/// [`ExecError::MultipleRowsReturned`].
///
/// Not atomic: another writer can insert between the SELECT and the
/// INSERT. When `create_fn` fails on a UNIQUE or primary-key violation,
/// the query runs again and the row it now finds is returned, so a
/// UNIQUE constraint over the filtered columns makes concurrent callers safe.
/// Inside an [`atomic`](super::atomic) block on `pool`, the reads join the
/// block and `create_fn` runs in a savepoint: its writes roll back when it
/// fails and the block stays usable. Do not hold the block's guard across it.
/// In a PG repeatable-read block a lost race returns the unique violation,
/// and in a serializable one a serialization failure (40001): no read sees
/// the winner's row there.
///
/// The closure receives an **owned** `Pool` (cheap to clone — it's
/// an `Arc` internally). That sidesteps Rust's async-closure
/// lifetime inference: borrowed `&Pool` inside a future returned
/// from a closure trips the compiler's `'1 must outlive '2` rule.
///
/// # Example
///
/// ```ignore
/// let (post, created) = rustango::sql::get_or_create(
///     Post::objects().filter("slug", "hello"),
///     |pool| async move {
///         let mut p = Post {
///             id: Auto::Unset,
///             slug: "hello".into(),
///             title: "Hello".into(),
///         };
///         p.insert(&pool).await?;
///         Ok(p)
///     },
///     &pool,
/// ).await?;
/// ```
///
/// # Errors
/// - [`ExecError::MultipleRowsReturned`] when the filter matches >1 row.
/// - [`ExecError::SoftDeleted`] when no live row matches but a soft-deleted
///   one does; restore it or pass `qs.with_trashed()`.
/// - Whatever the `create_fn` closure returns when matching no rows.
/// - Whatever [`FetcherPool::fetch`] returns.
pub async fn get_or_create<T, F, Fut>(
    qs: crate::query::QuerySet<T>,
    create_fn: F,
    pool: &Pool,
) -> Result<(T, bool), ExecError>
where
    T: Model + DecodeModel,
    F: FnOnce(Pool) -> Fut,
    Fut: std::future::Future<Output = Result<T, ExecError>>,
{
    get_or_create_as("get_or_create", qs, create_fn, pool).await
}

/// [`get_or_create`] whose errors name `op`, for sugar built on it.
#[doc(hidden)]
pub async fn get_or_create_as<T, F, Fut>(
    op: &'static str,
    qs: crate::query::QuerySet<T>,
    create_fn: F,
    pool: &Pool,
) -> Result<(T, bool), ExecError>
where
    T: Model + DecodeModel,
    F: FnOnce(Pool) -> Fut,
    Fut: std::future::Future<Output = Result<T, ExecError>>,
{
    match fetch_at_most_one(qs.clone(), op, pool).await? {
        Some(row) => Ok((row, false)),
        None => {
            refuse_trashed(trashed_twin(&qs), op, pool, None).await?;
            match create(create_fn, pool).await {
                Ok(row) => Ok((row, true)),
                Err(e) => Ok((lost_race(qs, e, op, pool, true).await?, false)),
            }
        }
    }
}

/// [`get_or_create`] inside an open transaction: the read and `create_fn`
/// both run on `tx`. `create_fn` runs in a savepoint: when it loses an
/// insert race (a unique violation) it is rolled back and the winner's row
/// read instead, so `tx` stays usable. A PG repeatable-read transaction
/// returns the unique violation instead, a serializable one a
/// serialization failure (40001).
///
/// ```ignore
/// let (post, created) = rustango::sql::get_or_create_tx(
///     Post::objects().filter("slug", "hello"),
///     |tx| Box::pin(async move {
///         rustango::sql::insert_tx(&query, tx).await?;
///         Ok(post)
///     }),
///     &mut tx,
/// ).await?;
/// ```
///
/// # Errors
/// As [`get_or_create`].
pub async fn get_or_create_tx<'t, T, F>(
    qs: crate::query::QuerySet<T>,
    create_fn: F,
    tx: &mut PoolTx<'t>,
) -> Result<(T, bool), ExecError>
where
    T: Model + DecodeModel,
    F: for<'a> FnOnce(
        &'a mut PoolTx<'t>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, ExecError>> + Send + 'a>,
    >,
{
    let twin = trashed_twin(&qs);
    let select = qs.compile()?;
    match at_most_one(
        select_rows_tx_with_related(&select, tx).await?,
        "get_or_create",
    )? {
        Some(row) => Ok((row, false)),
        None => {
            refuse_trashed(twin.clone(), "get_or_create", &mut *tx, None).await?;
            create_or_winner_tx(select, twin, create_fn, tx, "get_or_create", true).await
        }
    }
}

/// [`update_or_create`] inside an open transaction: the read, `update_fn`
/// and `create_fn` all run on `tx`. A lost insert race updates the winner's
/// row, as in [`get_or_create_tx`], with the same PG repeatable-read and
/// serializable errors.
///
/// # Errors
/// As [`update_or_create`].
pub async fn update_or_create_tx<'t, T, UF, CF>(
    qs: crate::query::QuerySet<T>,
    update_fn: UF,
    create_fn: CF,
    tx: &mut PoolTx<'t>,
) -> Result<(T, bool), ExecError>
where
    T: Model + DecodeModel,
    UF: for<'a> FnOnce(
        &'a mut PoolTx<'t>,
        T,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, ExecError>> + Send + 'a>,
    >,
    CF: for<'a> FnOnce(
        &'a mut PoolTx<'t>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, ExecError>> + Send + 'a>,
    >,
{
    let twin = trashed_twin(&qs);
    let select = qs.compile()?;
    let found = select_rows_tx_with_related(&select, tx).await?;
    let existing = match at_most_one(found, "update_or_create")? {
        Some(row) => row,
        None => {
            refuse_trashed(twin.clone(), "update_or_create", &mut *tx, None).await?;
            match create_or_winner_tx(select, twin, create_fn, tx, "update_or_create", false)
                .await?
            {
                (row, true) => return Ok((row, true)),
                (row, false) => row,
            }
        }
    };
    Ok((update_fn(tx, existing).await?, false))
}

/// A savepoint of one transaction: one step of it can fail alone.
pub(crate) struct Savepoint(String);

impl Savepoint {
    pub(crate) async fn open(tx: &mut PoolTx<'_>) -> Result<Self, ExecError> {
        // Its own name: a nested call on the same transaction must not replace it (MySQL).
        let point = tx.next_savepoint("rustango_create");
        tx.execute_unprepared(&format!("SAVEPOINT {point}")).await?;
        Ok(Self(point))
    }

    pub(crate) async fn keep(self, tx: &mut PoolTx<'_>) -> Result<(), ExecError> {
        let done = format!("RELEASE SAVEPOINT {}", self.0);
        Ok(tx.execute_unprepared(&done).await?)
    }

    pub(crate) async fn undo(self, tx: &mut PoolTx<'_>) -> Result<(), ExecError> {
        let undo = format!("ROLLBACK TO SAVEPOINT {0}; RELEASE SAVEPOINT {0}", self.0);
        Ok(tx.execute_unprepared(&undo).await?)
    }
}

/// `create_fn` in a savepoint of `tx`; on a unique violation, the row a
/// concurrent writer inserted first, with `(row, created)`.
async fn create_or_winner_tx<'t, T, F>(
    select: SelectQuery,
    twin: Option<crate::query::QuerySet<T>>,
    create_fn: F,
    tx: &mut PoolTx<'t>,
    op: &'static str,
    share: bool,
) -> Result<(T, bool), ExecError>
where
    T: Model + DecodeModel,
    F: for<'a> FnOnce(
        &'a mut PoolTx<'t>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, ExecError>> + Send + 'a>,
    >,
{
    let point = Savepoint::open(tx).await?;
    let err = match create_fn(tx).await {
        Ok(row) => {
            point.keep(tx).await?;
            return Ok((row, true));
        }
        Err(e) => e,
    };
    // A deadlock or lost connection may have ended the whole transaction:
    // `create_fn`'s error says why, not the failed rollback.
    if point.undo(tx).await.is_err() || !err.is_unique_violation() {
        return Err(err);
    }
    let select = winner_read(select, tx.dialect(), share);
    match at_most_one(select_rows_tx_with_related(&select, tx).await?, op)? {
        Some(row) => Ok((row, false)),
        None => {
            refuse_trashed(twin, op, tx, Some(share)).await?;
            Err(err)
        }
    }
}

/// The re-read after a lost race: MySQL's repeatable-read snapshot predates
/// the winner's row, so it reads with a lock (`share`, else for update). A
/// lock the caller set is kept.
fn winner_read(mut select: SelectQuery, dialect: &dyn super::Dialect, share: bool) -> SelectQuery {
    if dialect.kind() == crate::sql::DialectKind::Mysql && select.lock_mode.is_none() {
        let mut lock = crate::core::LockMode::default();
        lock.share = share;
        lock.of = vec![select.model.table];
        lock.silent_on_sqlite = true;
        select.lock_mode = Some(lock);
    }
    select
}

/// Run `create_fn`, in a savepoint of the `atomic` block on `pool` if
/// any, so a unique violation leaves the block usable for the retry.
async fn create<T, F, Fut>(create_fn: F, pool: &Pool) -> Result<T, ExecError>
where
    F: FnOnce(Pool) -> Fut,
    Fut: std::future::Future<Output = Result<T, ExecError>>,
{
    atomic::caught(pool, create_fn(pool.clone())).await
}

/// The soft-deleted rows `qs` hides, `None` when it hides none.
fn trashed_twin<T: Model>(qs: &crate::query::QuerySet<T>) -> Option<crate::query::QuerySet<T>> {
    qs.hides_trashed().then(|| qs.clone().only_trashed())
}

/// After a miss: [`ExecError::SoftDeleted`] when a hidden soft-deleted row
/// matches (`twin`), which a create would duplicate or overwrite. After a
/// lost race, `relock` reads it as [`winner_read`] does: a twin inserted
/// concurrently is newer than a MySQL snapshot.
async fn refuse_trashed<'c, T, E>(
    twin: Option<crate::query::QuerySet<T>>,
    op: &'static str,
    executor: E,
    relock: Option<bool>,
) -> Result<(), ExecError>
where
    T: Model + DecodeModel,
    E: SqlExecutor<'c>,
{
    let Some(mut select) = twin.map(|q| q.compile_unless_none()).transpose()?.flatten() else {
        return Ok(());
    };
    select.cap_one_row();
    if let Some(share) = relock {
        select = winner_read(select, executor.dialect(), share);
    }
    let found: Vec<T> = select_rows_with_related_on(executor, &select).await?;
    if !found.is_empty() {
        return Err(ExecError::SoftDeleted {
            op,
            table: T::SCHEMA.table,
        });
    }
    Ok(())
}

/// The one row `qs` matches, if any.
async fn fetch_at_most_one<T>(
    qs: crate::query::QuerySet<T>,
    op: &'static str,
    pool: &Pool,
) -> Result<Option<T>, ExecError>
where
    T: Model + DecodeModel,
{
    at_most_one(qs.fetch(pool).await?, op)
}

/// The only row of `rows`, if any; more than one is an error.
fn at_most_one<T: Model>(mut rows: Vec<T>, op: &'static str) -> Result<Option<T>, ExecError> {
    match rows.len() {
        0 => Ok(None),
        1 => Ok(Some(rows.remove(0))),
        n => Err(ExecError::MultipleRowsReturned {
            op,
            table: T::SCHEMA.table,
            count: n,
        }),
    }
}

/// After `create_fn` failed with `err`: the row a concurrent writer
/// inserted first when `err` is a unique violation, else `err`.
async fn lost_race<T>(
    qs: crate::query::QuerySet<T>,
    err: ExecError,
    op: &'static str,
    pool: &Pool,
    share: bool,
) -> Result<T, ExecError>
where
    T: Model + DecodeModel,
{
    if !err.is_unique_violation() {
        return Err(err);
    }
    // Only a block's re-read joins a snapshot. `update_or_create` takes the
    // update lock at once, so two losers cannot deadlock upgrading.
    let twin = trashed_twin(&qs);
    let mut select = qs.compile()?;
    let relock = atomic::in_block(pool).then_some(share);
    if relock.is_some() {
        select = winner_read(select, pool.dialect(), share);
    }
    match at_most_one(select_rows_with_related_on(pool, &select).await?, op)? {
        Some(row) => Ok(row),
        None => {
            refuse_trashed(twin, op, pool, relock).await?;
            Err(err)
        }
    }
}

/// v0.45 — `update_or_create`. Runs the queryset; if
/// it matches exactly one row, invoke `update_fn` to mutate it +
/// save the changes and return `(updated, false)`; if it matches
/// none, invoke `create_fn` and return `(created, true)`. Matching
/// multiple rows returns [`ExecError::MultipleRowsReturned`].
///
/// Not atomic, as [`get_or_create`]: a create that loses to a concurrent
/// insert on a UNIQUE constraint updates the winner's row instead.
///
/// Both closures receive an **owned** `Pool` for the same
/// async-lifetime reason as [`get_or_create`].
///
/// # Example
///
/// ```ignore
/// let (post, created) = rustango::sql::update_or_create(
///     Post::objects().filter("slug", "hello"),
///     |pool, mut existing| async move {
///         existing.title = "New title".into();
///         existing.save(&pool).await?;
///         Ok(existing)
///     },
///     |pool| async move {
///         let mut p = Post { /* defaults */ };
///         p.insert(&pool).await?;
///         Ok(p)
///     },
///     &pool,
/// ).await?;
/// ```
///
/// # Errors
/// As [`get_or_create`].
pub async fn update_or_create<T, UF, UFut, CF, CFut>(
    qs: crate::query::QuerySet<T>,
    update_fn: UF,
    create_fn: CF,
    pool: &Pool,
) -> Result<(T, bool), ExecError>
where
    T: Model + DecodeModel,
    UF: FnOnce(Pool, T) -> UFut,
    UFut: std::future::Future<Output = Result<T, ExecError>>,
    CF: FnOnce(Pool) -> CFut,
    CFut: std::future::Future<Output = Result<T, ExecError>>,
{
    let existing = match fetch_at_most_one(qs.clone(), "update_or_create", pool).await? {
        Some(row) => row,
        None => {
            refuse_trashed(trashed_twin(&qs), "update_or_create", pool, None).await?;
            match create(create_fn, pool).await {
                Ok(row) => return Ok((row, true)),
                Err(e) => lost_race(qs, e, "update_or_create", pool, false).await?,
            }
        }
    };
    Ok((update_fn(pool.clone(), existing).await?, false))
}

impl<T> crate::query::QuerySet<T>
where
    T: Model + DecodeModel,
{
    /// Chainable form of [`get_or_create`]. Sugar for
    /// `get_or_create(self, create_fn, pool)` so call sites read as
    /// `Post::objects().filter(...).get_or_create(|pool| ..., &pool)`.
    ///
    /// Returns `(row, created)` where `created` is `true` when the
    /// closure was invoked.
    ///
    /// # Errors
    /// As [`get_or_create`].
    pub async fn get_or_create<F, Fut>(
        self,
        create_fn: F,
        pool: &Pool,
    ) -> Result<(T, bool), ExecError>
    where
        F: FnOnce(Pool) -> Fut,
        Fut: std::future::Future<Output = Result<T, ExecError>>,
    {
        get_or_create(self, create_fn, pool).await
    }

    /// Eloquent `Model::firstOrCreate($attributes, $values)` alias
    /// for [`Self::get_or_create`]. Identical semantics; the
    /// separate name keeps Laravel muscle-memory call sites
    /// readable.
    ///
    /// # Errors
    /// As [`Self::get_or_create`].
    pub async fn first_or_create<F, Fut>(
        self,
        create_fn: F,
        pool: &Pool,
    ) -> Result<(T, bool), ExecError>
    where
        F: FnOnce(Pool) -> Fut,
        Fut: std::future::Future<Output = Result<T, ExecError>>,
    {
        self.get_or_create(create_fn, pool).await
    }

    /// Chainable form of [`update_or_create`]. Sugar for
    /// `update_or_create(self, update_fn, create_fn, pool)`.
    ///
    /// Returns `(row, created)` where `created` is `true` when the
    /// `create_fn` closure was invoked (i.e. no row matched the
    /// queryset).
    ///
    /// # Errors
    /// As [`update_or_create`].
    pub async fn update_or_create<UF, UFut, CF, CFut>(
        self,
        update_fn: UF,
        create_fn: CF,
        pool: &Pool,
    ) -> Result<(T, bool), ExecError>
    where
        UF: FnOnce(Pool, T) -> UFut,
        UFut: std::future::Future<Output = Result<T, ExecError>>,
        CF: FnOnce(Pool) -> CFut,
        CFut: std::future::Future<Output = Result<T, ExecError>>,
    {
        update_or_create(self, update_fn, create_fn, pool).await
    }
}
