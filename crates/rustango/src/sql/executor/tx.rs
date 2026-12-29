//! `PoolTx` + `transaction_pool` user-facing helper.
//!
//! The per-backend `*_tx` operations (`insert_tx`, `update_tx`, …) and
//! `atomic()` consume `PoolTx`.

use super::{Dialect, ExecError};
use crate::sql::{Pool, PoolId};

// ====================================================================
// `transaction_pool` — user-facing bi-dialect transaction helper
// ====================================================================
//
// Wraps a closure in a per-backend `BEGIN`/`COMMIT`/`ROLLBACK`. Same
// shape as the existing PgPool [`transaction`] helper, but the
// closure receives a `PoolTx` whose `TxConn` the caller pattern-matches
// to get a typed connection. sqlx's `Transaction<DB>` is generic over
// backend, so we can't hand callers a single "any-DB" transaction
// handle without erasing the bind types — exposing the per-arm enum
// keeps users in control of which backend they're talking to and
// avoids surprise driver mismatches.

/// A transaction handle borrowed from one of [`Pool`]'s backend arms.
/// Yielded by [`transaction_pool`] so callers run their queries against
/// the right driver-typed connection, reached through [`Self::conn`].
///
/// It remembers the pool it was opened on, so audit rows written in it
/// keep a tenant-bound source on that tenant's pool.
pub struct PoolTx<'a> {
    pub(crate) conn: TxConn<'a>,
    pool: PoolId,
    /// The schema names its opener gave; `None` takes the pool's.
    names: Option<crate::sql::SchemaNames>,
    /// Savepoints [`Self::next_savepoint`] has named so far.
    savepoints: usize,
    /// The temp tables of the connection it was opened on.
    pub(crate) temps: crate::sql::temp::Held,
}

/// A driver connection a [`PoolTx`] can begin on.
pub(crate) trait BeginTx {
    fn begin_tx(&mut self) -> futures_util::future::BoxFuture<'_, Result<TxConn<'_>, sqlx::Error>>;

    /// [`Self::begin_tx`] that takes SQLite's write lock at once: a deferred
    /// transaction that reads first fails on a busy database, it does not wait.
    fn begin_write_tx(
        &mut self,
    ) -> futures_util::future::BoxFuture<'_, Result<TxConn<'_>, sqlx::Error>>;
}

macro_rules! begin_tx {
    ($feature:literal, $conn:ty, $variant:ident, $($write:tt)+) => {
        #[cfg(feature = $feature)]
        impl BeginTx for $conn {
            fn begin_tx(
                &mut self,
            ) -> futures_util::future::BoxFuture<'_, Result<TxConn<'_>, sqlx::Error>> {
                Box::pin(async move { Ok(TxConn::$variant(self.begin().await?)) })
            }

            fn begin_write_tx(
                &mut self,
            ) -> futures_util::future::BoxFuture<'_, Result<TxConn<'_>, sqlx::Error>> {
                Box::pin(async move { Ok(TxConn::$variant(self.$($write)+.await?)) })
            }
        }
    };
}
begin_tx!(
    "postgres",
    crate::sql::DbConn<sqlx::Postgres>,
    Postgres,
    begin()
);
begin_tx!("mysql", crate::sql::DbConn<sqlx::MySql>, Mysql, begin());
begin_tx!(
    "sqlite",
    crate::sql::DbConn<sqlx::Sqlite>,
    Sqlite,
    begin_with("BEGIN IMMEDIATE")
);

/// What [`PoolTx::status`] found on the server.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxStatus {
    Open,
    /// PG: a failed statement aborted it; only a rollback remains.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Failed,
    /// No transaction any more: committed, or rolled back by the server.
    Ended,
}

/// One simple query: outside a transaction SAVEPOINT is 25P01, in a
/// failed one 25P02. Read its outcome with [`pg_status`].
#[cfg(feature = "postgres")]
pub(crate) const PG_TX_PROBE: &str = "SAVEPOINT rustango_probe; RELEASE SAVEPOINT rustango_probe";

/// The transaction state [`PG_TX_PROBE`] found.
#[cfg(feature = "postgres")]
pub(crate) fn pg_status(probe: Result<(), sqlx::Error>) -> TxStatus {
    match probe {
        Ok(()) => TxStatus::Open,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("25P01") => TxStatus::Ended,
        Err(_) => TxStatus::Failed,
    }
}

/// The driver-typed transaction inside a [`PoolTx`].
#[non_exhaustive]
pub enum TxConn<'a> {
    #[cfg(feature = "postgres")]
    Postgres(crate::sql::DbTx<'a, sqlx::Postgres>),
    #[cfg(feature = "mysql")]
    Mysql(crate::sql::DbTx<'a, sqlx::MySql>),
    #[cfg(feature = "sqlite")]
    Sqlite(crate::sql::DbTx<'a, sqlx::Sqlite>),
}

impl<'a> PoolTx<'a> {
    /// `conn` opened on `pool`.
    pub(crate) fn new(conn: TxConn<'a>, pool: PoolId) -> Self {
        Self {
            conn,
            pool,
            names: None,
            savepoints: 0,
            temps: crate::sql::temp::Held::default(),
        }
    }

    /// This transaction, opened on a connection that names its tenant
    /// itself: the pool alone may not (a registry connection on a tenant's
    /// `search_path`).
    #[cfg(feature = "tenancy")]
    pub(crate) fn named(mut self, names: crate::sql::SchemaNames) -> Self {
        self.names = Some(names);
        self
    }

    /// This transaction, opened on a connection holding the temp tables `temps`.
    pub(crate) fn holding(mut self, temps: crate::sql::temp::Held) -> Self {
        self.temps = temps;
        self
    }

    /// A quoted savepoint name no earlier call on this transaction used.
    pub(crate) fn next_savepoint(&mut self, prefix: &str) -> String {
        self.savepoints += 1;
        self.dialect()
            .quote_ident(&format!("{prefix}_{}", self.savepoints))
    }

    /// Begin on `conn`, a connection checked out of `pool`.
    pub(crate) async fn begin_on<C: BeginTx + ?Sized>(
        conn: &'a mut C,
        pool: &PoolId,
    ) -> Result<Self, ExecError> {
        Ok(Self::new(conn.begin_tx().await?, pool.clone()))
    }

    /// [`Self::begin_on`] for writes, see [`BeginTx::begin_write_tx`].
    pub(crate) async fn begin_write_on<C: BeginTx + ?Sized>(
        conn: &'a mut C,
        pool: &PoolId,
    ) -> Result<Self, ExecError> {
        Ok(Self::new(conn.begin_write_tx().await?, pool.clone()))
    }

    /// The driver-typed transaction, to run sqlx queries on.
    pub fn conn(&mut self) -> &mut TxConn<'a> {
        &mut self.conn
    }

    /// The pool this transaction was opened on.
    pub(crate) fn pool_id(&self) -> &PoolId {
        &self.pool
    }

    /// The physical names for `schema = "…"` on this transaction: its
    /// opener's, else its pool's.
    pub(crate) fn schema_names(&self) -> crate::sql::SchemaNames {
        match &self.names {
            Some(n) => n.clone(),
            None => crate::sql::schema_alias::for_pool(self.pool.pool()),
        }
    }

    /// The tenant's own database or schema: its opener's names, else its
    /// pool's tag.
    pub(crate) fn own_name(&self) -> Option<String> {
        self.names
            .as_ref()
            .and_then(|n| n.tenant().map(str::to_owned))
            .or_else(|| crate::sql::schema_alias::tagged_tenant(self.pool.pool()))
    }

    /// Compile with this transaction's schema names.
    pub(crate) fn render<R>(&self, f: impl FnOnce(&'static dyn Dialect) -> R) -> R {
        let d = self.dialect();
        if !crate::sql::schema_alias::names_matter() {
            return f(d);
        }
        crate::sql::schema_alias::render_in(Some(self.schema_names()), || f(d))
    }

    /// Commit this transaction. Consumes the wrapper.
    ///
    /// # Errors
    /// The driver error from the underlying `COMMIT`.
    pub async fn commit(self) -> Result<(), ExecError> {
        Ok(match self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(tx) => tx.commit().await,
            #[cfg(feature = "mysql")]
            TxConn::Mysql(tx) => tx.commit().await,
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(tx) => tx.commit().await,
        }?)
    }

    /// Roll back this transaction. Consumes the wrapper. Best-effort —
    /// drop semantics auto-roll-back too if the caller forgets to
    /// invoke this explicitly.
    ///
    /// # Errors
    /// The driver error from the underlying `ROLLBACK`.
    pub async fn rollback(self) -> Result<(), ExecError> {
        Ok(match self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(tx) => tx.rollback().await,
            #[cfg(feature = "mysql")]
            TxConn::Mysql(tx) => tx.rollback().await,
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(tx) => tx.rollback().await,
        }?)
    }

    /// Run a bind-free statement unprepared. MySQL refuses `SAVEPOINT`
    /// as a prepared statement (error 1295).
    pub(crate) async fn execute_unprepared(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        use sqlx::Executor as _;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(tx) => (&mut **tx)
                .execute(crate::sql::audited::raw_sql(sql.to_owned()))
                .await
                .map(drop),
            #[cfg(feature = "mysql")]
            TxConn::Mysql(tx) => (&mut **tx)
                .execute(crate::sql::audited::raw_sql(sql.to_owned()))
                .await
                .map(drop),
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(tx) => (&mut **tx)
                .execute(crate::sql::audited::raw_sql(sql.to_owned()))
                .await
                .map(drop),
        }
    }

    /// Whether the server still holds this transaction open: PG fails it
    /// after a failed statement (its COMMIT would silently roll back); a raw
    /// `COMMIT`, a MySQL implicit DDL commit or a deadlock ends it, and later
    /// statements autocommit. One round trip on PG and SQLite, two on MySQL.
    pub(crate) async fn status(&mut self) -> TxStatus {
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(_) => pg_status(self.execute_unprepared(PG_TX_PROBE).await),
            #[cfg(feature = "mysql")]
            TxConn::Mysql(tx) => {
                // sqlx checks the server's in-transaction flag after its
                // SAVEPOINT; MySQL has no `@@in_transaction` to read.
                use sqlx::Connection as _;
                let open = match (**tx).begin().await {
                    Ok(probe) => probe.commit().await.is_ok(),
                    Err(_) => false,
                };
                if open {
                    TxStatus::Open
                } else {
                    TxStatus::Ended
                }
            }
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(_) => {
                // BEGIN fails inside a transaction. Outside one it opens a new
                // one, which the block's rollback then ends.
                match self.execute_unprepared("BEGIN").await {
                    Ok(()) => TxStatus::Ended,
                    Err(_) => TxStatus::Open,
                }
            }
        }
    }

    /// Call `f` whenever SQLite rolls this connection's transaction back
    /// (not on `ROLLBACK TO`). A no-op on other backends.
    pub(crate) async fn on_sqlite_rollback(
        &mut self,
        f: impl FnMut() + Send + 'static,
    ) -> Result<(), sqlx::Error> {
        match &mut self.conn {
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(tx) => {
                sqlite_hooks::on_rollback(&mut (**tx).lock_handle().await?, Box::new(f));
                Ok(())
            }
            #[allow(unreachable_patterns)]
            _ => {
                drop(f);
                Ok(())
            }
        }
    }

    /// Remove the hook [`Self::on_sqlite_rollback`] set.
    pub(crate) async fn clear_sqlite_rollback(&mut self) {
        #[cfg(feature = "sqlite")]
        #[allow(irrefutable_let_patterns)]
        if let TxConn::Sqlite(tx) = &mut self.conn {
            if let Ok(mut h) = (**tx).lock_handle().await {
                sqlite_hooks::clear(&mut h);
            }
        }
    }

    /// Interrupt SQLite's statements from `end` on, until `over`: the rollback
    /// hook sets it, so the next user of a dropped connection is not stopped.
    #[cfg(feature = "_dynmodels")]
    pub(crate) async fn interrupt_sqlite_at(
        &mut self,
        end: std::time::Instant,
        over: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), sqlx::Error> {
        #[cfg(feature = "sqlite")]
        #[allow(irrefutable_let_patterns)]
        if let TxConn::Sqlite(tx) = &mut self.conn {
            let go_on = move || {
                over.load(std::sync::atomic::Ordering::SeqCst) || std::time::Instant::now() < end
            };
            // Often enough for rows with a long text.
            sqlite_hooks::on_progress(&mut (**tx).lock_handle().await?, Box::new(go_on));
        }
        #[cfg(not(feature = "sqlite"))]
        let _ = (end, over);
        Ok(())
    }

    /// Return the dialect for this transaction's backend — same
    /// dispatch as [`crate::sql::Pool::dialect`] but sourced from the
    /// `PoolTx` variant rather than the pool. Used internally by the
    /// `_tx` executor helpers to compile SQL against the right backend.
    #[must_use]
    pub fn dialect(&self) -> &'static dyn Dialect {
        match &self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(_) => crate::sql::postgres::DIALECT,
            #[cfg(feature = "mysql")]
            TxConn::Mysql(_) => crate::sql::mysql::DIALECT,
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(_) => crate::sql::sqlite::DIALECT,
        }
    }
}

/// Open a transaction against either backend. Bi-dialect counterpart
/// of `pool.begin().await?`. Caller owns the returned [`PoolTx`] and
/// must call `.commit().await?` (or `.rollback().await?`) before
/// dropping; otherwise sqlx auto-rolls-back on drop.
///
/// Most user code wants the macro-generated `delete_pool` /
/// `save_pool` / `insert_pool` instead — those already wrap each
/// per-row write in a transaction. `transaction_pool` is for
/// cross-row / cross-table atomicity:
///
/// ```ignore
/// let mut tx = rustango::sql::transaction_pool(&pool).await?;
/// match tx.conn() {
///     #[cfg(feature = "postgres")]
///     rustango::sql::TxConn::Postgres(t) => {
///         sqlx::query("UPDATE accounts SET balance = balance - $1 WHERE id = $2")
///             .bind(amount).bind(from).execute(&mut **t).await?;
///     }
///     #[cfg(feature = "mysql")]
///     rustango::sql::TxConn::Mysql(t) => {
///         sqlx::query("UPDATE accounts SET balance = balance - ? WHERE id = ?")
///             .bind(amount).bind(from).execute(&mut **t).await?;
///     }
///     _ => unreachable!(),
/// }
/// tx.commit().await?;
/// ```
///
/// The match-on-variant ceremony stays explicit because sqlx's
/// `Transaction<DB>` is generic over backend — there's no
/// driver-erased connection type to hand callers without losing
/// bind-side type checking. A future batch may add a `tx_pool!`
/// macro to abstract the match for the common per-backend-mirror
/// pattern.
///
/// Inside an [`atomic`](super::atomic()) block on `pool` it is refused: the
/// second transaction would not see the block's rows and would wait for a
/// connection the block holds. Use a nested `atomic`, or
/// [`own_transaction`] for work that must commit on its own.
///
/// # Errors
/// Driver errors from `BEGIN`; [`ExecError::InAtomic`] inside a block on `pool`.
pub async fn transaction_pool(pool: &Pool) -> Result<PoolTx<'static>, ExecError> {
    refuse_second(pool, "transaction_pool")?;
    begin(pool, false).await
}

/// [`transaction_pool`] that takes SQLite's write lock at `BEGIN`. Use it
/// for read-then-write work such as `select_for_update`: on SQLite a
/// deferred one fails its first write with `SQLITE_BUSY` when another
/// transaction wrote since its read. Refused inside a block on `pool`, as
/// [`transaction_pool`] is.
///
/// # Errors
/// Driver errors from `BEGIN`; [`ExecError::InAtomic`] inside a block on `pool`.
pub async fn write_transaction(pool: &Pool) -> Result<PoolTx<'static>, ExecError> {
    refuse_second(pool, "write_transaction")?;
    begin(pool, true).await
}

/// [`write_transaction`] that commits on its own even inside an
/// [`atomic`](super::atomic()) block on `pool`: a registry change or an
/// audit row that must survive the caller's rollback. It takes a second
/// connection: on a pool the block holds fully it waits up to the pool's
/// acquire timeout (5 s by default), then fails.
///
/// PostgreSQL and MySQL only inside a block. SQLite has one writer, and an
/// `atomic` block holds it from `BEGIN`, so there it is refused. A block
/// begun `deferred` (such as a request block) takes the lock at its first
/// write; after that this waits SQLite's busy timeout, then fails.
///
/// # Errors
/// Driver errors from `BEGIN`; [`ExecError::InAtomic`] on SQLite inside a
/// block on `pool` that holds the write lock.
pub async fn own_transaction(pool: &Pool) -> Result<PoolTx<'static>, ExecError> {
    refuse_second_writer(pool)?;
    begin(pool, true).await
}

/// [`own_transaction`] at READ COMMITTED, for work that locks rows which may
/// not exist yet: MySQL's default level locks the gap instead, and two such
/// transactions deadlock on their inserts.
///
/// # Errors
/// As [`own_transaction`].
#[cfg(feature = "tenancy")]
pub(crate) async fn own_claim_transaction(pool: &Pool) -> Result<PoolTx<'static>, ExecError> {
    refuse_second_writer(pool)?;
    super::atomic::begin_read_committed(pool).await
}

fn refuse_second_writer(pool: &Pool) -> Result<(), ExecError> {
    if super::atomic::holds_sqlite_write_lock(pool) {
        return Err(ExecError::InAtomic {
            op: "own_transaction",
            reason: "SQLite has one writer and this atomic block on the same database \
                     holds it; commit after the block",
        });
    }
    Ok(())
}

fn refuse_second(pool: &Pool, op: &'static str) -> Result<(), ExecError> {
    super::atomic::refuse_in_block(
        pool,
        op,
        "use a nested atomic() on the same pool, or own_transaction() to commit on its own",
    )
}

/// `BEGIN` on a connection of its own; `immediate` takes SQLite's write lock.
#[cfg_attr(not(feature = "sqlite"), allow(unused_variables))]
pub(crate) async fn begin(pool: &Pool, immediate: bool) -> Result<PoolTx<'static>, ExecError> {
    super::refuse_in_migration_step()?;
    let conn = match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => TxConn::Postgres(pg.begin().await?),
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => TxConn::Mysql(my.begin().await?),
        // Take the write lock up front: a deferred tx that reads first
        // fails at once on a busy WAL database instead of waiting.
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) if immediate => TxConn::Sqlite(sq.begin_with("BEGIN IMMEDIATE").await?),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => TxConn::Sqlite(sq.begin().await?),
    };
    crate::sql::query_counter::bump_begin();
    Ok(PoolTx::new(conn, PoolId::of(pool)))
}

/// The calls into SQLite's C library, as plain functions: called from a
/// generic one, they would be compiled again in each crate that uses it.
#[cfg(feature = "sqlite")]
mod sqlite_hooks {
    use sqlx::sqlite::LockedSqliteHandle;

    #[inline(never)]
    pub(super) fn on_rollback(h: &mut LockedSqliteHandle<'_>, f: Box<dyn FnMut() + Send>) {
        h.set_rollback_hook(f);
    }

    #[cfg(feature = "_dynmodels")]
    #[inline(never)]
    pub(super) fn on_progress(h: &mut LockedSqliteHandle<'_>, f: Box<dyn FnMut() -> bool + Send>) {
        h.set_progress_handler(500, f);
    }

    #[inline(never)]
    pub(super) fn clear(h: &mut LockedSqliteHandle<'_>) {
        h.remove_rollback_hook();
        #[cfg(feature = "_dynmodels")]
        h.remove_progress_handler();
    }
}
