//! [`PoolConn`] and [`SqlExecutor`]: run a request's queries on one
//! pooled connection, on any backend.

use futures_util::future::BoxFuture;
use futures_util::stream::{BoxStream, TryStreamExt as _};

use super::atomic::{self, Gate, Stmt};
use super::{Dialect, ExecError, InsertReturningPool, PoolTx, TxConn};
use crate::core::{BulkInsertQuery, InsertQuery};
use crate::sql::temp::{Held, NO_TEMPS};
use crate::sql::{DeletePlan, Pool};

// sqlx 0.9 no longer re-exports `TransactionManager`; `sqlx-core` is pinned
// to sqlx's exact version for it.
use sqlx_core::transaction::TransactionManager as _;

/// sqlx's depth-tracked transaction control on a driver connection.
fn tx_depth<DB: sqlx::Database>(c: &DB::Connection) -> usize {
    DB::TransactionManager::get_transaction_depth(c)
}

async fn tx_begin<DB: sqlx::Database>(c: &mut DB::Connection) -> Result<(), sqlx::Error> {
    DB::TransactionManager::begin(c, None).await
}

async fn tx_commit<DB: sqlx::Database>(c: &mut DB::Connection) -> Result<(), sqlx::Error> {
    DB::TransactionManager::commit(c).await
}

async fn tx_rollback<DB: sqlx::Database>(c: &mut DB::Connection) -> Result<(), sqlx::Error> {
    DB::TransactionManager::rollback(c).await
}

/// [`tx_depth`] or one of the `tx_*` ops on a [`PoolConn`]'s driver
/// connection; an op cancelled part way gets the connection discarded.
macro_rules! held_tx {
    ($conn:expr, depth) => {
        match &$conn.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => tx_depth::<sqlx::Postgres>(c),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => tx_depth::<sqlx::MySql>(c),
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => tx_depth::<sqlx::Sqlite>(c),
        }
    };
    ($conn:expr, $op:ident) => {
        match &mut $conn.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => c.tracked(|c| Box::pin($op::<sqlx::Postgres>(c))).await,
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => c.tracked(|c| Box::pin($op::<sqlx::MySql>(c))).await,
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => c.tracked(|c| Box::pin($op::<sqlx::Sqlite>(c))).await,
        }
    };
}

/// One connection held from a [`Pool`]. Every `_on` query given
/// `&mut conn` runs on it, so a handler pays one checkout, not one per query.
///
/// ```ignore
/// let mut conn = pool.acquire().await?;
/// let posts = Post::objects().fetch_on(&mut conn).await?;
/// let total = Post::objects().count_on(&mut conn).await?;
/// ```
///
/// Session state set on it (`SET …`, MySQL `@vars`, SQLite `PRAGMA`) stays
/// with the connection when it goes back to the pool, so the next borrower
/// gets it: call [`Self::close_on_drop`] after changing any.
///
/// Do not call a `&Pool` method while holding one: that takes a second
/// connection, and `max_connections` such requests deadlock the pool.
///
/// Reach the driver connection through [`Self::conn`]. It remembers its
/// pool, so audit rows in [`Self::begin`] keep a tenant-bound source.
pub struct PoolConn {
    conn: PooledConn,
    pool: crate::sql::PoolId,
    /// Its temp tables: only a [`TempConn`](crate::sql::TempConn)'s has any.
    pub(crate) temps: Held,
}

/// The driver-typed connection inside a [`PoolConn`].
#[non_exhaustive]
pub enum PooledConn {
    #[cfg(feature = "postgres")]
    Postgres(crate::sql::DbConn<sqlx::Postgres>),
    #[cfg(feature = "mysql")]
    Mysql(crate::sql::DbConn<sqlx::MySql>),
    #[cfg(feature = "sqlite")]
    Sqlite(crate::sql::DbConn<sqlx::Sqlite>),
}

impl crate::sql::db_pool::Discard for PoolConn {
    fn discard(&mut self) {
        self.close_on_drop();
    }
}

impl Pool {
    /// Take one connection to run several queries on; see [`PoolConn`].
    ///
    /// # Errors
    /// The driver's acquire error, e.g. a pool timeout.
    pub async fn acquire(&self) -> Result<PoolConn, ExecError> {
        super::refuse_in_migration_step()?;
        let conn = match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => PooledConn::Postgres(p.acquire().await?),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => PooledConn::Mysql(p.acquire().await?),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => PooledConn::Sqlite(p.acquire().await?),
        };
        Ok(PoolConn {
            conn,
            pool: crate::sql::PoolId::of(self),
            temps: Held::default(),
        })
    }
}

impl PoolConn {
    /// The driver-typed connection, to run sqlx queries on.
    pub fn conn(&mut self) -> &mut PooledConn {
        &mut self.conn
    }

    /// The dialect of this connection's backend.
    #[must_use]
    pub fn dialect(&self) -> &'static dyn Dialect {
        match &self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(_) => crate::sql::postgres::DIALECT,
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(_) => crate::sql::mysql::DIALECT,
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(_) => crate::sql::sqlite::DIALECT,
        }
    }

    /// The physical names for `schema = "…"` on this connection: its
    /// pool's.
    pub(crate) fn schema_names(&self) -> crate::sql::SchemaNames {
        crate::sql::schema_alias::for_pool(self.pool.pool())
    }

    /// The tenant's own database or schema: its pool's tag.
    pub(crate) fn own_name(&self) -> Option<String> {
        crate::sql::schema_alias::tagged_tenant(self.pool.pool())
    }

    /// Close the connection on drop instead of returning it to the pool, so
    /// session state set on it cannot reach the next borrower. sqlx never
    /// resets it, and a reset would also undo an `after_connect` setup.
    pub fn close_on_drop(&mut self) {
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => c.close_on_drop(),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => c.close_on_drop(),
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => c.close_on_drop(),
        }
    }

    /// `conn`, checked out of the pool `pool` names.
    #[cfg(all(feature = "tenancy", any(feature = "mysql", feature = "sqlite")))]
    pub(crate) fn from_parts(conn: PooledConn, pool: crate::sql::PoolId) -> Self {
        Self {
            conn,
            pool,
            temps: Held::default(),
        }
    }

    /// The driver connection and its pool.
    #[cfg(all(feature = "tenancy", any(feature = "mysql", feature = "sqlite")))]
    pub(crate) fn into_parts(self) -> (PooledConn, crate::sql::PoolId) {
        (self.conn, self.pool)
    }

    /// The pool this connection was checked out of.
    pub(crate) fn pool_id(&self) -> &crate::sql::PoolId {
        &self.pool
    }

    /// Run a bind-free statement, such as DDL, unprepared.
    pub(crate) async fn execute_unprepared(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        use sqlx::Executor as _;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => (&mut *c)
                .execute(crate::sql::audited::raw_sql(sql.to_owned()))
                .await
                .map(drop),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => (&mut *c)
                .execute(crate::sql::audited::raw_sql(sql.to_owned()))
                .await
                .map(drop),
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => (&mut *c)
                .execute(crate::sql::audited::raw_sql(sql.to_owned()))
                .await
                .map(drop),
        }
    }

    /// Open a transaction that stays open across calls, tracked by the
    /// driver, so a later [`Self::begin`] on this connection is a savepoint.
    /// End it with [`Self::commit_held`] or [`Self::rollback_all`].
    pub(crate) async fn begin_held(&mut self) -> Result<(), sqlx::Error> {
        held_tx!(self, tx_begin)
    }

    /// Commit the transaction [`Self::begin_held`] opened.
    pub(crate) async fn commit_held(&mut self) -> Result<(), sqlx::Error> {
        held_tx!(self, tx_commit)
    }

    /// Roll back every transaction level open on this connection.
    pub(crate) async fn rollback_all(&mut self) -> Result<(), sqlx::Error> {
        while held_tx!(self, depth) > 0 {
            held_tx!(self, tx_rollback)?;
        }
        Ok(())
    }

    /// Whether a failed statement aborted the open PostgreSQL transaction,
    /// so a COMMIT would roll it back silently.
    pub(crate) async fn held_tx_failed(&mut self) -> bool {
        #[cfg(feature = "postgres")]
        if matches!(self.conn, PooledConn::Postgres(_)) {
            let probe = self.execute_unprepared(super::tx::PG_TX_PROBE).await;
            return super::tx::pg_status(probe) != super::tx::TxStatus::Open;
        }
        false
    }

    /// [`Self::begin`] that takes SQLite's write lock at `BEGIN`
    /// (`BEGIN IMMEDIATE`), so a write never fails part way on `SQLITE_BUSY`.
    ///
    /// # Errors
    /// Driver errors from `BEGIN`.
    pub(crate) async fn begin_write(&mut self) -> Result<PoolTx<'_>, ExecError> {
        let temps = self.temps.clone();
        let tx = match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => PoolTx::begin_write_on(c, &self.pool).await?,
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => PoolTx::begin_write_on(c, &self.pool).await?,
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => PoolTx::begin_write_on(c, &self.pool).await?,
        };
        Ok(tx.holding(temps))
    }

    /// Open a transaction on this connection.
    ///
    /// # Errors
    /// Driver errors from `BEGIN`.
    pub async fn begin(&mut self) -> Result<PoolTx<'_>, ExecError> {
        let temps = self.temps.clone();
        let tx = match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => PoolTx::begin_on(c, &self.pool).await?,
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => PoolTx::begin_on(c, &self.pool).await?,
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => PoolTx::begin_on(c, &self.pool).await?,
        };
        Ok(tx.holding(temps))
    }
}

/// One result row, in the backend's own row type.
#[doc(hidden)]
pub enum RowRef<'r> {
    #[cfg(feature = "postgres")]
    Postgres(&'r sqlx::postgres::PgRow),
    #[cfg(feature = "mysql")]
    Mysql(&'r sqlx::mysql::MySqlRow),
    #[cfg(feature = "sqlite")]
    Sqlite(&'r sqlx::sqlite::SqliteRow),
}

impl RowRef<'_> {
    /// The row as a `T`, its columns found by name.
    pub(crate) fn model<T: super::DecodeModel>(&self) -> Result<T, sqlx::Error> {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(r) => <T as sqlx::FromRow<sqlx::postgres::PgRow>>::from_row(r),
            #[cfg(feature = "mysql")]
            Self::Mysql(r) => <T as sqlx::FromRow<sqlx::mysql::MySqlRow>>::from_row(r),
            #[cfg(feature = "sqlite")]
            Self::Sqlite(r) => <T as sqlx::FromRow<sqlx::sqlite::SqliteRow>>::from_row(r),
        }
    }
}

/// Decode each row as it arrives, so raw rows are never all held.
async fn drain<R, U>(
    mut rows: BoxStream<'_, Result<R, sqlx::Error>>,
    mut decode: impl FnMut(&R) -> Result<U, sqlx::Error>,
) -> Result<Vec<U>, ExecError> {
    let mut out = Vec::new();
    while let Some(row) = rows.try_next().await? {
        out.push(decode(&row)?);
    }
    Ok(out)
}

/// Refuses a statement on an `atomic` transaction the server ended.
#[doc(hidden)]
pub struct Guard(Gate);

impl Guard {
    pub(crate) fn check<T>(&self, r: Result<T, ExecError>) -> Result<T, ExecError> {
        self.0.check(r)
    }
}

/// What the `_on` query methods run on: `&mut PoolConn`, `&mut PoolTx`,
/// `&Pool`, or a Postgres executor (`&PgPool`, `&mut DbConn`, `&mut PgConnection`).
/// Sealed.
pub trait SqlExecutor<'c>: sealed::Sealed<'c> + Send + Sized {
    #[doc(hidden)]
    fn dialect(&self) -> &'static dyn Dialect;

    /// The physical names for `schema = "…"`, when this executor knows
    /// its database; `None` takes the task's.
    #[doc(hidden)]
    fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
        None
    }

    /// The tenant's own database or schema, when this executor knows it.
    #[doc(hidden)]
    fn own_name(&self) -> Option<String> {
        None
    }

    /// The address of the pool this executor runs on, when it knows it.
    #[doc(hidden)]
    fn pool_addr(&self) -> Option<usize> {
        None
    }

    /// Compile with this executor's schema names.
    #[doc(hidden)]
    fn render<R>(&self, f: impl FnOnce(&'static dyn Dialect) -> R) -> R {
        let d = self.dialect();
        if !crate::sql::schema_alias::names_matter() {
            return f(d);
        }
        crate::sql::schema_alias::render_in(self.schema_names(), || f(d))
    }

    #[doc(hidden)]
    fn guard(&self) -> Result<Guard, ExecError> {
        Ok(Guard(Gate::OPEN))
    }

    /// Runs one statement, decoding each row with `decode`. Boxed, so
    /// callers hold no per-executor type across an `.await` (that broke
    /// `Send` on `&Pool`).
    #[doc(hidden)]
    fn fetch_rows<'e, 'q: 'e, U, F>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
        decode: F,
    ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
    where
        'c: 'e,
        U: Send + 'e,
        F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e;

    /// Runs one statement and returns the rows it affected.
    #[doc(hidden)]
    fn execute_rows<'e, 'q: 'e>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e;

    /// `page`, then `count` when the page is empty, for a page past the
    /// last row. `None` where the executor cannot run a second statement.
    #[doc(hidden)]
    fn fetch_rows_or_count<'e, U, F>(
        self,
        page: crate::sql::CompiledStatement,
        count: Option<crate::sql::CompiledStatement>,
        decode: F,
    ) -> BoxFuture<'e, Result<(Vec<U>, Option<i64>), ExecError>>
    where
        'c: 'e,
        U: Send + 'e,
        F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
        Self: 'e,
    {
        let _ = count;
        Box::pin(async move {
            let rows = super::run_on(self, &page.sql, page.params, decode).await?;
            Ok((rows, None))
        })
    }

    /// Runs `stmts` all or none; returns the rows they affected. One
    /// statement runs alone; several need a transaction this executor can
    /// open, so a raw sqlx executor refuses them.
    #[doc(hidden)]
    fn run_batches<'e>(
        self,
        mut stmts: Vec<crate::sql::CompiledStatement>,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        let dialect = self.dialect().name();
        Box::pin(async move {
            match stmts.len() {
                0 => Ok(0),
                1 => {
                    let stmt = stmts.remove(0);
                    super::write_on(self, &stmt.sql, stmt.params).await
                }
                _ => Err(ExecError::Sql(
                    crate::sql::SqlError::FeatureNotSupportedInDialect {
                        feature: "a multi-statement write on a raw sqlx executor",
                        dialect,
                    },
                )),
            }
        })
    }

    /// Whether [`Self::run_delete_plan`] can run several statements.
    #[doc(hidden)]
    fn runs_plans(&self) -> bool {
        false
    }

    /// INSERT … RETURNING one row (MySQL: the new auto id) on one connection.
    #[doc(hidden)]
    fn insert_returning<'e>(
        self,
        query: InsertQuery,
    ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
    where
        'c: 'e,
        Self: 'e;

    /// Bulk INSERT in one transaction, returning its `RETURNING` rows.
    #[doc(hidden)]
    fn bulk_insert<'e>(
        self,
        query: BulkInsertQuery,
    ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
    where
        'c: 'e,
        Self: 'e;

    /// Runs `work` in one transaction: this one, a savepoint of the open
    /// `atomic` block, or a new one. A raw sqlx executor refuses.
    #[doc(hidden)]
    fn in_tx<'e, T, X>(self, work: TxWork<T, X>) -> BoxFuture<'e, Result<T, X>>
    where
        'c: 'e,
        Self: 'e,
        T: Send + 'static,
        X: From<ExecError> + Send + 'static,
    {
        let _ = work;
        let dialect = self.dialect().name();
        let refused = crate::sql::SqlError::FeatureNotSupportedInDialect {
            feature: "a multi-statement write on a raw sqlx executor",
            dialect,
        };
        Box::pin(async move { Err(ExecError::Sql(refused).into()) })
    }

    /// Runs a delete plan's statements in one transaction. Only reached
    /// on dialects that split it, so never on a Postgres sqlx executor.
    #[doc(hidden)]
    fn run_delete_plan<'e>(self, plan: DeletePlan) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        self.in_tx(Box::new(move |tx| {
            Box::pin(super::run_delete_plan_tx(tx, plan))
        }))
    }
}

/// What [`SqlExecutor::in_tx`] runs.
#[doc(hidden)]
pub type TxWork<T, X> =
    Box<dyn for<'t, 'p> FnOnce(&'t mut PoolTx<'p>) -> BoxFuture<'t, Result<T, X>> + Send>;

mod sealed {
    pub trait Sealed<'c> {}
    pub trait Reusable {}
}

/// What the multi-statement `_on` forms run on: `&Pool`, `&mut PoolConn`
/// or `&mut PoolTx`, each statement in turn on the same one. Sealed.
pub trait ReusableExecutor: sealed::Reusable + Send {
    /// The executor one statement takes.
    #[doc(hidden)]
    type Exec<'a>: SqlExecutor<'a>
    where
        Self: 'a;

    /// Lend this executor to one statement.
    #[doc(hidden)]
    fn again(&mut self) -> Self::Exec<'_>;

    /// The column names `sql` returns, without running it.
    #[doc(hidden)]
    fn columns<'a>(&'a mut self, sql: &'a str) -> BoxFuture<'a, Result<Vec<String>, ExecError>>;

    /// One raw query and its column names, all on one connection.
    #[doc(hidden)]
    fn raw_rows<'a>(
        &'a mut self,
        sql: &'a str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'a, Result<super::RawRows, ExecError>>
    where
        Self: Sized,
    {
        Box::pin(super::raw_rows::on_one_conn(self, sql, params))
    }
}

impl sealed::Reusable for &Pool {}
impl ReusableExecutor for &Pool {
    type Exec<'a>
        = &'a Pool
    where
        Self: 'a;

    fn again(&mut self) -> &Pool {
        self
    }

    fn columns<'a>(&'a mut self, sql: &'a str) -> BoxFuture<'a, Result<Vec<String>, ExecError>> {
        let pool: &Pool = self;
        Box::pin(async move {
            on_pool!(
                pool,
                Stmt::Plain,
                |tx| { &mut *tx }.columns(sql).await,
                (&mut pool.acquire().await?).columns(sql).await
            )
        })
    }

    /// On the open block's transaction, else on one connection: the names of
    /// an empty result are read where the query ran.
    fn raw_rows<'a>(
        &'a mut self,
        sql: &'a str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'a, Result<super::RawRows, ExecError>> {
        let pool: &Pool = self;
        Box::pin(async move {
            on_pool!(
                pool,
                Stmt::Plain,
                |tx| { &mut *tx }.raw_rows(sql, params).await,
                (&mut pool.acquire().await?).raw_rows(sql, params).await
            )
        })
    }
}

impl sealed::Reusable for &mut PoolConn {}
impl ReusableExecutor for &mut PoolConn {
    type Exec<'a>
        = &'a mut PoolConn
    where
        Self: 'a;

    fn again(&mut self) -> &mut PoolConn {
        self
    }

    fn columns<'a>(&'a mut self, sql: &'a str) -> BoxFuture<'a, Result<Vec<String>, ExecError>> {
        use super::raw_rows::statement_columns;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => Box::pin(statement_columns(c, sql)),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => Box::pin(statement_columns(c, sql)),
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => Box::pin(statement_columns(c, sql)),
        }
    }
}

impl<'t> sealed::Reusable for &mut PoolTx<'t> {}
impl<'t> ReusableExecutor for &mut PoolTx<'t> {
    type Exec<'a>
        = &'a mut PoolTx<'t>
    where
        Self: 'a;

    fn again(&mut self) -> &mut PoolTx<'t> {
        self
    }

    fn columns<'a>(&'a mut self, sql: &'a str) -> BoxFuture<'a, Result<Vec<String>, ExecError>> {
        use super::raw_rows::statement_columns;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(t) => Box::pin(statement_columns(&mut **t, sql)),
            #[cfg(feature = "mysql")]
            TxConn::Mysql(t) => Box::pin(statement_columns(&mut **t, sql)),
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(t) => Box::pin(statement_columns(&mut **t, sql)),
        }
    }
}

#[cfg(feature = "postgres")]
fn pg_rows<'c: 'e, 'e, 'q: 'e, E, U, F>(
    exec: E,
    held: &Held,
    sql: &'q str,
    params: crate::sql::BindParams,
    mut decode: F,
) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    U: Send + 'e,
    F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
{
    let q = match super::bind_pg(crate::sql::audited::query(sql.to_owned()), params, held) {
        Ok(q) => q,
        Err(e) => return Box::pin(std::future::ready(Err(e.into()))),
    };
    Box::pin(drain(exec.fetch(q), move |r| decode(RowRef::Postgres(r))))
}

#[cfg(feature = "mysql")]
fn my_rows<'c: 'e, 'e, 'q: 'e, E, U, F>(
    exec: E,
    held: &Held,
    sql: &'q str,
    params: crate::sql::BindParams,
    mut decode: F,
) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
where
    E: sqlx::Executor<'c, Database = sqlx::MySql>,
    U: Send + 'e,
    F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
{
    let q = match super::bind_my(crate::sql::audited::query(sql.to_owned()), params, held) {
        Ok(q) => q,
        Err(e) => return Box::pin(std::future::ready(Err(e.into()))),
    };
    Box::pin(drain(exec.fetch(q), move |r| decode(RowRef::Mysql(r))))
}

#[cfg(feature = "sqlite")]
fn sq_rows<'c: 'e, 'e, 'q: 'e, E, U, F>(
    exec: E,
    held: &Held,
    sql: &'q str,
    params: crate::sql::BindParams,
    mut decode: F,
) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
    U: Send + 'e,
    F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
{
    let q = match super::bind_sqlite(crate::sql::audited::query(sql.to_owned()), params, held) {
        Ok(q) => q,
        Err(e) => return Box::pin(std::future::ready(Err(e.into()))),
    };
    Box::pin(drain(exec.fetch(q), move |r| decode(RowRef::Sqlite(r))))
}

/// Rows on a pool's connection, `$conn`, checked out once the query is bound.
macro_rules! conn_rows {
    ($conn:expr, $bind:path, $row:ident, $held:expr, $sql:expr, $params:expr, $decode:expr) => {{
        let q = $bind(crate::sql::audited::query($sql.to_owned()), $params, $held)?;
        let mut decode = $decode;
        let rows = $conn.read_rows(q, |r| decode(RowRef::$row(r))).await?;
        Ok(rows)
    }};
}

#[cfg(feature = "postgres")]
fn pg_exec<'c: 'e, 'e, 'q: 'e, E>(
    exec: E,
    held: &Held,
    sql: &'q str,
    params: crate::sql::BindParams,
) -> BoxFuture<'e, Result<u64, ExecError>>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    let q = match super::bind_pg(crate::sql::audited::query(sql.to_owned()), params, held) {
        Ok(q) => q,
        Err(e) => return Box::pin(std::future::ready(Err(e.into()))),
    };
    crate::sql::query_counter::bump();
    let done = exec.execute(q);
    Box::pin(async move { Ok(done.await?.rows_affected()) })
}

#[cfg(feature = "mysql")]
fn my_exec<'c: 'e, 'e, 'q: 'e, E>(
    exec: E,
    held: &Held,
    sql: &'q str,
    params: crate::sql::BindParams,
) -> BoxFuture<'e, Result<u64, ExecError>>
where
    E: sqlx::Executor<'c, Database = sqlx::MySql>,
{
    let q = match super::bind_my(crate::sql::audited::query(sql.to_owned()), params, held) {
        Ok(q) => q,
        Err(e) => return Box::pin(std::future::ready(Err(e.into()))),
    };
    crate::sql::query_counter::bump();
    let done = exec.execute(q);
    Box::pin(async move { Ok(done.await?.rows_affected()) })
}

#[cfg(feature = "sqlite")]
fn sq_exec<'c: 'e, 'e, 'q: 'e, E>(
    exec: E,
    held: &Held,
    sql: &'q str,
    params: crate::sql::BindParams,
) -> BoxFuture<'e, Result<u64, ExecError>>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    let q = match super::bind_sqlite(crate::sql::audited::query(sql.to_owned()), params, held) {
        Ok(q) => q,
        Err(e) => return Box::pin(std::future::ready(Err(e.into()))),
    };
    crate::sql::query_counter::bump();
    let done = exec.execute(q);
    Box::pin(async move { Ok(done.await?.rows_affected()) })
}

/// [`SqlExecutor::fetch_rows_or_count`] for an executor `$again` can reuse.
macro_rules! fetch_rows_or_count {
    ($me:ident => $again:expr) => {
        fn fetch_rows_or_count<'e, U, F>(
            self,
            page: crate::sql::CompiledStatement,
            count: Option<crate::sql::CompiledStatement>,
            decode: F,
        ) -> BoxFuture<'e, Result<(Vec<U>, Option<i64>), ExecError>>
        where
            'c: 'e,
            U: Send + 'e,
            F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
            Self: 'e,
        {
            #[allow(unused_mut)]
            let mut $me = self;
            Box::pin(async move {
                let rows = super::run_on($again, &page.sql, page.params, decode).await?;
                let total = match count.filter(|_| rows.is_empty()) {
                    Some(c) => Some(super::count_stmt_on($again, c).await?),
                    None => None,
                };
                Ok((rows, total))
            })
        }
    };
}

/// Run one `$stmt` on `$pool`: `$joined`, with `$tx` the open `atomic`
/// block's transaction, if there is one, else `$alone`. Every `&Pool`
/// statement joins a block through here, so all get the same savepoint,
/// gate and one-statement-at-a-time rules ([`atomic::Joined`]).
macro_rules! on_pool {
    ($pool:expr, $stmt:expr, |$tx:ident| $joined:expr, $alone:expr $(,)?) => {{
        $crate::sql::executor::refuse_in_migration_step()?;
        match $crate::sql::executor::atomic::join($pool, $stmt).await {
            Some(joined) => {
                let mut joined = joined?;
                let r = {
                    let $tx: &mut $crate::sql::PoolTx<'static> = &mut joined;
                    $joined
                };
                joined.finish(r).await
            }
            None => $alone,
        }
    }};
}
pub(super) use on_pool;

/// Rows of one `stmt` on `pool`, on its open `atomic` block if any.
pub(super) fn pool_rows<'e, U, F>(
    pool: &'e Pool,
    stmt: Stmt,
    sql: &'e str,
    params: crate::sql::BindParams,
    decode: F,
) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
where
    U: Send + 'e,
    F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
{
    Box::pin(async move {
        on_pool!(
            pool,
            stmt,
            |tx| tx.fetch_rows(sql, params, decode).await,
            match pool {
                #[cfg(feature = "postgres")]
                Pool::Postgres(p) => conn_rows!(
                    p.acquire().await?,
                    super::bind_pg,
                    Postgres,
                    &NO_TEMPS,
                    sql,
                    params,
                    decode
                ),
                #[cfg(feature = "mysql")]
                Pool::Mysql(p) => conn_rows!(
                    p.acquire().await?,
                    super::bind_my,
                    Mysql,
                    &NO_TEMPS,
                    sql,
                    params,
                    decode
                ),
                #[cfg(feature = "sqlite")]
                Pool::Sqlite(p) => conn_rows!(
                    p.acquire().await?,
                    super::bind_sqlite,
                    Sqlite,
                    &NO_TEMPS,
                    sql,
                    params,
                    decode
                ),
            }
        )
    })
}

/// Rows affected by one `stmt` on `pool`, on its open `atomic` block if any.
pub(super) async fn pool_exec(
    pool: &Pool,
    stmt: Stmt,
    sql: &str,
    params: crate::sql::BindParams,
) -> Result<u64, ExecError> {
    on_pool!(
        pool,
        stmt,
        |tx| super::execute_tx(tx, sql, params).await,
        super::execute_pool(pool, sql, params).await
    )
}

impl<'c> sealed::Sealed<'c> for &'c Pool {}
impl<'c> SqlExecutor<'c> for &'c Pool {
    fn dialect(&self) -> &'static dyn Dialect {
        Pool::dialect(self)
    }

    fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
        Some(crate::sql::schema_alias::for_pool(self))
    }

    fn pool_addr(&self) -> Option<usize> {
        Some(crate::sql::PoolId::addr_of(self))
    }

    fn own_name(&self) -> Option<String> {
        crate::sql::schema_alias::tagged_tenant(self)
    }

    fetch_rows_or_count!(me => me);

    fn fetch_rows<'e, 'q: 'e, U, F>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
        decode: F,
    ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
    where
        'c: 'e,
        U: Send + 'e,
        F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
    {
        pool_rows(self, Stmt::Plain, sql, params, decode)
    }

    fn execute_rows<'e, 'q: 'e>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
    {
        Box::pin(pool_exec(self, Stmt::Write, sql, params))
    }

    fn runs_plans(&self) -> bool {
        true
    }

    fn in_tx<'e, T, X>(self, work: TxWork<T, X>) -> BoxFuture<'e, Result<T, X>>
    where
        'c: 'e,
        T: Send + 'static,
        X: From<ExecError> + Send + 'static,
    {
        Box::pin(async move {
            let mut tx = write_tx(self).await?;
            let out = work(&mut tx).await?;
            tx.commit().await?;
            Ok(out)
        })
    }

    fn run_batches<'e>(
        self,
        stmts: Vec<crate::sql::CompiledStatement>,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(super::execute_all_or_none(self, stmts))
    }

    fn insert_returning<'e>(
        self,
        query: InsertQuery,
    ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(
            async move { super::insert_returning_cow(self, std::borrow::Cow::Owned(query)).await },
        )
    }

    fn bulk_insert<'e>(
        self,
        query: BulkInsertQuery,
    ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(async move {
            let mut tx = write_tx(self).await?;
            let rows = super::bulk_insert_rows_tx(&mut tx, std::borrow::Cow::Owned(query)).await?;
            tx.commit().await?;
            Ok(rows)
        })
    }
}

/// The transaction a multi-statement ORM write runs in: its own, or a
/// savepoint of the open [`atomic`](super::atomic()) block on the same pool.
#[doc(hidden)]
pub struct WriteTx(WriteTxConn);

enum WriteTxConn {
    Own(PoolTx<'static>),
    Joined(atomic::Joined),
}

/// Begin a write on `pool`: a savepoint inside an [`atomic`](super::atomic())
/// block on it, else [`write_transaction`](super::write_transaction).
/// Finish with [`WriteTx::commit`].
///
/// # Errors
/// Driver errors from `BEGIN` / `SAVEPOINT`; [`ExecError::NestedAtomic`]
/// while the block's guard is held.
#[doc(hidden)]
pub async fn write_tx(pool: &Pool) -> Result<WriteTx, ExecError> {
    match atomic::join(pool, Stmt::Write).await {
        Some(w) => Ok(WriteTx(WriteTxConn::Joined(w?))),
        // No block on `pool`: the write's own transaction.
        None => Ok(WriteTx(WriteTxConn::Own(
            super::tx::begin(pool, true).await?,
        ))),
    }
}

/// [`write_tx`] whose own transaction begins as `own_claim_transaction`.
///
/// # Errors
/// As [`write_tx`].
#[cfg(all(feature = "tenancy", feature = "admin"))]
pub(crate) async fn claim_write_tx(pool: &Pool) -> Result<WriteTx, ExecError> {
    match atomic::join(pool, Stmt::Write).await {
        Some(w) => Ok(WriteTx(WriteTxConn::Joined(w?))),
        None => Ok(WriteTx(WriteTxConn::Own(
            atomic::begin_read_committed(pool).await?,
        ))),
    }
}

impl WriteTx {
    /// Commit, or release the block's savepoint (the block commits it).
    ///
    /// # Errors
    /// Driver errors from `COMMIT` / `RELEASE SAVEPOINT`.
    pub async fn commit(self) -> Result<(), ExecError> {
        match self.0 {
            WriteTxConn::Own(tx) => Ok(tx.commit().await?),
            WriteTxConn::Joined(w) => w.release().await,
        }
    }

    /// Roll back, or undo the block's savepoint on its next use.
    ///
    /// # Errors
    /// Driver errors from `ROLLBACK`.
    pub async fn rollback(self) -> Result<(), ExecError> {
        match self.0 {
            WriteTxConn::Own(tx) => Ok(tx.rollback().await?),
            WriteTxConn::Joined(w) => {
                drop(w);
                Ok(())
            }
        }
    }
}

/// A transaction of its own, such as a registry claim's.
impl From<PoolTx<'static>> for WriteTx {
    fn from(tx: PoolTx<'static>) -> Self {
        Self(WriteTxConn::Own(tx))
    }
}

impl std::ops::Deref for WriteTx {
    type Target = PoolTx<'static>;
    fn deref(&self) -> &PoolTx<'static> {
        match &self.0 {
            WriteTxConn::Own(tx) => tx,
            WriteTxConn::Joined(w) => w,
        }
    }
}

impl std::ops::DerefMut for WriteTx {
    fn deref_mut(&mut self) -> &mut PoolTx<'static> {
        match &mut self.0 {
            WriteTxConn::Own(tx) => tx,
            WriteTxConn::Joined(w) => w,
        }
    }
}

impl<'c> sealed::Sealed<'c> for &'c mut PoolConn {}
impl<'c> SqlExecutor<'c> for &'c mut PoolConn {
    fn dialect(&self) -> &'static dyn Dialect {
        PoolConn::dialect(self)
    }

    fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
        Some(PoolConn::schema_names(self))
    }

    fn own_name(&self) -> Option<String> {
        PoolConn::own_name(self)
    }

    fn pool_addr(&self) -> Option<usize> {
        Some(self.pool.addr())
    }

    fetch_rows_or_count!(me => &mut *me);

    fn fetch_rows<'e, 'q: 'e, U, F>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
        decode: F,
    ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
    where
        'c: 'e,
        U: Send + 'e,
        F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
    {
        let held = &self.temps;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => Box::pin(async move {
                conn_rows!(c, super::bind_pg, Postgres, held, sql, params, decode)
            }),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => {
                Box::pin(
                    async move { conn_rows!(c, super::bind_my, Mysql, held, sql, params, decode) },
                )
            }
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => Box::pin(async move {
                conn_rows!(c, super::bind_sqlite, Sqlite, held, sql, params, decode)
            }),
        }
    }

    fn execute_rows<'e, 'q: 'e>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
    {
        let held = &self.temps;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => pg_exec(c, held, sql, params),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => my_exec(c, held, sql, params),
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => sq_exec(c, held, sql, params),
        }
    }

    fn runs_plans(&self) -> bool {
        true
    }

    fn in_tx<'e, T, X>(self, work: TxWork<T, X>) -> BoxFuture<'e, Result<T, X>>
    where
        'c: 'e,
        T: Send + 'static,
        X: From<ExecError> + Send + 'static,
    {
        Box::pin(async move {
            let mut tx = self.begin_write().await?;
            let out = work(&mut tx).await?;
            tx.commit().await.map_err(ExecError::from)?;
            Ok(out)
        })
    }

    fn run_batches<'e>(
        self,
        stmts: Vec<crate::sql::CompiledStatement>,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(async move {
            if let [stmt] = stmts.as_slice() {
                return super::write_on(self, &stmt.sql, stmt.params.clone()).await;
            }
            let mut tx = self.begin().await?;
            let n = super::execute_batches_tx(&mut tx, stmts).await?;
            tx.commit().await?;
            Ok(n)
        })
    }

    fn insert_returning<'e>(
        self,
        query: InsertQuery,
    ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(async move {
            let mut tx = self.begin().await?;
            let row =
                super::insert_returning_cow_tx(&mut tx, std::borrow::Cow::Owned(query)).await?;
            tx.commit().await?;
            Ok(row)
        })
    }

    fn bulk_insert<'e>(
        self,
        query: BulkInsertQuery,
    ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(async move {
            let mut tx = self.begin().await?;
            let rows = super::bulk_insert_rows_tx(&mut tx, std::borrow::Cow::Owned(query)).await?;
            tx.commit().await?;
            Ok(rows)
        })
    }
}

impl<'c> sealed::Sealed<'c> for &'c mut PoolTx<'_> {}
impl<'c> SqlExecutor<'c> for &'c mut PoolTx<'_> {
    fn dialect(&self) -> &'static dyn Dialect {
        PoolTx::dialect(self)
    }

    fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
        Some(PoolTx::schema_names(self))
    }

    fn own_name(&self) -> Option<String> {
        PoolTx::own_name(self)
    }

    fn pool_addr(&self) -> Option<usize> {
        Some(self.pool_id().addr())
    }

    fetch_rows_or_count!(me => &mut *me);

    fn guard(&self) -> Result<Guard, ExecError> {
        atomic::gate(self).map(Guard)
    }

    fn fetch_rows<'e, 'q: 'e, U, F>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
        decode: F,
    ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
    where
        'c: 'e,
        U: Send + 'e,
        F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
    {
        let held = &self.temps;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(t) => pg_rows(&mut **t, held, sql, params, decode),
            #[cfg(feature = "mysql")]
            TxConn::Mysql(t) => my_rows(&mut **t, held, sql, params, decode),
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(t) => sq_rows(&mut **t, held, sql, params, decode),
        }
    }

    fn execute_rows<'e, 'q: 'e>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
    {
        let held = &self.temps;
        match &mut self.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(t) => pg_exec(&mut **t, held, sql, params),
            #[cfg(feature = "mysql")]
            TxConn::Mysql(t) => my_exec(&mut **t, held, sql, params),
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(t) => sq_exec(&mut **t, held, sql, params),
        }
    }

    fn runs_plans(&self) -> bool {
        true
    }

    fn in_tx<'e, T, X>(self, work: TxWork<T, X>) -> BoxFuture<'e, Result<T, X>>
    where
        'c: 'e,
        T: Send + 'static,
        X: From<ExecError> + Send + 'static,
    {
        work(self)
    }

    fn run_batches<'e>(
        self,
        stmts: Vec<crate::sql::CompiledStatement>,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(super::execute_batches_tx(self, stmts))
    }

    fn insert_returning<'e>(
        self,
        query: InsertQuery,
    ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(async move {
            super::insert_returning_cow_tx(self, std::borrow::Cow::Owned(query)).await
        })
    }

    fn bulk_insert<'e>(
        self,
        query: BulkInsertQuery,
    ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        Box::pin(
            async move { super::bulk_insert_rows_tx(self, std::borrow::Cow::Owned(query)).await },
        )
    }
}

impl<C: crate::sql::TempHost> sealed::Reusable for &mut crate::sql::TempConn<C> {}
impl<C: crate::sql::TempHost> ReusableExecutor for &mut crate::sql::TempConn<C> {
    type Exec<'a>
        = &'a mut crate::sql::TempConn<C>
    where
        Self: 'a;

    fn again(&mut self) -> &mut crate::sql::TempConn<C> {
        self
    }

    fn columns<'a>(&'a mut self, sql: &'a str) -> BoxFuture<'a, Result<Vec<String>, ExecError>> {
        Box::pin(async move { self.conn_mut().columns(sql).await })
    }
}

// A `TempConn` runs everything on its own connection, whose temp tables
// the binder admits.
impl<'c, C: crate::sql::TempHost> sealed::Sealed<'c> for &'c mut crate::sql::TempConn<C> {}
impl<'c, C: crate::sql::TempHost> SqlExecutor<'c> for &'c mut crate::sql::TempConn<C> {
    fn dialect(&self) -> &'static dyn Dialect {
        crate::sql::TempConn::<C>::dialect(self)
    }

    fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
        Some(self.conn_ref().schema_names())
    }

    fn own_name(&self) -> Option<String> {
        self.conn_ref().own_name()
    }

    fetch_rows_or_count!(me => &mut *me);

    fn fetch_rows<'e, 'q: 'e, U, F>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
        decode: F,
    ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
    where
        'c: 'e,
        U: Send + 'e,
        F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
    {
        self.conn_mut().fetch_rows(sql, params, decode)
    }

    fn execute_rows<'e, 'q: 'e>(
        self,
        sql: &'q str,
        params: crate::sql::BindParams,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
    {
        self.conn_mut().execute_rows(sql, params)
    }

    fn runs_plans(&self) -> bool {
        true
    }

    fn in_tx<'e, T, X>(self, work: TxWork<T, X>) -> BoxFuture<'e, Result<T, X>>
    where
        'c: 'e,
        T: Send + 'static,
        X: From<ExecError> + Send + 'static,
    {
        self.conn_mut().in_tx(work)
    }

    fn run_batches<'e>(
        self,
        stmts: Vec<crate::sql::CompiledStatement>,
    ) -> BoxFuture<'e, Result<u64, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        self.conn_mut().run_batches(stmts)
    }

    fn insert_returning<'e>(
        self,
        query: InsertQuery,
    ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        self.conn_mut().insert_returning(query)
    }

    fn bulk_insert<'e>(
        self,
        query: BulkInsertQuery,
    ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
    where
        'c: 'e,
        Self: 'e,
    {
        self.conn_mut().bulk_insert(query)
    }
}

// Every Postgres sqlx executor, so `fetch_on(t.conn().await?)` keeps
// compiling. One impl each, not a blanket one: a `&PgPool` names its
// tenant through its tag, a bare connection names nothing.
macro_rules! pg_executor {
    ($ty:ty, |$me:ident| $names:expr, $own:expr) => {
        #[cfg(feature = "postgres")]
        impl<'c> sealed::Sealed<'c> for $ty {}
        #[cfg(feature = "postgres")]
        impl<'c> SqlExecutor<'c> for $ty {
            fn dialect(&self) -> &'static dyn Dialect {
                crate::sql::postgres::DIALECT
            }

            fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
                let $me = self;
                $names
            }

            fn own_name(&self) -> Option<String> {
                #[allow(unused_variables)]
                let $me = self;
                $own
            }

            fn fetch_rows<'e, 'q: 'e, U, F>(
                self,
                sql: &'q str,
                params: crate::sql::BindParams,
                decode: F,
            ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
            where
                'c: 'e,
                U: Send + 'e,
                F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
            {
                pg_rows(self, &NO_TEMPS, sql, params, decode)
            }

            fn execute_rows<'e, 'q: 'e>(
                self,
                sql: &'q str,
                params: crate::sql::BindParams,
            ) -> BoxFuture<'e, Result<u64, ExecError>>
            where
                'c: 'e,
            {
                pg_exec(self, &NO_TEMPS, sql, params)
            }

            fn insert_returning<'e>(
                self,
                query: InsertQuery,
            ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
            where
                'c: 'e,
                Self: 'e,
            {
                Box::pin(async move {
                    let row = super::pg_insert_returning(
                        self,
                        &NO_TEMPS,
                        std::borrow::Cow::Owned(query),
                        None,
                    )
                    .await?;
                    Ok(InsertReturningPool::PgRow(row))
                })
            }

            fn bulk_insert<'e>(
                self,
                query: BulkInsertQuery,
            ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
            where
                'c: 'e,
                Self: 'e,
            {
                Box::pin(async move {
                    // One executor, one statement: no transaction to span chunks.
                    let returns = !query.returning.is_empty();
                    let mut stmts = super::compile_bulk_insert_batches(
                        crate::sql::postgres::DIALECT,
                        std::borrow::Cow::Owned(query),
                    )?;
                    if stmts.len() != 1 {
                        return Err(ExecError::Sql(
                            crate::sql::SqlError::FeatureNotSupportedInDialect {
                                feature: "a multi-statement bulk INSERT on a raw sqlx executor",
                                dialect: "postgres",
                            },
                        ));
                    }
                    let stmt = stmts.remove(0);
                    crate::sql::query_counter::bump();
                    let q = super::bind_pg(
                        crate::sql::audited::query(stmt.sql),
                        stmt.params,
                        &NO_TEMPS,
                    )?;
                    if !returns {
                        q.execute(self).await?;
                        return Ok(Vec::new());
                    }
                    Ok(q.fetch_all(self)
                        .await?
                        .into_iter()
                        .map(InsertReturningPool::PgRow)
                        .collect())
                })
            }
        }
    };
}

pg_executor!(
    &'c crate::sql::PgPool,
    |me| Some(crate::sql::schema_alias::for_pool(&Pool::Postgres(
        (*me).clone()
    ))),
    crate::sql::schema_alias::tagged_tenant(&Pool::Postgres((*me).clone()))
);
pg_executor!(
    &'c mut sqlx::PgConnection,
    |me| {
        let _ = me;
        None
    },
    None
);
// Through the pool's connection, not its driver one, so a cancel is tracked.
pg_executor!(
    &'c mut crate::sql::DbConn<sqlx::Postgres>,
    |me| {
        let _ = me;
        None
    },
    None
);
pg_executor!(
    &'c mut sqlx::postgres::PgListener,
    |me| {
        let _ = me;
        None
    },
    None
);

// A held tenant connection, so `fetch_on(&mut conn)` works on every backend.
macro_rules! tenant_conn_executor {
    ($feature:literal, $db:ty, $rows:ident, $exec:ident, $variant:ident, $dialect:path) => {
        #[cfg(all(feature = "tenancy", feature = $feature))]
        impl sealed::Reusable for &mut crate::sql::tenant_conn::TenantConn<$db> {}
        #[cfg(all(feature = "tenancy", feature = $feature))]
        impl ReusableExecutor for &mut crate::sql::tenant_conn::TenantConn<$db> {
            type Exec<'a>
                = &'a mut crate::sql::tenant_conn::TenantConn<$db>
            where
                Self: 'a;

            fn again(&mut self) -> &mut crate::sql::tenant_conn::TenantConn<$db> {
                self
            }

            fn columns<'a>(
                &'a mut self,
                sql: &'a str,
            ) -> BoxFuture<'a, Result<Vec<String>, ExecError>> {
                Box::pin(super::raw_rows::statement_columns(&mut ***self, sql))
            }
        }
        #[cfg(all(feature = "tenancy", feature = $feature))]
        impl<'c> sealed::Sealed<'c> for &'c mut crate::sql::tenant_conn::TenantConn<$db> {}
        #[cfg(all(feature = "tenancy", feature = $feature))]
        impl<'c> SqlExecutor<'c> for &'c mut crate::sql::tenant_conn::TenantConn<$db> {
            fn dialect(&self) -> &'static dyn Dialect {
                $dialect
            }

            fn schema_names(&self) -> Option<crate::sql::SchemaNames> {
                Some(crate::sql::tenant_conn::TenantConn::schema_names(self))
            }

            fn own_name(&self) -> Option<String> {
                crate::sql::tenant_conn::TenantConn::own_name(self)
            }

            fn pool_addr(&self) -> Option<usize> {
                Some(self.pool_id().addr())
            }

            fetch_rows_or_count!(me => &mut *me);

            fn fetch_rows<'e, 'q: 'e, U, F>(
                self,
                sql: &'q str,
                params: crate::sql::BindParams,
                decode: F,
            ) -> BoxFuture<'e, Result<Vec<U>, ExecError>>
            where
                'c: 'e,
                U: Send + 'e,
                F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send + 'e,
            {
                $rows(&mut **self, &NO_TEMPS, sql, params, decode)
            }

            fn execute_rows<'e, 'q: 'e>(
                self,
                sql: &'q str,
                params: crate::sql::BindParams,
            ) -> BoxFuture<'e, Result<u64, ExecError>>
            where
                'c: 'e,
            {
                $exec(&mut **self, &NO_TEMPS, sql, params)
            }

            fn runs_plans(&self) -> bool {
                true
            }

            fn in_tx<'e, T, X>(self, work: TxWork<T, X>) -> BoxFuture<'e, Result<T, X>>
            where
                'c: 'e,
                T: Send + 'static,
                X: From<ExecError> + Send + 'static,
            {
                Box::pin(async move {
                    let pool = self.pool_id().clone();
                    let names = crate::sql::tenant_conn::TenantConn::schema_names(self);
                    let begun = PoolTx::begin_write_on(&mut **self, &pool).await;
                    let mut tx = begun.map_err(ExecError::from)?.named(names);
                    let out = work(&mut tx).await?;
                    tx.commit().await.map_err(ExecError::from)?;
                    Ok(out)
                })
            }

            fn run_batches<'e>(
                self,
                stmts: Vec<crate::sql::CompiledStatement>,
            ) -> BoxFuture<'e, Result<u64, ExecError>>
            where
                'c: 'e,
                Self: 'e,
            {
                Box::pin(async move {
                    if let [stmt] = stmts.as_slice() {
                        return super::write_on(self, &stmt.sql, stmt.params.clone()).await;
                    }
                    let pool = self.pool_id().clone();
                    let names = crate::sql::tenant_conn::TenantConn::schema_names(self);
                    let mut tx = PoolTx::begin_on(&mut **self, &pool).await?.named(names);
                    let n = super::execute_batches_tx(&mut tx, stmts).await?;
                    tx.commit().await?;
                    Ok(n)
                })
            }

            fn insert_returning<'e>(
                self,
                query: InsertQuery,
            ) -> BoxFuture<'e, Result<InsertReturningPool, ExecError>>
            where
                'c: 'e,
                Self: 'e,
            {
                Box::pin(async move {
                    let pool = self.pool_id().clone();
                    let names = crate::sql::tenant_conn::TenantConn::schema_names(self);
                    let mut tx = PoolTx::begin_on(&mut **self, &pool).await?.named(names);
                    let row = super::insert_returning_cow_tx(&mut tx, std::borrow::Cow::Owned(query)).await?;
                    tx.commit().await?;
                    Ok(row)
                })
            }

            fn bulk_insert<'e>(
                self,
                query: BulkInsertQuery,
            ) -> BoxFuture<'e, Result<Vec<InsertReturningPool>, ExecError>>
            where
                'c: 'e,
                Self: 'e,
            {
                Box::pin(async move {
                    let pool = self.pool_id().clone();
                    let names = crate::sql::tenant_conn::TenantConn::schema_names(self);
                    let mut tx = PoolTx::begin_on(&mut **self, &pool).await?.named(names);
                    let rows = super::bulk_insert_rows_tx(&mut tx, std::borrow::Cow::Owned(query)).await?;
                    tx.commit().await?;
                    Ok(rows)
                })
            }
        }
    };
}

tenant_conn_executor!(
    "postgres",
    sqlx::Postgres,
    pg_rows,
    pg_exec,
    Postgres,
    crate::sql::postgres::DIALECT
);
tenant_conn_executor!(
    "mysql",
    sqlx::MySql,
    my_rows,
    my_exec,
    Mysql,
    crate::sql::mysql::DIALECT
);
tenant_conn_executor!(
    "sqlite",
    sqlx::Sqlite,
    sq_rows,
    sq_exec,
    Sqlite,
    crate::sql::sqlite::DIALECT
);
