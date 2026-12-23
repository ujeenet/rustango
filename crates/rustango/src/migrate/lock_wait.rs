//! How long a migration statement waits for a table or row lock: one
//! setting for both engines, set on every connection a migration writes on.

use crate::sql::{sqlx, DialectKind, PoolConn, PoolTx, PooledConn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How long a migration statement waits for a lock another session holds
/// before it fails with [`MigrateError::TableLocked`](super::MigrateError::TableLocked).
/// `[migrate] table_lock_timeout_secs` or `--table-lock-timeout`; 5 s by default.
/// PostgreSQL `lock_timeout`, MySQL `lock_wait_timeout` and
/// `innodb_lock_wait_timeout`; on SQLite engine v2 data steps set
/// `busy_timeout` from it, other statements wait the pool's busy timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableLockTimeout(Duration);

tokio::task_local! {
    static TABLE_LOCK_TIMEOUT: TableLockTimeout;
}

/// The process default [`TableLockTimeout::install`] set, in ms; 0 is unset.
static INSTALLED_MS: AtomicU64 = AtomicU64::new(0);

/// Run `fut` with migrations whose statements wait at most `timeout` for a lock.
pub async fn with_table_lock_timeout<F: std::future::Future>(
    timeout: TableLockTimeout,
    fut: F,
) -> F::Output {
    TABLE_LOCK_TIMEOUT.scope(timeout, fut).await
}

/// `fut` under this task's migrate timeouts (this one and
/// [`with_lock_timeout`](super::with_lock_timeout)), for a task it spawns:
/// a spawned task starts without task-locals.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) fn carry<F: std::future::Future>(
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    let table = TABLE_LOCK_TIMEOUT.try_with(|t| *t).ok();
    let lock = super::runner::lock_timeout_in_scope();
    async move {
        let fut = async move {
            match table {
                Some(t) => TABLE_LOCK_TIMEOUT.scope(t, fut).await,
                None => fut.await,
            }
        };
        match lock {
            Some(d) => super::with_lock_timeout(d, fut).await,
            None => fut.await,
        }
    }
}

/// Take `--table-lock-timeout <secs>` out of `args`, wherever it is.
///
/// # Errors
/// A missing or out-of-range value.
pub(crate) fn take_flag(
    args: &mut Vec<String>,
) -> Result<Option<TableLockTimeout>, super::MigrateError> {
    let Some(i) = args.iter().position(|a| a == "--table-lock-timeout") else {
        return Ok(None);
    };
    let secs = args
        .get(i + 1)
        .and_then(|v| v.trim_end_matches('s').parse::<u64>().ok())
        .ok_or_else(|| {
            super::MigrateError::Validation(
                "`--table-lock-timeout` needs whole seconds, e.g. 30".into(),
            )
        })?;
    let t = TableLockTimeout::from_secs(secs)?;
    args.drain(i..=i + 1);
    Ok(Some(t))
}

impl Default for TableLockTimeout {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl TableLockTimeout {
    /// Five seconds.
    pub const DEFAULT: Self = Self(Duration::from_secs(5));

    /// The most PostgreSQL takes: `lock_timeout` is an `int` of milliseconds.
    pub const MAX_SECS: u64 = i32::MAX as u64 / 1000;

    /// `secs` seconds; whole seconds, since MySQL counts them.
    ///
    /// # Errors
    /// [`MigrateError::Validation`](super::MigrateError::Validation) for 0
    /// or more than [`Self::MAX_SECS`].
    pub fn from_secs(secs: u64) -> Result<Self, super::MigrateError> {
        if secs == 0 || secs > Self::MAX_SECS {
            return Err(super::MigrateError::Validation(format!(
                "a table lock timeout of {secs}s: give 1 to {} seconds",
                Self::MAX_SECS
            )));
        }
        Ok(Self(Duration::from_secs(secs)))
    }

    /// The timeout as a [`Duration`].
    #[must_use]
    pub fn duration(self) -> Duration {
        self.0
    }

    /// Make this the process default, for every task with no
    /// [`with_table_lock_timeout`] of its own; the `Cli` installs the setting.
    pub fn install(self) {
        let ms = u64::try_from(self.0.as_millis()).unwrap_or(u64::MAX);
        INSTALLED_MS.store(ms, Ordering::Relaxed);
    }

    /// This task's [`with_table_lock_timeout`], else the installed default, else 5 s.
    pub(crate) fn current() -> Self {
        TABLE_LOCK_TIMEOUT.try_with(|t| *t).unwrap_or_else(|_| {
            match INSTALLED_MS.load(Ordering::Relaxed) {
                0 => Self::DEFAULT,
                ms => Self(Duration::from_millis(ms)),
            }
        })
    }

    /// PG's setting: `SET LOCAL` in a transaction ends with it; a session
    /// setting needs its connection closed after.
    pub(crate) fn pg(self, scope: Scope) -> String {
        format!(
            "SET {}lock_timeout = {}",
            if scope == Scope::Tx { "LOCAL " } else { "" },
            self.0.as_millis()
        )
    }

    /// MySQL's setting, always the session's: close its connection after.
    pub(crate) fn mysql(self) -> String {
        let secs = self.0.as_secs().max(1);
        format!("SET SESSION lock_wait_timeout = {secs}, SESSION innodb_lock_wait_timeout = {secs}")
    }

    /// The session setting on `kind`; SQLite has none.
    fn session(self, kind: DialectKind) -> Option<String> {
        match kind {
            DialectKind::Postgres => Some(self.pg(Scope::Session)),
            DialectKind::Mysql => Some(self.mysql()),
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
        conn: &mut crate::sql::DbConn<DB>,
    ) -> Result<(), sqlx::Error>
    where
        for<'c> &'c mut DB::Connection: sqlx::Executor<'c, Database = DB>,
    {
        if let Some(sql) = self.session(kind) {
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
            tx.execute_unprepared(&self.pg(Scope::Tx)).await?;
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

/// Where PG's lock timeout setting lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Until the open transaction ends.
    Tx,
    /// Until the connection closes.
    Session,
}

/// A lock wait that ran out, or a `NOWAIT` miss: PG 55P03, MySQL 1205 and 3572.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unused_variables)
)]
pub(crate) fn is_lock_wait(e: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = e else {
        return false;
    };
    #[cfg(feature = "mysql")]
    if let Some(m) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return matches!(m.number(), 1205 | 3572);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_and_values_past_the_pg_limit_are_refused() {
        assert!(TableLockTimeout::from_secs(0).is_err());
        assert!(TableLockTimeout::from_secs(TableLockTimeout::MAX_SECS + 1).is_err());
        let max = TableLockTimeout::from_secs(TableLockTimeout::MAX_SECS).unwrap();
        assert!(max.duration().as_millis() <= i32::MAX as u128);
    }

    /// A spawned task keeps the scope's timeouts through [`carry`].
    #[tokio::test]
    async fn a_spawned_task_keeps_the_timeouts() {
        let t = TableLockTimeout::from_secs(7).unwrap();
        let lock = Duration::from_secs(9);
        let (seen, bare) = with_table_lock_timeout(
            t,
            super::super::with_lock_timeout(lock, async {
                let seen = tokio::spawn(carry(async {
                    (
                        TableLockTimeout::current(),
                        super::super::runner::lock_timeout_in_scope(),
                    )
                }))
                .await
                .unwrap();
                let bare = tokio::spawn(async { TABLE_LOCK_TIMEOUT.try_with(|t| *t).is_ok() })
                    .await
                    .unwrap();
                (seen, bare)
            }),
        )
        .await;
        assert_eq!(seen, (t, Some(lock)));
        assert!(!bare, "a bare spawn loses the scope");
    }
}
