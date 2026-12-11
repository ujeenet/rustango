//! How long a migration statement waits for a table or row lock: one
//! setting for both engines, set on every connection a migration writes on.

use crate::sql::{sqlx, DialectKind, PoolConn, PoolTx, PooledConn};
use std::time::Duration;

/// How long a migration statement waits for a lock another session holds
/// before it fails with [`MigrateError::TableLocked`](super::MigrateError::TableLocked).
/// `[migrate] table_lock_timeout_secs` or `--table-lock-timeout`; 5 s by default.
/// PostgreSQL `lock_timeout`, MySQL `lock_wait_timeout` and
/// `innodb_lock_wait_timeout`; SQLite waits its pool's busy timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableLockTimeout(Duration);

tokio::task_local! {
    static TABLE_LOCK_TIMEOUT: TableLockTimeout;
}

/// Run `fut` with migrations whose statements wait at most `timeout` for a lock.
pub async fn with_table_lock_timeout<F: std::future::Future>(
    timeout: TableLockTimeout,
    fut: F,
) -> F::Output {
    TABLE_LOCK_TIMEOUT.scope(timeout, fut).await
}

impl Default for TableLockTimeout {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TableLockTimeout {
    /// Five seconds.
    pub const DEFAULT: Self = Self(Duration::from_secs(5));

    /// At least one second: MySQL counts whole seconds.
    #[must_use]
    pub fn from_secs(secs: u64) -> Self {
        Self(Duration::from_secs(secs.max(1)))
    }

    #[must_use]
    pub fn duration(self) -> Duration {
        self.0
    }

    /// The timeout [`with_table_lock_timeout`] set for this task, else the default.
    pub(crate) fn current() -> Self {
        TABLE_LOCK_TIMEOUT.try_with(|t| *t).unwrap_or_default()
    }

    /// The statement that bounds lock waits. PG `SET LOCAL` ends with its
    /// transaction; a session-wide setting needs a connection closed after.
    pub(crate) fn sql(self, kind: DialectKind, scope: Scope) -> Option<String> {
        let secs = self.0.as_secs().max(1);
        match kind {
            DialectKind::Postgres => Some(format!(
                "SET {}lock_timeout = {}",
                if scope == Scope::Tx { "LOCAL " } else { "" },
                self.0.as_millis()
            )),
            DialectKind::Mysql => Some(format!(
                "SET SESSION lock_wait_timeout = {secs}, SESSION innodb_lock_wait_timeout = {secs}"
            )),
            _ => None,
        }
    }

    /// Bound lock waits on `conn` for the rest of its life; it then closes
    /// on drop, so the setting never reaches the pool. SQLite: nothing.
    ///
    /// # Errors
    /// Driver errors.
    pub(crate) async fn on_driver<DB: sqlx::Database>(
        self,
        kind: DialectKind,
        conn: &mut sqlx::pool::PoolConnection<DB>,
    ) -> Result<(), sqlx::Error>
    where
        for<'c> &'c mut DB::Connection: sqlx::Executor<'c, Database = DB>,
    {
        if let Some(sql) = self.sql(kind, Scope::Session) {
            conn.close_on_drop();
            sqlx::Executor::execute(&mut **conn, crate::sql::audited::raw_sql(sql)).await?;
        }
        Ok(())
    }

    /// [`Self::on_driver`] for a [`PoolConn`].
    ///
    /// # Errors
    /// Driver errors.
    pub(crate) async fn on_conn(self, conn: &mut PoolConn) -> Result<(), sqlx::Error> {
        match conn.conn() {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => self.on_driver(DialectKind::Postgres, c).await,
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => self.on_driver(DialectKind::Mysql, c).await,
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => self.on_driver(DialectKind::Sqlite, c).await,
        }
    }

    /// A write transaction on `conn` whose statements wait at most this
    /// long for a lock. MySQL's setting is the session's: `conn` closes on drop.
    ///
    /// # Errors
    /// Driver errors.
    pub(crate) async fn begin(
        self,
        conn: &mut PoolConn,
    ) -> Result<PoolTx<'_>, crate::sql::ExecError> {
        let kind = conn.dialect().kind();
        if kind == DialectKind::Mysql {
            self.on_conn(conn).await?;
        }
        let mut tx = conn.begin_write().await?;
        if kind == DialectKind::Postgres {
            if let Some(sql) = self.sql(kind, Scope::Tx) {
                tx.execute_unprepared(&sql).await?;
            }
        }
        Ok(tx)
    }

    /// `e` as [`MigrateError::TableLocked`](super::MigrateError::TableLocked)
    /// when it is a lock wait that ran out, else unchanged.
    pub(crate) fn name(
        self,
        e: super::MigrateError,
        migration: &str,
        table: Option<&str>,
    ) -> super::MigrateError {
        let gave_up = match &e {
            super::MigrateError::Driver(d)
            | super::MigrateError::Exec(crate::sql::ExecError::Driver(d)) => is_lock_wait(d),
            _ => false,
        };
        if !gave_up {
            return e;
        }
        super::MigrateError::TableLocked {
            migration: migration.to_owned(),
            table: table.map(str::to_owned),
            waited: self.0,
        }
    }
}

/// Where a lock timeout setting lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Until the open transaction ends (PG only; MySQL has no such setting).
    Tx,
    /// Until the connection closes.
    Session,
}

/// A lock wait that ran out: PG `lock_timeout` (55P03), MySQL 1205.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
fn is_lock_wait(e: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = e else {
        return false;
    };
    #[cfg(feature = "mysql")]
    if let Some(m) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return m.number() == 1205;
    }
    #[cfg(feature = "postgres")]
    if db
        .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .is_some()
    {
        return db.code().as_deref() == Some("55P03");
    }
    false
}
