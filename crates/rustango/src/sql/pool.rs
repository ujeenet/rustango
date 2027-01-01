//! Dialect-agnostic database pool wrapper.
//!
//! [`Pool`] reaches Postgres, MySQL or SQLite through one handle and
//! picks the matching [`Dialect`] for you. It is the multi-backend entry
//! point; the `&PgPool` APIs and the `_on` methods outside `SqlExecutor`
//! are the Postgres-only executor forms.
//!
//! Wrap a pool you already have:
//!
//! ```ignore
//! let pg = rustango::sql::PgPoolOptions::new().max_connections(20).connect(&url).await?;
//! let pool: rustango::sql::Pool = pg.into();
//! ```
//!
//! Or let it connect for you, from a URL or the environment:
//!
//! ```ignore
//! use rustango::sql::Pool;
//!
//! let pool = Pool::connect("postgres://user:pass@host/db").await?;
//! let pool = Pool::connect_from_env().await?;
//! ```
//!
//! Then ask which backend you got:
//!
//! ```ignore
//! let dialect: &dyn rustango::sql::Dialect = pool.dialect();
//! tracing::info!(name = dialect.name(), "started against backend");
//! ```

#[cfg(any(feature = "jobs-postgres", feature = "tenancy", feature = "sse"))]
use super::ExecError;
#[cfg(feature = "sqlite")]
use super::{sqlite, sqlite_memstatus, SqlitePool, SqlitePoolOptions};
#[cfg(feature = "mysql")]
use super::{MySqlPool, MySqlPoolOptions};
#[cfg(feature = "postgres")]
use super::{PgPool, PgPoolOptions};
use std::any::Any;
#[cfg(test)]
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::Hasher;
#[cfg(any(feature = "jobs-postgres", feature = "tenancy", feature = "sse"))]
use std::io;
use std::str::FromStr;
use std::sync::atomic::AtomicUsize;
use std::sync::{atomic, Arc, OnceLock, PoisonError, RwLock, Weak};
use std::time::Duration;
use std::{env, fmt};

use crate::env::{database_url_from_env, EnvError};

use super::connect_diagnosis::{ConnectDiagnosis, ConnectFault};
use super::db_pool::DbPoolOptions;
use super::{Dialect, DialectKind};

/// Why a connect attempt failed, before it becomes whichever error
/// type the caller asked for.
///
/// The two cases differ: a driver failure has a host, a cause and
/// some advice, while a bad scheme never dialled anything at all.
enum ConnectFail {
    Driver(ConnectDiagnosis),
    Pool(PoolError),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PoolError {
    /// `sqlx` couldn't connect; branch on the diagnosis's `fault`.
    #[error("connect: {0}")]
    Connect(ConnectDiagnosis),

    /// URL didn't start with a recognized scheme (`postgres://`,
    /// `postgresql://`, `mysql://`, or `sqlite:`). Holds the scheme
    /// only: the rest of the URL can carry a password.
    #[error("{} — expected postgres://, mysql://, or sqlite:", scheme_problem(.0))]
    UnsupportedScheme(String),

    /// The URL names a backend whose Cargo feature is off.
    #[error(
        "URL scheme `{scheme}` requires the `{feature}` Cargo feature on rustango \
         — add `features = [\"{feature}\"]` to your dependency"
    )]
    #[non_exhaustive]
    FeatureNotEnabled {
        scheme: &'static str,
        feature: &'static str,
    },

    #[error(transparent)]
    Env(#[from] EnvError),
}

/// The backend a database URL's scheme names, in any case; `None` for a
/// scheme [`Pool::connect`] refuses.
pub(crate) fn scheme_kind(url: &str) -> Option<DialectKind> {
    // SQLite is written both `sqlite:./path.db` and `sqlite://…`, so the
    // scheme ends at the first colon.
    match url.split(':').next()?.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => Some(DialectKind::Postgres),
        "mysql" => Some(DialectKind::Mysql),
        "sqlite" => Some(DialectKind::Sqlite),
        _ => None,
    }
}

/// An empty scheme has nothing to quote.
fn scheme_problem(scheme: &str) -> String {
    if scheme.is_empty() {
        "missing or invalid URL scheme".to_owned()
    } else {
        format!("unsupported URL scheme `{scheme}`")
    }
}

impl PoolError {
    /// The scheme, or empty when the text before `:` is not one.
    fn unsupported_scheme(url: &str) -> Self {
        let scheme = match url.split_once(':') {
            Some((s, _))
                if !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
            {
                s.to_owned()
            }
            _ => String::new(),
        };
        Self::UnsupportedScheme(scheme)
    }
}

/// A connection pool on any backend rustango supports. Cloning is
/// cheap: the pool sits behind an `Arc`.
#[derive(Clone)]
#[non_exhaustive]
pub enum Pool {
    #[cfg(feature = "postgres")]
    Postgres(PgPool),
    #[cfg(feature = "mysql")]
    Mysql(MySqlPool),
    /// SQLite, either file-backed or `:memory:`.
    #[cfg(feature = "sqlite")]
    Sqlite(SqlitePool),
}

/// Identity of a pool: the address of the pool state its clones share.
/// The clone held here keeps that address from being reused, and unlike
/// `connect_options()` it survives `set_connect_options`.
#[derive(Clone)]
pub(crate) struct PoolId(Pool);

#[cfg(test)]
thread_local! {
    /// [`PoolId::of`] calls on this thread, so a test can pin a path to none.
    pub(crate) static POOL_IDS_TAKEN: Cell<usize> = const { Cell::new(0) };
}

impl PoolId {
    pub(crate) fn of(pool: &Pool) -> Self {
        #[cfg(test)]
        POOL_IDS_TAKEN.with(|n| n.set(n.get() + 1));
        Self(pool.clone())
    }

    /// The pool itself.
    pub(crate) fn pool(&self) -> &Pool {
        &self.0
    }

    fn key(&self) -> usize {
        key_of(&self.0)
    }

    /// The shared pool state's address, as [`SqlExecutor::pool_addr`] reports it.
    ///
    /// [`SqlExecutor::pool_addr`]: crate::sql::SqlExecutor
    pub(crate) fn addr(&self) -> usize {
        self.key()
    }

    pub(crate) fn addr_of(pool: &Pool) -> usize {
        key_of(pool)
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.key() == other.key()
    }

    /// `true` when `pool` is a clone of this one.
    pub(crate) fn is(&self, pool: &Pool) -> bool {
        self.key() == key_of(pool)
    }

    /// `true` once the pool has been closed.
    pub(crate) fn is_closed(&self) -> bool {
        match &self.0 {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => p.is_closed(),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => p.is_closed(),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => p.is_closed(),
        }
    }
}

/// A pool's identity that does not keep it open: a cache of runtime
/// models or of values must not hold an evicted tenant pool. The weak handle
/// keeps the address from being reused, so `addr` still names one pool.
#[cfg(any(feature = "_dynmodels", feature = "cache"))]
#[derive(Clone)]
pub(crate) enum PoolRef {
    #[cfg(feature = "postgres")]
    Postgres(super::db_pool::WeakDbPool<sqlx::Postgres>),
    #[cfg(feature = "mysql")]
    Mysql(super::db_pool::WeakDbPool<sqlx::MySql>),
    #[cfg(feature = "sqlite")]
    Sqlite(super::db_pool::WeakDbPool<sqlx::Sqlite>),
}

#[cfg(any(feature = "_dynmodels", feature = "cache"))]
impl PoolRef {
    pub(crate) fn of(pool: &Pool) -> Self {
        match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => Self::Postgres(p.downgrade()),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => Self::Mysql(p.downgrade()),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => Self::Sqlite(p.downgrade()),
        }
    }

    pub(crate) fn addr(&self) -> usize {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(p) => p.addr(),
            #[cfg(feature = "mysql")]
            Self::Mysql(p) => p.addr(),
            #[cfg(feature = "sqlite")]
            Self::Sqlite(p) => p.addr(),
        }
    }

    /// `true` when `pool` is a clone of this one.
    #[cfg(feature = "_dynmodels")]
    #[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
    pub(crate) fn is(&self, pool: &Pool) -> bool {
        self.addr() == key_of(pool)
    }

    #[cfg(feature = "_dynmodels")]
    #[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.addr() == other.addr()
    }

    #[cfg_attr(
        not(any(feature = "admin", feature = "tenancy", feature = "cache")),
        allow(dead_code)
    )]
    /// `true` once the pool is closed or dropped.
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(p) => p.upgrade().is_none_or(|p| p.is_closed()),
            #[cfg(feature = "mysql")]
            Self::Mysql(p) => p.upgrade().is_none_or(|p| p.is_closed()),
            #[cfg(feature = "sqlite")]
            Self::Sqlite(p) => p.upgrade().is_none_or(|p| p.is_closed()),
        }
    }
}

fn key_of(pool: &Pool) -> usize {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => p.addr(),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => p.addr(),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => p.addr(),
    }
}

/// Apply [`tuning`] to a pool's options: every framework-built pool goes
/// through here.
fn tuned<DB: sqlx::Database>(o: DbPoolOptions<DB>) -> DbPoolOptions<DB> {
    let t = tuning();
    let mut o = o.acquire_timeout(
        t.acquire_timeout
            .unwrap_or_else(|| Duration::from_secs(ACQUIRE_TIMEOUT_DEFAULT_SECS)),
    );
    if let Some(n) = t.max_connections {
        o = o.max_connections(n);
    }
    if let Some(n) = t.min_connections {
        o = o.min_connections(n);
    }
    // `None` here means "unset", not "no bound": keep the default.
    if t.idle_timeout.is_some() {
        o = o.idle_timeout(t.idle_timeout);
    }
    if t.max_lifetime.is_some() {
        o = o.max_lifetime(t.max_lifetime);
    }
    checkout_check(o, &t)
}

/// How a connection is checked before checkout. Every pool goes through
/// here, tenant pools included.
pub(crate) fn checkout_check<DB: sqlx::Database>(
    o: DbPoolOptions<DB>,
    t: &PoolTuning,
) -> DbPoolOptions<DB> {
    // Without the per-checkout ping, ping only a connection idle long
    // enough for a server or load balancer to have dropped it.
    o.test_before_acquire(t.test_before_acquire)
        .idle_ping_after(
            t.idle_ping_after
                .unwrap_or(Duration::from_secs(IDLE_PING_DEFAULT_SECS)),
        )
}

/// Most time one step of the framework's own bookkeeping may take.
#[cfg(any(feature = "jobs-postgres", feature = "tenancy", feature = "sse"))]
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// `step` for [`STEP_TIMEOUT`] past the wait for a connection: a database that
/// went silent with its connections open never answers.
#[cfg(any(feature = "jobs-postgres", feature = "tenancy", feature = "sse"))]
pub(crate) async fn within<T>(
    pool: &Pool,
    step: impl std::future::Future<Output = T>,
) -> Result<T, ExecError> {
    let limit = pool.acquire_timeout().saturating_add(STEP_TIMEOUT);
    tokio::time::timeout(limit, step).await.map_err(|_| {
        let late = format!("the database did not answer in {limit:?}");
        let late = io::Error::new(io::ErrorKind::TimedOut, late);
        ExecError::Driver(sqlx::Error::Io(late))
    })
}

impl Pool {
    /// The longest a caller waits for a connection.
    #[cfg(any(feature = "jobs-postgres", feature = "tenancy", feature = "sse"))]
    pub(crate) fn acquire_timeout(&self) -> Duration {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(p) => p.options().get_acquire_timeout(),
            #[cfg(feature = "mysql")]
            Self::Mysql(p) => p.options().get_acquire_timeout(),
            #[cfg(feature = "sqlite")]
            Self::Sqlite(p) => p.options().get_acquire_timeout(),
        }
    }

    /// Connect from a URL. The scheme picks the backend and must be
    /// `postgres://`, `postgresql://`, `mysql://` or `sqlite:`, and
    /// its Cargo feature must be on.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnsupportedScheme`] for any other scheme.
    /// - [`PoolError::FeatureNotEnabled`] when the scheme is known
    ///   but its feature was off at build time.
    /// - [`PoolError::Connect`] when sqlx cannot reach the database.
    pub async fn connect(url: &str) -> Result<Self, PoolError> {
        match scheme_kind(url) {
            Some(DialectKind::Postgres) => Self::connect_postgres_inner(url).await,
            Some(DialectKind::Mysql) => Self::connect_mysql_inner(url).await,
            Some(DialectKind::Sqlite) => Self::connect_sqlite_inner(url).await,
            None => Err(PoolError::unsupported_scheme(url)),
        }
    }

    /// [`Self::connect`] with its own acquire timeout. That already
    /// has a bounded default (`RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS`), so use
    /// this only when one pool must differ from the rest.
    ///
    /// # Errors
    /// Same set as [`Self::connect`], plus a `Connect` error if `sqlx`
    /// times out before the database accepts the connection.
    pub async fn connect_with_timeout(url: &str, timeout: Duration) -> Result<Self, PoolError> {
        Self::connect_inner(url, timeout)
            .await
            .map_err(|f| match f {
                ConnectFail::Driver(d) => PoolError::Connect(d),
                ConnectFail::Pool(e) => e,
            })
    }

    /// [`Self::connect_with_timeout`], but a failure comes back as a bare
    /// [`ConnectDiagnosis`], even for a bad scheme.
    ///
    /// Use this when the caller needs to branch on the kind of
    /// fault, as a tenant pre-flight check or an operator console
    /// showing per-fault advice does.
    ///
    /// # Errors
    /// A `ConnectDiagnosis` naming the fault, the endpoint tried (with
    /// the password removed) and the driver's own message.
    pub async fn connect_diagnosed(url: &str, timeout: Duration) -> Result<Self, ConnectDiagnosis> {
        Self::connect_inner(url, timeout)
            .await
            .map_err(|f| match f {
                ConnectFail::Driver(d) => d,
                // Operators read this, so no Cargo advice and no raw
                // URL, which can carry a password.
                ConnectFail::Pool(PoolError::FeatureNotEnabled { scheme, .. }) => {
                    ConnectDiagnosis::new(
                        ConnectFault::Other,
                        url,
                        format!("this server cannot connect to {scheme} databases"),
                    )
                }
                ConnectFail::Pool(PoolError::UnsupportedScheme(_)) => ConnectDiagnosis::new(
                    ConnectFault::Other,
                    url,
                    "not a postgres://, mysql:// or sqlite: URL",
                ),
                ConnectFail::Pool(e) => {
                    ConnectDiagnosis::new(ConnectFault::Other, url, e.to_string())
                }
            })
    }

    /// The only place the scheme dispatch lives. It keeps a driver
    /// failure and a scheme failure apart, so each public wrapper can
    /// return the shape it promises.
    async fn connect_inner(url: &str, timeout: Duration) -> Result<Self, ConnectFail> {
        // Not tuned beyond the caller's timeout. This path serves
        // one-shot probes, which open a pool, ask whether the
        // database answers and close it. Applying the app's sizing
        // would open `min_connections` connections for nothing.
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        match scheme.as_str() {
            #[cfg(feature = "postgres")]
            "postgres" | "postgresql" => {
                let pool = PgPoolOptions::new()
                    .acquire_timeout(timeout)
                    .connect(url)
                    .await
                    .map_err(|e| ConnectFail::Driver(ConnectDiagnosis::of(url, &e)))?;
                Ok(Self::Postgres(pool))
            }
            #[cfg(not(feature = "postgres"))]
            "postgres" | "postgresql" => Err(ConnectFail::Pool(PoolError::FeatureNotEnabled {
                scheme: "postgres",
                feature: "postgres",
            })),
            #[cfg(feature = "mysql")]
            "mysql" => {
                let diagnose = |e: sqlx::Error| ConnectFail::Driver(ConnectDiagnosis::of(url, &e));
                let pool = MySqlPoolOptions::new()
                    .acquire_timeout(timeout)
                    .connect_with(mysql_connect_options(url).map_err(diagnose)?)
                    .await
                    .map_err(diagnose)?;
                Ok(Self::Mysql(pool))
            }
            #[cfg(not(feature = "mysql"))]
            "mysql" => Err(ConnectFail::Pool(PoolError::FeatureNotEnabled {
                scheme: "mysql",
                feature: "mysql",
            })),
            #[cfg(feature = "sqlite")]
            "sqlite" => {
                let opts = sqlite_connect_options(url)
                    .map_err(|e| ConnectFail::Driver(ConnectDiagnosis::of(url, &e)))?;
                let pool = SqlitePoolOptions::new()
                    .acquire_timeout(timeout)
                    .connect_with(opts)
                    .await
                    .map_err(|e| ConnectFail::Driver(ConnectDiagnosis::of(url, &e)))?;
                Ok(Self::Sqlite(pool))
            }
            #[cfg(not(feature = "sqlite"))]
            "sqlite" => Err(ConnectFail::Pool(PoolError::FeatureNotEnabled {
                scheme: "sqlite",
                feature: "sqlite",
            })),
            _ => Err(ConnectFail::Pool(PoolError::unsupported_scheme(url))),
        }
    }

    /// A one-connection admin pool on the server behind `url`, for
    /// database and login DDL. `database: None` picks the maintenance
    /// target: Postgres' `postgres` database, no database on MySQL.
    /// Each connection first runs [`Dialect::admin_session_sql`]. Statement
    /// logging is off: login DDL carries passwords.
    ///
    /// # Errors
    /// A [`ConnectDiagnosis`]; SQLite and unknown schemes are refused.
    pub async fn connect_admin(
        url: &str,
        database: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, ConnectDiagnosis> {
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let _ = (database, timeout);
        let refuse = |detail: &str| ConnectDiagnosis::new(ConnectFault::Other, url, detail);
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        match scheme.as_str() {
            #[cfg(feature = "postgres")]
            "postgres" | "postgresql" => {
                let opts =
                    admin_pg_options(url, database).map_err(|e| ConnectDiagnosis::of(url, &e))?;
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(timeout)
                    .connect_with(opts)
                    .await
                    .map_err(|e| ConnectDiagnosis::of(url, &e))?;
                Ok(Self::Postgres(pool))
            }
            #[cfg(feature = "mysql")]
            "mysql" => {
                let opts = admin_mysql_options(url, database)
                    .map_err(|e| ConnectDiagnosis::of(url, &e))?;
                let setup = super::mysql::MySql.admin_session_sql();
                let pool = MySqlPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(timeout)
                    .after_connect(move |conn| {
                        Box::pin(async move {
                            if let Some(sql) = setup {
                                sqlx::Executor::execute(conn, sql).await?;
                            }
                            Ok(())
                        })
                    })
                    .connect_with(opts)
                    .await
                    .map_err(|e| ConnectDiagnosis::of(url, &e))?;
                Ok(Self::Mysql(pool))
            }
            "sqlite" => Err(refuse("a SQLite database has no server to administer")),
            _ => Err(refuse(
                "not a postgres:// or mysql:// URL this server can reach",
            )),
        }
    }

    /// A one-connection pool on this pool's server and database, logging
    /// in as `user`: the same TLS and host settings, no URL round trip.
    ///
    /// # Errors
    /// The driver's connect error; SQLite has no logins.
    #[cfg(feature = "tenancy")]
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))] // schema mode only, for now
    pub(crate) async fn connect_as(
        &self,
        user: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<Self, sqlx::Error> {
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let _ = (user, password, timeout);
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(p) => {
                let opts = (*p.connect_options()).clone();
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(timeout)
                    .connect_with(opts.username(user).password(password))
                    .await?;
                Ok(Self::Postgres(pool))
            }
            #[cfg(feature = "mysql")]
            Self::Mysql(p) => {
                let opts = (*p.connect_options()).clone();
                let pool = MySqlPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(timeout)
                    .connect_with(opts.username(user).password(password))
                    .await?;
                Ok(Self::Mysql(pool))
            }
            #[cfg(feature = "sqlite")]
            Self::Sqlite(_) => Err(sqlx::Error::Configuration(
                "a SQLite database has no logins".into(),
            )),
        }
    }

    /// This pool's login and database at another address: one connection,
    /// opened on first use. `None` on SQLite.
    #[cfg(feature = "tenancy")]
    pub(crate) fn at_address(&self, host: &str, port: u16, timeout: Duration) -> Option<Self> {
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let _ = (host, port, timeout);
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(p) => {
                let opts = (*p.connect_options()).clone();
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(timeout)
                    .connect_lazy_with(opts.host(host).port(port));
                Some(Self::Postgres(pool))
            }
            #[cfg(feature = "mysql")]
            Self::Mysql(p) => {
                let opts = (*p.connect_options()).clone();
                let pool = MySqlPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(timeout)
                    .connect_lazy_with(opts.host(host).port(port));
                Some(Self::Mysql(pool))
            }
            #[cfg(feature = "sqlite")]
            Self::Sqlite(_) => None,
        }
    }

    /// Read connection details from environment variables and connect.
    /// See [`crate::env::database_url_from_env`] for the var resolution
    /// order: a complete set of `DB_DRIVER` / `DB_HOST` / `DB_PORT` /
    /// `DB_USER` / `DB_PASSWORD` / `DB_NAME` / `DB_PARAMS`, else
    /// `DATABASE_URL`.
    ///
    /// # Errors
    /// [`PoolError::Env`] when the env-var pass fails (missing required
    /// vars or unsupported driver), plus the same set as [`Self::connect`].
    pub async fn connect_from_env() -> Result<Self, PoolError> {
        let url = database_url_from_env()?;
        Self::connect(&url).await
    }

    /// [`Self::connect`] without dialling: the pool connects on the
    /// first query. `manage::Cli` uses it for commands that may never
    /// touch the database, so printing help opens no socket.
    ///
    /// # Errors
    /// As [`Self::connect`].
    pub fn connect_lazy(url: &str) -> Result<Self, PoolError> {
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        match scheme.as_str() {
            #[cfg(feature = "postgres")]
            "postgres" | "postgresql" => Ok(Self::Postgres(Self::connect_postgres_lazy(url)?)),
            #[cfg(not(feature = "postgres"))]
            "postgres" | "postgresql" => Err(PoolError::FeatureNotEnabled {
                scheme: "postgres",
                feature: "postgres",
            }),
            #[cfg(feature = "mysql")]
            "mysql" => Ok(Self::Mysql(Self::connect_mysql_lazy(url)?)),
            #[cfg(not(feature = "mysql"))]
            "mysql" => Err(PoolError::FeatureNotEnabled {
                scheme: "mysql",
                feature: "mysql",
            }),
            #[cfg(feature = "sqlite")]
            "sqlite" => Ok(Self::Sqlite(Self::connect_sqlite_lazy(url)?)),
            #[cfg(not(feature = "sqlite"))]
            "sqlite" => Err(PoolError::FeatureNotEnabled {
                scheme: "sqlite",
                feature: "sqlite",
            }),
            _ => Err(PoolError::unsupported_scheme(url)),
        }
    }

    /// Close the pool, waiting for its connections to be released.
    ///
    /// Dropping a pool schedules the close but does not wait, so a
    /// short-lived pool such as a connection probe can outlive the
    /// code that made it and keep a socket open. Call this when you
    /// are done with the pool and the release must have happened
    /// before you return.
    pub async fn close(&self) {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(p) => p.close().await,
            #[cfg(feature = "mysql")]
            Self::Mysql(p) => p.close().await,
            #[cfg(feature = "sqlite")]
            Self::Sqlite(p) => p.close().await,
        }
    }

    /// Compile with this pool's schema names (`schema = "…"`).
    pub(crate) fn render<R>(&self, f: impl FnOnce(&'static dyn Dialect) -> R) -> R {
        let d = self.dialect();
        super::schema_alias::render_on(self, || f(d))
    }

    /// The [`Dialect`] for this pool's backend. Use it to ask about
    /// identifier quoting, placeholder shape and the rest without
    /// caring which backend is underneath.
    #[must_use]
    pub fn dialect(&self) -> &'static dyn Dialect {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => super::postgres::DIALECT,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => super::mysql::DIALECT,
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(_) => sqlite::DIALECT,
        }
    }

    /// [`DbPool::too_small_for`](super::DbPool::too_small_for) of the pool inside.
    #[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
    pub(crate) fn too_small_for(&self, cores: usize) -> Option<(usize, usize)> {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => p.too_small_for(cores),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => p.too_small_for(cores),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => p.too_small_for(cores),
        }
    }

    /// Every connection is open and checked out: the next query waits.
    #[cfg(feature = "_http_layers")]
    #[must_use]
    pub(crate) fn is_saturated(&self) -> bool {
        fn full<DB: sqlx::Database>(p: &super::DbPool<DB>) -> bool {
            p.num_idle() == 0 && p.size() >= p.options().get_max_connections()
        }
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => full(p),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => full(p),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => full(p),
        }
    }

    /// The backend's short name, for logs and `manage` output. The
    /// same as `pool.dialect().name()`.
    #[must_use]
    pub fn backend_name(&self) -> &'static str {
        self.dialect().name()
    }

    /// A stable hash of **which database this pool talks to**. Use it
    /// to partition any process-global cache whose rows are facts
    /// about one database.
    ///
    /// `ContentType` is the case that needs it: its `id` comes from
    /// that database's own sequence, so the same natural key is a
    /// different number in every tenant. A cache keyed on the natural
    /// key alone would hand one tenant another's id.
    ///
    /// **On Postgres the hash includes the connect options, and that
    /// part is load-bearing.** Schema-mode tenants share one host,
    /// port and database, and differ only in their `search_path`.
    /// Hashing the connection details alone would collide across all
    /// of them. A pool that sets `search_path` with an `after_connect`
    /// `SET` is told apart only if it was tagged with its schema.
    ///
    /// Two pools to the same database hash the same, which is what a
    /// cache wants. Cheap enough for a hot path.
    #[must_use]
    pub fn scope_key(&self) -> u64 {
        use std::hash::Hash;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.backend_name().hash(&mut h);
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => {
                let o = p.connect_options();
                hash_pg_dial_host(&o, &mut h);
                o.get_port().hash(&mut h);
                o.get_database().hash(&mut h);
                o.get_options().hash(&mut h);
                schema_scope(&o).hash(&mut h);
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => {
                let o = p.connect_options();
                o.get_host().hash(&mut h);
                o.get_port().hash(&mut h);
                o.get_database().hash(&mut h);
            }
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => {
                let o = p.connect_options();
                o.get_filename().hash(&mut h);
            }
        }
        h.finish()
    }

    /// What tells this pool's schema apart within its database, the same
    /// in every process: the connect options and the tagged schema.
    #[cfg(all(feature = "postgres", feature = "sse"))]
    pub(crate) fn pg_schema_scope(pg: &PgPool) -> String {
        let o = pg.connect_options();
        let options = o.get_options().unwrap_or_default();
        // A `search_path` option already tells the schema apart: the tag part
        // stays empty there, as before tenant pools were tagged.
        let tag = if options.contains("search_path") {
            None
        } else {
            schema_scope(&o)
        };
        format!("{options}|{}", tag.unwrap_or_default())
    }

    /// Borrow as a [`PgPool`](super::PgPool) for code that needs Postgres
    /// itself: it runs sqlx queries, and `acquire()` hands out a connection
    /// that derefs to `&mut sqlx::PgConnection`. `None` on any other backend.
    #[must_use]
    #[cfg(feature = "postgres")]
    pub fn as_postgres(&self) -> Option<&PgPool> {
        match self {
            Pool::Postgres(p) => Some(p),
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => None,
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(_) => None,
        }
    }

    /// Borrow as a `MySqlPool`. [`Self::as_postgres`] for MySQL.
    #[must_use]
    #[cfg(feature = "mysql")]
    pub fn as_mysql(&self) -> Option<&MySqlPool> {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => None,
            Pool::Mysql(p) => Some(p),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(_) => None,
        }
    }

    /// Borrow as a `SqlitePool`. [`Self::as_postgres`] for SQLite.
    #[must_use]
    #[cfg(feature = "sqlite")]
    pub fn as_sqlite(&self) -> Option<&SqlitePool> {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => None,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => None,
            Pool::Sqlite(p) => Some(p),
        }
    }

    // ---- typed constructors ----
    //
    // These are the only places a backend pool is built; everything
    // else routes through them. That is what makes `tuned`
    // work: one edit reaches every pool in the process.
    //
    // They are public because some callers need the typed pool —
    // `TenantPools<DB>` takes `DbPool<DB>`, not the enum — and would
    // otherwise skip every option the framework applies.

    /// Connect to Postgres and return the typed pool.
    ///
    /// Prefer [`Self::connect`] unless you need the typed pool itself.
    /// Use this over `PgPool::connect`, which applies none of the
    /// framework's pool options.
    ///
    /// # Errors
    /// As [`Self::connect`].
    #[cfg(feature = "postgres")]
    pub async fn connect_postgres(url: &str) -> Result<PgPool, PoolError> {
        tuned(PgPoolOptions::new())
            .connect(url)
            .await
            .map_err(|e| PoolError::Connect(ConnectDiagnosis::of(url, &e)))
    }

    /// [`Self::connect_postgres`] without dialling: the pool connects
    /// on first use. For commands that may never touch the database.
    ///
    /// # Errors
    /// As [`Self::connect`].
    #[cfg(feature = "postgres")]
    pub fn connect_postgres_lazy(url: &str) -> Result<PgPool, PoolError> {
        tuned(PgPoolOptions::new())
            .connect_lazy(url)
            .map_err(|e| PoolError::Connect(ConnectDiagnosis::of(url, &e)))
    }

    /// Connect to MySQL. [`Self::connect_postgres`] for MySQL.
    ///
    /// # Errors
    /// As [`Self::connect`].
    #[cfg(feature = "mysql")]
    pub async fn connect_mysql(url: &str) -> Result<MySqlPool, PoolError> {
        let diagnose = |e: sqlx::Error| PoolError::Connect(ConnectDiagnosis::of(url, &e));
        tuned(MySqlPoolOptions::new())
            .connect_with(mysql_connect_options(url).map_err(diagnose)?)
            .await
            .map_err(diagnose)
    }

    /// [`Self::connect_mysql`] without dialling.
    ///
    /// # Errors
    /// As [`Self::connect`].
    #[cfg(feature = "mysql")]
    pub fn connect_mysql_lazy(url: &str) -> Result<MySqlPool, PoolError> {
        let opts = mysql_connect_options(url)
            .map_err(|e| PoolError::Connect(ConnectDiagnosis::of(url, &e)))?;
        Ok(tuned(MySqlPoolOptions::new()).connect_lazy_with(opts))
    }

    /// Connect to SQLite. This also applies the framework's pragmas
    /// through `sqlite_connect_options`: WAL for a file-backed
    /// database, and `?mode=rwc` so a missing file is created.
    ///
    /// # Errors
    /// As [`Self::connect`].
    #[cfg(feature = "sqlite")]
    pub async fn connect_sqlite(url: &str) -> Result<SqlitePool, PoolError> {
        let opts = sqlite_connect_options(url)
            .map_err(|e| PoolError::Connect(ConnectDiagnosis::of(url, &e)))?;
        tuned(SqlitePoolOptions::new())
            .connect_with(opts)
            .await
            .map_err(|e| PoolError::Connect(ConnectDiagnosis::of(url, &e)))
    }

    /// [`Self::connect_sqlite`] without dialling.
    ///
    /// # Errors
    /// As [`Self::connect`].
    #[cfg(feature = "sqlite")]
    pub fn connect_sqlite_lazy(url: &str) -> Result<SqlitePool, PoolError> {
        let opts = sqlite_connect_options(url)
            .map_err(|e| PoolError::Connect(ConnectDiagnosis::of(url, &e)))?;
        Ok(tuned(SqlitePoolOptions::new()).connect_lazy_with(opts))
    }

    // ---- internal connect helpers ----

    #[cfg(feature = "postgres")]
    async fn connect_postgres_inner(url: &str) -> Result<Self, PoolError> {
        Ok(Self::Postgres(Self::connect_postgres(url).await?))
    }

    #[cfg(not(feature = "postgres"))]
    async fn connect_postgres_inner(_url: &str) -> Result<Self, PoolError> {
        Err(PoolError::FeatureNotEnabled {
            scheme: "postgres",
            feature: "postgres",
        })
    }

    #[cfg(feature = "mysql")]
    async fn connect_mysql_inner(url: &str) -> Result<Self, PoolError> {
        Ok(Self::Mysql(Self::connect_mysql(url).await?))
    }

    // Async so the call site looks the same with the feature off.
    #[cfg(not(feature = "mysql"))]
    #[allow(clippy::unused_async)]
    async fn connect_mysql_inner(_url: &str) -> Result<Self, PoolError> {
        Err(PoolError::FeatureNotEnabled {
            scheme: "mysql",
            feature: "mysql",
        })
    }

    #[cfg(feature = "sqlite")]
    async fn connect_sqlite_inner(url: &str) -> Result<Self, PoolError> {
        // sqlx accepts several SQLite URL forms:
        //   `sqlite::memory:`             anonymous in-memory
        //   `sqlite:./path.db`            relative path
        //   `sqlite:///abs/path.db`       absolute path
        //   `sqlite:?mode=memory&cache=shared`
        //
        // `sqlite_connect_options` creates a missing file, turns on
        // foreign keys, sets a 5s busy timeout, and uses WAL for a
        // file-backed database.
        Ok(Self::Sqlite(Self::connect_sqlite(url).await?))
    }

    #[cfg(not(feature = "sqlite"))]
    #[allow(clippy::unused_async)]
    async fn connect_sqlite_inner(_url: &str) -> Result<Self, PoolError> {
        Err(PoolError::FeatureNotEnabled {
            scheme: "sqlite",
            feature: "sqlite",
        })
    }
}

/// Env override for the pool acquire timeout, in seconds.
pub const ACQUIRE_TIMEOUT_ENV: &str = "RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS";

/// How many seconds a request waits for a pooled connection.
///
/// sqlx would wait 30s, which suits a batch tool, not a web server:
/// an unreachable database would pin a worker for half a minute per
/// request, so one database's outage saturates the whole server.
/// Five seconds is still plenty for a busy but healthy pool.
const ACQUIRE_TIMEOUT_DEFAULT_SECS: u64 = 5;

/// With the checkout ping off, a connection idle this long is still
/// pinged: under the 4 min idle cut of common load balancers.
const IDLE_PING_DEFAULT_SECS: u64 = 30;

/// Env overrides for the rest of the pool settings, so a deploy can
/// retune a pool without a config change. See [`ACQUIRE_TIMEOUT_ENV`].
pub const MAX_CONNECTIONS_ENV: &str = "RUSTANGO_DB_MAX_CONNECTIONS";
/// See [`MAX_CONNECTIONS_ENV`].
pub const MIN_CONNECTIONS_ENV: &str = "RUSTANGO_DB_MIN_CONNECTIONS";
/// See [`MAX_CONNECTIONS_ENV`].
pub const IDLE_TIMEOUT_ENV: &str = "RUSTANGO_DB_IDLE_TIMEOUT_SECS";
/// See [`MAX_CONNECTIONS_ENV`].
pub const MAX_LIFETIME_ENV: &str = "RUSTANGO_DB_MAX_LIFETIME_SECS";
/// `true`/`false` (also `1`/`0`, `on`/`off`). See [`PoolTuning::test_before_acquire`].
pub const TEST_BEFORE_ACQUIRE_ENV: &str = "RUSTANGO_DB_TEST_BEFORE_ACQUIRE";
/// See [`PoolTuning::idle_ping_after`].
pub const IDLE_PING_ENV: &str = "RUSTANGO_DB_IDLE_PING_SECS";
/// `off`, `normal`, `full` or `extra`. See [`PoolTuning::sqlite_synchronous`].
pub const SQLITE_SYNCHRONOUS_ENV: &str = "RUSTANGO_DB_SQLITE_SYNCHRONOUS";
/// `true`/`false`. See [`PoolTuning::sqlite_memory_stats`].
pub const SQLITE_MEMORY_STATS_ENV: &str = "RUSTANGO_DB_SQLITE_MEMORY_STATS";
/// Milliseconds, `0` = off. See [`PoolTuning::sqlite_checkpoint`].
pub const SQLITE_CHECKPOINT_ENV: &str = "RUSTANGO_DB_SQLITE_CHECKPOINT_MS";

/// How every pool this process opens is sized and timed.
///
/// `None` means "leave sqlx's default alone", not zero.
///
/// [`configure_pools`] installs it once at boot from `[database]`,
/// and every [`Pool`] constructor reads it.
///
/// Build one from the default and assign; a struct literal does not
/// compile outside rustango, so a new field never breaks yours:
///
/// ```
/// let mut t = rustango::sql::PoolTuning::default();
/// t.max_connections = Some(20);
/// rustango::sql::configure_pools(t);
/// ```
///
/// ```compile_fail
/// let _ = rustango::sql::PoolTuning {
///     max_connections: Some(20),
///     min_connections: None,
///     acquire_timeout: None,
///     idle_timeout: None,
///     max_lifetime: None,
/// };
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolTuning {
    /// Most connections to keep. sqlx's 10 is usually too few for a
    /// web server and far too many for SQLite.
    pub max_connections: Option<u32>,
    /// Connections held open while idle. sqlx keeps none, so the
    /// first request after a quiet spell pays for a new connection.
    pub min_connections: Option<u32>,
    /// How long a caller waits for a connection, whether dialling a
    /// new one or queueing for a free one. Default 5 s.
    pub acquire_timeout: Option<Duration>,
    /// Close a connection idle this long. This guards against the
    /// other end dropping it first, which shows up as a broken
    /// connection on some later request.
    pub idle_timeout: Option<Duration>,
    /// Close a connection this old, however busy. Without it, a pool
    /// can keep connections to a server that has failed over, or
    /// with credentials that have since been revoked.
    pub max_lifetime: Option<Duration>,
    /// Ping each connection before handing it out. Off by default: it
    /// costs a round trip per checkout (8–16% of request CPU).
    /// Without it only connections idle past [`Self::idle_ping_after`]
    /// are pinged; `idle_timeout` and `max_lifetime` (sqlx defaults 10
    /// and 30 min) still recycle old connections.
    pub test_before_acquire: bool,
    /// With `test_before_acquire` off, ping a connection idle at least
    /// this long before handing it out. `None` means 30 s.
    pub idle_ping_after: Option<Duration>,
    /// SQLite `synchronous` pragma. `None` means `Normal` under WAL (a power
    /// cut can lose the last commits, a crash cannot) and SQLite's `Full` otherwise.
    pub sqlite_synchronous: Option<SqliteSynchronous>,
    /// Keep SQLite's memory statistics on. Off by default, set by [`configure_pools`]
    /// or the first SQLite open: every SQLite allocation then skips one process-wide lock.
    pub sqlite_memory_stats: bool,
    /// How often a file-backed SQLite pool checkpoints its WAL. `None` means
    /// every second; without it sustained writes grow the WAL without bound.
    pub sqlite_checkpoint: Option<SqliteCheckpoint>,
}

/// The WAL checkpoint a file-backed SQLite pool runs in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SqliteCheckpoint {
    /// Look at the WAL this often: copy it past 4 MB, truncate it past 64 MB.
    Every(Duration),
    /// No background checkpoint: only SQLite's own, which cannot reset a busy WAL.
    Off,
}

impl SqliteCheckpoint {
    /// From milliseconds, `0` meaning [`Self::Off`]: the `[database]` and env form.
    #[must_use]
    pub fn from_millis(ms: u64) -> Self {
        if ms == 0 {
            Self::Off
        } else {
            Self::Every(Duration::from_millis(ms))
        }
    }

    /// The period in force, `None` when off.
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    pub(crate) fn period(setting: Option<Self>) -> Option<Duration> {
        match setting.unwrap_or(Self::Every(Duration::from_secs(1))) {
            Self::Every(d) if !d.is_zero() => Some(d),
            _ => None,
        }
    }
}

/// SQLite's `synchronous` pragma: how often a commit waits for `fsync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SqliteSynchronous {
    /// Never fsync: an OS crash or power cut can corrupt the database.
    Off,
    /// Under WAL, fsync at checkpoints only: a power cut can lose the last commits.
    Normal,
    /// Fsync every commit.
    Full,
    /// `Full`, plus fsync the directory after a rollback journal is deleted.
    Extra,
}

/// Read as the environment variable is, in any letter case.
impl<'de> serde::Deserialize<'de> for SqliteSynchronous {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let s = String::deserialize(d)?;
        let known = &["off", "normal", "full", "extra"];
        s.parse().map_err(|()| D::Error::unknown_variant(&s, known))
    }
}

impl FromStr for SqliteSynchronous {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "normal" => Ok(Self::Normal),
            "full" => Ok(Self::Full),
            "extra" => Ok(Self::Extra),
            _ => Err(()),
        }
    }
}

#[cfg(feature = "sqlite")]
impl From<SqliteSynchronous> for sqlx::sqlite::SqliteSynchronous {
    fn from(s: SqliteSynchronous) -> Self {
        match s {
            SqliteSynchronous::Off => Self::Off,
            SqliteSynchronous::Normal => Self::Normal,
            SqliteSynchronous::Full => Self::Full,
            SqliteSynchronous::Extra => Self::Extra,
        }
    }
}

static TUNING: OnceLock<PoolTuning> = OnceLock::new();

/// Pools opened before anything called [`configure_pools`].
///
/// They ran on env-only tuning, and the count is the only way the
/// operator who configured `[database]` finds out.
static POOLS_BEFORE_CONFIG: AtomicUsize = AtomicUsize::new(0);

/// Install the pool tuning for this process. **The first call
/// wins**, so a library cannot retune an application's pools.
/// Returns `false` when tuning was already set.
///
/// Env vars beat the values passed here, so a deploy can override
/// without a config change.
///
/// With `sqlite`, the first call also turns SQLite's memory statistics off
/// (unless [`PoolTuning::sqlite_memory_stats`]). If rustango opened SQLite
/// first, that open already applied the env-only default.
pub fn configure_pools(from_settings: PoolTuning) -> bool {
    let merged = merge_env_over(from_settings);
    let installed = TUNING.set(merged).is_ok();
    #[cfg(feature = "sqlite")]
    if installed {
        sqlite_memstatus::apply_once(merged.sqlite_memory_stats);
    }
    let missed = POOLS_BEFORE_CONFIG.load(atomic::Ordering::Relaxed);
    if installed && missed > 0 {
        tracing::warn!(
            target: "rustango::sql",
            pools = missed,
            "{missed} database pool(s) were opened before settings were applied \
             and are running on environment defaults — move `.with_settings(…)` \
             ahead of any pool construction"
        );
    }
    installed
}

/// The tuning in force.
///
/// **Reading must never seal the cell.** An earlier cut used
/// `get_or_init`, which meant any pool opened before `with_settings` —
/// an app connecting in `main()`, a second test in the same binary —
/// permanently froze env-only tuning for the whole process, silently.
/// Now a read falls back without writing, and notes that it happened.
pub(crate) fn tuning() -> PoolTuning {
    match TUNING.get() {
        Some(t) => *t,
        None => {
            POOLS_BEFORE_CONFIG.fetch_add(1, atomic::Ordering::Relaxed);
            merge_env_over(PoolTuning::default())
        }
    }
}

/// [`tuning`] for one setting of an already counted pool: never counts.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) fn current_tuning() -> PoolTuning {
    TUNING
        .get()
        .copied()
        .unwrap_or_else(|| merge_env_over(PoolTuning::default()))
}

/// Overlay the env vars onto `base`, warning about values that do not
/// parse rather than failing a boot over a typo'd knob.
fn merge_env_over(base: PoolTuning) -> PoolTuning {
    let base = PoolTuning {
        max_connections: nonzero(base.max_connections, "max_connections"),
        acquire_timeout: nonzero(base.acquire_timeout, "acquire_timeout"),
        idle_timeout: nonzero(base.idle_timeout, "idle_timeout"),
        max_lifetime: nonzero(base.max_lifetime, "max_lifetime"),
        ..base
    };
    PoolTuning {
        max_connections: parse_env(MAX_CONNECTIONS_ENV).or(base.max_connections),
        min_connections: parse_env(MIN_CONNECTIONS_ENV).or(base.min_connections),
        // The only setting with a rustango default, so never `None`.
        acquire_timeout: Some(
            env_secs(ACQUIRE_TIMEOUT_ENV)
                .or(base.acquire_timeout)
                .unwrap_or_else(|| Duration::from_secs(ACQUIRE_TIMEOUT_DEFAULT_SECS)),
        ),
        idle_timeout: env_secs(IDLE_TIMEOUT_ENV).or(base.idle_timeout),
        max_lifetime: env_secs(MAX_LIFETIME_ENV).or(base.max_lifetime),
        test_before_acquire: env_bool(TEST_BEFORE_ACQUIRE_ENV).unwrap_or(base.test_before_acquire),
        idle_ping_after: env_secs(IDLE_PING_ENV).or(base.idle_ping_after),
        sqlite_synchronous: env_sqlite_synchronous().or(base.sqlite_synchronous),
        sqlite_memory_stats: env_bool(SQLITE_MEMORY_STATS_ENV).unwrap_or(base.sqlite_memory_stats),
        sqlite_checkpoint: env_checkpoint().or(base.sqlite_checkpoint),
    }
}

/// Milliseconds, `0` for off; junk is ignored with a warning.
fn env_checkpoint() -> Option<SqliteCheckpoint> {
    let raw = env::var(SQLITE_CHECKPOINT_ENV).ok()?;
    let parsed = raw.trim().parse().ok().map(SqliteCheckpoint::from_millis);
    if parsed.is_none() {
        tracing::warn!(
            target: "rustango::sql",
            value = %raw,
            "{SQLITE_CHECKPOINT_ENV} must be a whole number of milliseconds (0 = off); ignoring it"
        );
    }
    parsed
}

fn env_sqlite_synchronous() -> Option<SqliteSynchronous> {
    let raw = env::var(SQLITE_SYNCHRONOUS_ENV).ok()?;
    let parsed = raw.parse().ok();
    if parsed.is_none() {
        tracing::warn!(
            target: "rustango::sql",
            value = %raw,
            "{SQLITE_SYNCHRONOUS_ENV} must be off, normal, full or extra; ignoring it"
        );
    }
    parsed
}

/// `v` unless it is zero, which [`parse_env`] also refuses: a zero bound
/// fails every query, so it falls back to the default with a warning.
fn nonzero<T: PartialEq + Default>(v: Option<T>, field: &str) -> Option<T> {
    match v {
        Some(z) if z == T::default() => {
            tracing::warn!(
                target: "rustango::sql",
                "pool {field} = 0 ([database] pool_* setting) is not a usable bound; ignoring it"
            );
            None
        }
        v => v,
    }
}

/// A boolean from `key`, warning about and ignoring anything else.
fn env_bool(key: &str) -> Option<bool> {
    let raw = env::var(key).ok()?;
    let flag = crate::env::parse_flag(&raw);
    if flag.is_none() {
        tracing::warn!(
            target: "rustango::sql",
            value = %raw,
            "{key} must be true or false; ignoring it"
        );
    }
    flag
}

fn env_secs(key: &str) -> Option<Duration> {
    parse_env::<u64>(key).map(Duration::from_secs)
}

/// Parse a positive whole number from `key`, warning about and
/// ignoring anything else. Zero is rejected: these are all bounds,
/// and a bound of zero is a mistake.
fn parse_env<T: FromStr + PartialEq + Default>(key: &str) -> Option<T> {
    let raw = env::var(key).ok()?;
    match raw.trim().parse::<T>() {
        Ok(v) if v != T::default() => Some(v),
        _ => {
            tracing::warn!(
                target: "rustango::sql",
                value = %raw,
                "{key} must be a positive whole number; ignoring it"
            );
            None
        }
    }
}

/// `url` with its database path removed, query kept: sqlx's MySQL
/// options cannot unset a database once parsed.
#[cfg(feature = "mysql")]
fn without_database(url: &str) -> String {
    let (head, rest) = match super::connect_diagnosis::split_userinfo(url) {
        Some((scheme, userinfo, rest)) => (format!("{scheme}://{userinfo}@"), rest),
        None => match url.split_once("://") {
            Some((scheme, rest)) => (format!("{scheme}://"), rest),
            None => return url.to_owned(),
        },
    };
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let host = path.split('/').next().unwrap_or(path);
    match query {
        Some(q) => format!("{head}{host}?{q}"),
        None => format!("{head}{host}"),
    }
}

/// A one-connection sqlx pool on `pg`'s options and hook: sqlx opens a
/// `PgListener` only from its own pool, which it also reconnects through.
#[cfg(all(feature = "postgres", feature = "sse"))]
pub(crate) fn pg_listener_pool(pg: &PgPool) -> sqlx::PgPool {
    let mut own = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .max_lifetime(None)
        .idle_timeout(None);
    if let Some(hook) = pg.after_connect_hook() {
        own = own.after_connect(move |conn, _| hook(conn));
    }
    own.connect_lazy_with((*pg.connect_options()).clone())
}

/// The admin's Postgres options: `database`, else the maintenance one;
/// no statement is logged, not even a slow one.
#[cfg(feature = "postgres")]
fn admin_pg_options(
    url: &str,
    database: Option<&str>,
) -> Result<sqlx::postgres::PgConnectOptions, sqlx::Error> {
    use sqlx::ConnectOptions as _;
    use std::str::FromStr as _;
    Ok(sqlx::postgres::PgConnectOptions::from_str(url)?
        .database(database.unwrap_or(super::server::PG_MAINTENANCE_DATABASE))
        .disable_statement_logging())
}

/// The admin's MySQL options: `database`, else none; nothing logged.
#[cfg(feature = "mysql")]
fn admin_mysql_options(
    url: &str,
    database: Option<&str>,
) -> Result<sqlx::mysql::MySqlConnectOptions, sqlx::Error> {
    use sqlx::ConnectOptions as _;
    let mut opts = mysql_connect_options(&without_database(url))?;
    if let Some(db) = database {
        opts = opts.database(db);
    }
    Ok(opts.disable_statement_logging())
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
mod admin_options_tests {
    /// Login DDL holds passwords: neither driver may log it, slow or not.
    fn silent(debug: &str) {
        assert!(debug.contains("statements_level: Off"), "{debug}");
        assert!(debug.contains("slow_statements_level: Off"), "{debug}");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn the_postgres_admin_logs_no_statement() {
        let opts = super::admin_pg_options("postgres://a:b@h/x", None).unwrap();
        silent(&format!("{opts:?}"));
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn the_mysql_admin_logs_no_statement() {
        let opts = super::admin_mysql_options("mysql://a:b@h/x", Some("y")).unwrap();
        silent(&format!("{opts:?}"));
    }
}

#[cfg(all(test, feature = "mysql"))]
mod without_database_tests {
    use super::without_database;

    #[test]
    fn drops_only_the_path() {
        assert_eq!(
            without_database("mysql://u:p/w@h:3306/db?ssl-mode=required"),
            "mysql://u:p/w@h:3306?ssl-mode=required"
        );
        assert_eq!(without_database("mysql://h/db"), "mysql://h");
        assert_eq!(without_database("mysql://u@h"), "mysql://u@h");
    }
}

/// The connection collation sqlx 0.8 sent with `SET NAMES`. sqlx 0.9 sends
/// none, which leaves the server's default (`utf8mb4_0900_ai_ci` on MySQL 8).
#[cfg(feature = "mysql")]
const MYSQL_CONNECTION_COLLATION: &str = "utf8mb4_unicode_ci";

/// MySQL options from `url`, with [`MYSQL_CONNECTION_COLLATION`] unless the
/// URL names a `collation` or a charset other than utf8mb4 (that keeps its default). Every MySQL pool the crate builds goes through it.
///
/// # Errors
/// The driver's parse error.
#[cfg(feature = "mysql")]
pub(crate) fn mysql_connect_options(
    url: &str,
) -> Result<sqlx::mysql::MySqlConnectOptions, sqlx::Error> {
    let opts: sqlx::mysql::MySqlConnectOptions = url.parse()?;
    let utf8mb4 = opts.get_charset().eq_ignore_ascii_case("utf8mb4");
    Ok(match opts.get_collation() {
        None if utf8mb4 => opts.collation(MYSQL_CONNECTION_COLLATION),
        _ => opts,
    })
}

/// Build a `SqliteConnectOptions` with the pragmas every rustango
/// SQLite pool needs:
///
/// - `foreign_keys = ON`. SQLite leaves FK enforcement off, so
///   without this the database accepts orphaned references.
/// - `busy_timeout = 5s`, so a contended write waits instead of
///   returning `database is locked` at once.
/// - `journal_mode = WAL` for a file-backed database, so readers do
///   not block writers. Skipped for in-memory databases, where WAL
///   quietly falls back to MEMORY mode.
/// - `synchronous` from [`PoolTuning::sqlite_synchronous`], else
///   `NORMAL` under WAL: commits skip the per-commit `fsync`.
/// - `journal_size_limit` under WAL, so a reset WAL file shrinks back.
///
/// Registry and tenant pools both come through here. The first call
/// applies [`PoolTuning::sqlite_memory_stats`] unless [`configure_pools`] did.
///
/// The URL passes through `ensure_sqlite_rwc_default` first, so a
/// missing file is created on connect.
///
/// # Errors
/// The driver's error if the URL can't be parsed as a SQLite URL.
#[cfg(feature = "sqlite")]
pub(crate) fn sqlite_connect_options(
    url: &str,
) -> Result<sqlx::sqlite::SqliteConnectOptions, sqlx::Error> {
    let tuning = current_tuning();
    sqlite_memstatus::apply_once(tuning.sqlite_memory_stats);
    sqlite_options_with(url, tuning.sqlite_synchronous)
}

#[cfg(feature = "sqlite")]
fn sqlite_options_with(
    url: &str,
    sync: Option<SqliteSynchronous>,
) -> Result<sqlx::sqlite::SqliteConnectOptions, sqlx::Error> {
    let url_with_default = ensure_sqlite_rwc_default(url);
    let mut opts = sqlx::sqlite::SqliteConnectOptions::from_str(&url_with_default)?
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));
    let wal = !url_with_default.contains(":memory:") && !url_with_default.contains("mode=memory");
    if wal {
        opts = opts
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .pragma("journal_size_limit", sqlite::WAL_SIZE_LIMIT.to_string());
    }
    if let Some(s) = sync.or(wal.then_some(SqliteSynchronous::Normal)) {
        opts = opts.synchronous(s.into());
    }
    Ok(opts)
}

/// Add `?mode=rwc` to a SQLite file URL that names no mode, so a
/// missing file is created. An in-memory URL, or one that already
/// names a mode, passes through unchanged.
#[cfg(feature = "sqlite")]
fn ensure_sqlite_rwc_default(url: &str) -> String {
    // In-memory: no file to create.
    if url.contains(":memory:") || url.starts_with("sqlite::memory:") {
        return url.to_owned();
    }
    // The caller chose a mode; leave it alone.
    if url.contains("mode=") {
        return url.to_owned();
    }
    if url.contains('?') {
        format!("{url}&mode=rwc")
    } else {
        format!("{url}?mode=rwc")
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod pool_sqlite_rwc_default_tests {
    use super::ensure_sqlite_rwc_default;

    #[test]
    fn memory_url_passes_through() {
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite::memory:"),
            "sqlite::memory:"
        );
    }

    #[test]
    fn memory_query_passes_through() {
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite:?mode=memory&cache=shared"),
            "sqlite:?mode=memory&cache=shared"
        );
    }

    #[test]
    fn explicit_mode_passes_through() {
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite:./db.db?mode=ro"),
            "sqlite:./db.db?mode=ro"
        );
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite:///abs/db.db?mode=rwc"),
            "sqlite:///abs/db.db?mode=rwc"
        );
    }

    #[test]
    fn file_path_without_mode_gets_rwc() {
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite:./db.db"),
            "sqlite:./db.db?mode=rwc"
        );
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite:///abs/db.db"),
            "sqlite:///abs/db.db?mode=rwc"
        );
    }

    #[test]
    fn existing_query_gets_appended_with_amp() {
        assert_eq!(
            ensure_sqlite_rwc_default("sqlite:./db.db?cache=shared"),
            "sqlite:./db.db?cache=shared&mode=rwc"
        );
    }
}

impl fmt::Debug for Pool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => f.write_str("Pool::Postgres(<PgPool>)"),
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => f.write_str("Pool::Mysql(<MySqlPool>)"),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(_) => f.write_str("Pool::Sqlite(<SqlitePool>)"),
        }
    }
}

#[cfg(feature = "postgres")]
impl From<PgPool> for Pool {
    fn from(p: PgPool) -> Self {
        Pool::Postgres(p)
    }
}

#[cfg(feature = "mysql")]
impl From<MySqlPool> for Pool {
    fn from(p: MySqlPool) -> Self {
        Pool::Mysql(p)
    }
}

#[cfg(feature = "sqlite")]
impl From<SqlitePool> for Pool {
    fn from(p: SqlitePool) -> Self {
        Pool::Sqlite(p)
    }
}

#[cfg(test)]
mod tuning_tests {
    use super::*;

    /// The env knobs are process-global, so these serialize; every
    /// knob is cleared first and restored on drop.
    fn env_lock() -> crate::error::test_env::EnvGuard {
        let mut g = crate::error::test_env::lock();
        for k in [
            MAX_CONNECTIONS_ENV,
            MIN_CONNECTIONS_ENV,
            IDLE_TIMEOUT_ENV,
            MAX_LIFETIME_ENV,
            ACQUIRE_TIMEOUT_ENV,
            TEST_BEFORE_ACQUIRE_ENV,
            IDLE_PING_ENV,
            SQLITE_SYNCHRONOUS_ENV,
            SQLITE_MEMORY_STATS_ENV,
            SQLITE_CHECKPOINT_ENV,
        ] {
            g.remove(k);
        }
        g
    }

    /// With nothing configured, every setting stays `None` and sqlx
    /// keeps its defaults, except the acquire timeout.
    #[test]
    fn an_unconfigured_process_changes_nothing_but_the_acquire_timeout() {
        let _g = env_lock();
        let t = merge_env_over(PoolTuning::default());
        assert_eq!(t.max_connections, None);
        assert_eq!(t.min_connections, None);
        assert_eq!(t.idle_timeout, None);
        assert_eq!(t.max_lifetime, None);
        assert_eq!(
            t.acquire_timeout,
            Some(Duration::from_secs(ACQUIRE_TIMEOUT_DEFAULT_SECS))
        );
    }

    #[test]
    fn settings_are_carried_through_when_no_env_is_set() {
        let _g = env_lock();
        let from_toml = PoolTuning {
            max_connections: Some(50),
            min_connections: Some(5),
            acquire_timeout: Some(Duration::from_secs(9)),
            idle_timeout: Some(Duration::from_secs(600)),
            max_lifetime: Some(Duration::from_secs(1800)),
            test_before_acquire: true,
            idle_ping_after: Some(Duration::from_secs(45)),
            sqlite_synchronous: Some(SqliteSynchronous::Full),
            sqlite_memory_stats: true,
            sqlite_checkpoint: Some(SqliteCheckpoint::Off),
        };
        assert_eq!(merge_env_over(from_toml), from_toml);
    }

    /// The per-checkout ping is off unless asked for.
    #[test]
    fn the_acquire_ping_is_off_by_default() {
        let _g = env_lock();
        assert!(!merge_env_over(PoolTuning::default()).test_before_acquire);
    }

    #[test]
    fn the_acquire_ping_env_beats_settings_and_ignores_junk() {
        let mut g = env_lock();
        let on = PoolTuning {
            test_before_acquire: true,
            ..PoolTuning::default()
        };
        for (raw, want) in [
            ("off", false),
            ("0", false),
            ("FALSE", false),
            ("junk", true),
        ] {
            g.set(TEST_BEFORE_ACQUIRE_ENV, raw);
            assert_eq!(merge_env_over(on).test_before_acquire, want, "{raw:?}");
        }
        for raw in ["true", "1", "on", "yes"] {
            g.set(TEST_BEFORE_ACQUIRE_ENV, raw);
            assert!(
                merge_env_over(PoolTuning::default()).test_before_acquire,
                "{raw:?}"
            );
        }
    }

    /// A deploy-time override must not need a config change.
    #[test]
    fn env_wins_over_settings() {
        let mut g = env_lock();
        g.set(MAX_CONNECTIONS_ENV, "99");
        let t = merge_env_over(PoolTuning {
            max_connections: Some(50),
            ..PoolTuning::default()
        });
        assert_eq!(t.max_connections, Some(99));
    }

    /// A typo must not set a bound to zero, nor fail the boot.
    #[test]
    fn an_unparseable_or_zero_value_is_ignored_not_obeyed() {
        let mut g = env_lock();
        for bad in ["nonsense", "0", "-1", ""] {
            g.set(MAX_CONNECTIONS_ENV, bad);
            let t = merge_env_over(PoolTuning {
                max_connections: Some(20),
                ..PoolTuning::default()
            });
            assert_eq!(t.max_connections, Some(20), "{bad:?} should be ignored");
        }
    }

    /// A zero bound from `[database]` is ignored like the env's, not applied:
    /// `max_connections = 0` or a 0 s acquire timeout fails every query.
    #[test]
    fn zero_bounds_from_settings_are_ignored() {
        let _g = env_lock();
        let t = merge_env_over(PoolTuning {
            max_connections: Some(0),
            min_connections: Some(0),
            acquire_timeout: Some(Duration::ZERO),
            idle_timeout: Some(Duration::ZERO),
            max_lifetime: Some(Duration::ZERO),
            ..PoolTuning::default()
        });
        assert_eq!(t.max_connections, None);
        assert_eq!(t.min_connections, Some(0), "no idle connections is valid");
        assert_eq!(
            t.acquire_timeout,
            Some(Duration::from_secs(ACQUIRE_TIMEOUT_DEFAULT_SECS))
        );
        assert_eq!(t.idle_timeout, None);
        assert_eq!(t.max_lifetime, None);
    }

    #[test]
    fn seconds_become_durations() {
        let mut g = env_lock();
        g.set(IDLE_TIMEOUT_ENV, "300");
        g.set(IDLE_PING_ENV, "20");
        let t = merge_env_over(PoolTuning::default());
        assert_eq!(t.idle_timeout, Some(Duration::from_secs(300)));
        assert_eq!(t.idle_ping_after, Some(Duration::from_secs(20)));
    }

    #[test]
    fn the_sqlite_synchronous_env_beats_settings_and_ignores_junk() {
        let mut g = env_lock();
        let full = PoolTuning {
            sqlite_synchronous: Some(SqliteSynchronous::Full),
            ..PoolTuning::default()
        };
        g.set(SQLITE_SYNCHRONOUS_ENV, "OFF");
        assert_eq!(
            merge_env_over(full).sqlite_synchronous,
            Some(SqliteSynchronous::Off)
        );
        g.set(SQLITE_SYNCHRONOUS_ENV, "fast");
        assert_eq!(
            merge_env_over(full).sqlite_synchronous,
            Some(SqliteSynchronous::Full)
        );
    }

    #[test]
    fn the_sqlite_checkpoint_and_memory_stats_envs_parse() {
        let mut g = env_lock();
        assert_eq!(SqliteCheckpoint::period(None), Some(Duration::from_secs(1)));
        g.set(SQLITE_CHECKPOINT_ENV, "0");
        let t = merge_env_over(PoolTuning::default());
        assert_eq!(
            SqliteCheckpoint::period(t.sqlite_checkpoint),
            None,
            "0 is off"
        );
        g.set(SQLITE_CHECKPOINT_ENV, "250");
        let t = merge_env_over(PoolTuning::default());
        assert_eq!(
            SqliteCheckpoint::period(t.sqlite_checkpoint),
            Some(Duration::from_millis(250))
        );
        g.set(SQLITE_CHECKPOINT_ENV, "soon");
        assert_eq!(
            merge_env_over(PoolTuning::default()).sqlite_checkpoint,
            None
        );
        assert!(!merge_env_over(PoolTuning::default()).sqlite_memory_stats);
        g.set(SQLITE_MEMORY_STATS_ENV, "on");
        assert!(merge_env_over(PoolTuning::default()).sqlite_memory_stats);
    }

    /// The `synchronous` each connection runs with: `NORMAL` (1) under WAL unless
    /// configured, SQLite's own `FULL` (2) otherwise.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_wal_sqlite_pool_commits_with_synchronous_normal() {
        async fn level(url: &str, sync: Option<SqliteSynchronous>) -> i64 {
            let pool = crate::sql::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlite_options_with(url, sync).unwrap())
                .await
                .unwrap();
            sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let file = format!("sqlite://{}", dir.path().join("s.db").display());
        assert_eq!(level(&file, None).await, 1, "WAL default");
        assert_eq!(
            level(&file, Some(SqliteSynchronous::Full)).await,
            2,
            "override"
        );
        assert_eq!(
            level("sqlite::memory:", None).await,
            2,
            "no WAL, SQLite's default"
        );
    }

    /// The settings must reach the pool, not merely parse. A lazy
    /// pool is enough: it is built without dialling, so the options
    /// are readable with no database. It still needs a tokio runtime
    /// for the pool's reaper.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_configured_size_reaches_the_pool_itself() {
        let mut g = env_lock();
        g.set(MAX_CONNECTIONS_ENV, "37");
        g.set(MIN_CONNECTIONS_ENV, "3");
        g.set(ACQUIRE_TIMEOUT_ENV, "11");

        // Compare against the tuning in force, not the env vars just
        // set: another test may already have sealed it, and then the
        // result would depend on test order. The tests above already
        // cover the parsing; this one covers the effect.
        let expect = tuning();
        let pool = Pool::connect_sqlite_lazy("sqlite::memory:").expect("build a lazy pool");
        let opts = pool.options();

        if let Some(n) = expect.max_connections {
            assert_eq!(opts.get_max_connections(), n, "max_connections");
        }
        if let Some(n) = expect.min_connections {
            assert_eq!(opts.get_min_connections(), n, "min_connections");
        }
        assert_eq!(
            opts.get_acquire_timeout(),
            expect
                .acquire_timeout
                .unwrap_or_else(|| Duration::from_secs(ACQUIRE_TIMEOUT_DEFAULT_SECS)),
            "acquire_timeout"
        );
    }

    /// The ping setting reaches every backend's pool, and the
    /// idle and lifetime bounds that replace it as the safety net stay set.
    #[tokio::test]
    async fn the_acquire_ping_setting_reaches_every_backend() {
        let _g = env_lock();
        let want = tuning().test_before_acquire;
        let mut seen = Vec::new();
        #[cfg(feature = "postgres")]
        seen.push(
            Pool::connect_postgres_lazy("postgres://u@localhost:1/x").map(|p| {
                let o = p.options();
                (
                    o.get_test_before_acquire(),
                    o.get_idle_timeout(),
                    o.get_max_lifetime(),
                )
            }),
        );
        #[cfg(feature = "mysql")]
        seen.push(
            Pool::connect_mysql_lazy("mysql://u@localhost:1/x").map(|p| {
                let o = p.options();
                (
                    o.get_test_before_acquire(),
                    o.get_idle_timeout(),
                    o.get_max_lifetime(),
                )
            }),
        );
        #[cfg(feature = "sqlite")]
        seen.push(Pool::connect_sqlite_lazy("sqlite::memory:").map(|p| {
            let o = p.options();
            (
                o.get_test_before_acquire(),
                o.get_idle_timeout(),
                o.get_max_lifetime(),
            )
        }));
        for got in seen {
            let (ping, idle, life) = got.expect("build a lazy pool");
            assert_eq!(ping, want, "test_before_acquire");
            assert!(idle.is_some() && life.is_some(), "{idle:?} {life:?}");
        }
        // Tenant pools too.
        #[cfg(all(feature = "tenancy", feature = "sqlite"))]
        {
            let config = crate::tenancy::TenantPoolsConfig::default();
            let p = crate::tenancy::build_database_pool::<sqlx::Sqlite>(
                "t",
                "sqlite::memory:",
                &config,
                config.database_pool_min_connections,
            )
            .await
            .expect("build a tenant pool");
            assert_eq!(p.options().get_test_before_acquire(), want, "tenant pool");
        }
        #[cfg(all(feature = "tenancy", feature = "postgres"))]
        {
            let o = crate::tenancy::scoped_pool_options(&Default::default(), 3);
            assert_eq!(o.get_test_before_acquire(), want, "schema-mode tenant pool");
        }
    }

    /// Reading the tuning must not seal it. With `get_or_init`, a
    /// pool opened before `with_settings` would freeze env-only
    /// tuning for the whole process.
    #[test]
    fn reading_the_tuning_leaves_it_configurable() {
        let _g = env_lock();
        // Check that a read does not change whether the cell is set,
        // rather than its state. Another test may already have
        // called `configure_pools`, so asserting `is_none()` would
        // pass or fail by test order.
        let set_before = TUNING.get().is_some();
        let _ = tuning();
        let _ = tuning();
        assert_eq!(
            TUNING.get().is_some(),
            set_before,
            "reading the tuning changed whether it was set — with `get_or_init` a read \
             sealed the cell, so any pool built before `with_settings` silently froze \
             the whole process on environment defaults"
        );
    }
}

/// What a pool serves. Tenant pools are tagged where they are built; a
/// pool nobody tagged is not a tenant's.
// Only tenancy builds tag pools; without it every pool reads as untagged.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PoolRole {
    /// A tenant's pool, on its own schema or database.
    Tenant(TenantPlace),
    /// The registry's pool.
    Registry,
}

/// Where a tenant's rows live: the name its schema aliases resolve from.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TenantPlace {
    /// A Postgres schema-mode tenant: its schema in the registry database.
    #[cfg(feature = "postgres")]
    Schema(String),
    /// A database-mode tenant: its database.
    Database(String),
}

/// A schema-mode tenant pool's schema, from its tag.
#[cfg(feature = "_dynmodels")]
pub(crate) fn tenant_schema_of(pool: &Pool) -> Option<String> {
    pool.with_role(|r| match r {
        #[cfg(feature = "postgres")]
        Some(PoolRole::Tenant(TenantPlace::Schema(s))) => Some(s.clone()),
        _ => None,
    })
}

/// The tenant a pool belongs to, from its tag: its schema or database. No tag
/// tells a tenant's SQLite file from another, so each file counts as one.
#[cfg(feature = "_dynmodels")]
pub(crate) fn tenant_of(pool: &Pool) -> Option<String> {
    #[cfg(feature = "sqlite")]
    #[allow(irrefutable_let_patterns)]
    if let Pool::Sqlite(p) = pool {
        let options = p.connect_options();
        return Some(format!("file {}", options.get_filename().display()));
    }
    pool.with_role(|r| match r {
        #[cfg(feature = "postgres")]
        Some(PoolRole::Tenant(TenantPlace::Schema(s))) => Some(format!("schema {s}")),
        Some(PoolRole::Tenant(TenantPlace::Database(d))) => Some(format!("database {d}")),
        _ => None,
    })
}

impl TenantPlace {
    /// The schema or database name.
    pub(crate) fn name(&self) -> &str {
        match self {
            #[cfg(feature = "postgres")]
            Self::Schema(n) => n,
            Self::Database(n) => n,
        }
    }
}

/// Each tagged pool's role, keyed by the address of its shared connect
/// options (not a pool clone, which would keep it open). The `Weak` keeps
/// the address from reuse while its entry stands.
type Roles = HashMap<usize, (Weak<dyn Any + Send + Sync>, PoolRole)>;

fn roles() -> &'static RwLock<Roles> {
    static ROLES: OnceLock<RwLock<Roles>> = OnceLock::new();
    ROLES.get_or_init(Default::default)
}

fn options_key<T>(opts: &Arc<T>) -> usize {
    Arc::as_ptr(opts).addr()
}

/// Record that `pool` serves `role`; a later tag of the same pool wins.
#[cfg(feature = "tenancy")]
pub(crate) fn tag_role<DB: sqlx::Database>(pool: &super::DbPool<DB>, role: PoolRole) {
    let opts = pool.connect_options();
    let weak: Weak<dyn Any + Send + Sync> = Arc::downgrade(&opts) as Weak<_>;
    let mut roles = roles().write().unwrap_or_else(PoisonError::into_inner);
    roles.retain(|_, (w, _)| w.strong_count() > 0);
    roles.insert(options_key(&opts), (weak, role));
}

/// Tag `pool` as a database-mode tenant's: the database its options name.
/// SQLite has no schema aliases, so its pools stay untagged.
#[cfg(feature = "tenancy")]
pub(crate) fn tag_tenant_database(pool: &Pool) {
    let db = match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => p.connect_options().get_database().map(str::to_owned),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => p.connect_options().get_database().map(str::to_owned),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => None,
    };
    if let Some(db) = db {
        pool.tag(PoolRole::Tenant(TenantPlace::Database(db)));
    }
}

/// `f` of the role `opts`' pool was tagged with, under the lock: no clone.
fn with_role_of<T, R>(opts: &Arc<T>, f: impl FnOnce(Option<&PoolRole>) -> R) -> R {
    let roles = roles().read().unwrap_or_else(PoisonError::into_inner);
    f(roles.get(&options_key(opts)).map(|(_, r)| r))
}

impl Pool {
    /// Record that this pool serves `role`.
    #[cfg(feature = "tenancy")]
    pub(crate) fn tag(&self, role: PoolRole) {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => tag_role(p, role),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => tag_role(p, role),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => tag_role(p, role),
        }
    }

    /// What this pool serves, when it was tagged.
    pub(crate) fn role(&self) -> Option<PoolRole> {
        self.with_role(|r| r.cloned())
    }

    /// `f` of this pool's role, read in place: the per-statement path.
    pub(crate) fn with_role<R>(&self, f: impl FnOnce(Option<&PoolRole>) -> R) -> R {
        match self {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => with_role_of(&p.connect_options(), f),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => with_role_of(&p.connect_options(), f),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => with_role_of(&p.connect_options(), f),
        }
    }
}

/// Each live PG options' dial host, by address: reading `hostaddr` builds a
/// URL (~0.7 µs, 8 allocations), too dear for every [`Pool::scope_key`]. The
/// `Weak` keeps the address from reuse while its entry stands.
#[cfg(feature = "postgres")]
type DialHosts = HashMap<usize, (Weak<sqlx::postgres::PgConnectOptions>, String)>;

#[cfg(feature = "postgres")]
fn dial_hosts() -> &'static RwLock<DialHosts> {
    static HOSTS: OnceLock<RwLock<DialHosts>> = OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

/// Hash `opts`' [`pg_dial_host`], read once per options.
#[cfg(feature = "postgres")]
fn hash_pg_dial_host(opts: &Arc<sqlx::postgres::PgConnectOptions>, h: &mut impl Hasher) {
    use std::hash::Hash as _;
    let key = Arc::as_ptr(opts).addr();
    {
        let hosts = dial_hosts().read().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, host)) = hosts.get(&key) {
            host.hash(h);
            return;
        }
    }
    let host = pg_dial_host(opts).into_owned();
    host.hash(h);
    let mut hosts = dial_hosts().write().unwrap_or_else(PoisonError::into_inner);
    hosts.retain(|_, (w, _)| w.strong_count() > 0);
    hosts.insert(key, (Arc::downgrade(opts), host));
}

/// The host a PG pool dials: `hostaddr` when set, else `host`, as sqlx 0.8
/// read them. sqlx 0.9.1 keeps `hostaddr` apart and has no getter for it.
/// A socket path wins over both, as when sqlx connects.
#[cfg(feature = "postgres")]
pub(crate) fn pg_dial_host(o: &sqlx::postgres::PgConnectOptions) -> std::borrow::Cow<'_, str> {
    use sqlx::ConnectOptions as _;
    if let Some(socket) = o.get_socket() {
        return socket.to_string_lossy();
    }
    let host = o.get_host();
    if host.starts_with('/') {
        return host.into();
    }
    match o
        .to_url_lossy()
        .query_pairs()
        .find(|(k, _)| k == "hostaddr")
    {
        Some((_, addr)) => addr.into_owned().into(),
        None => host.into(),
    }
}

/// The schema `opts`' pool was tagged with, if it is a schema tenant's.
#[cfg(feature = "postgres")]
fn schema_scope(opts: &Arc<sqlx::postgres::PgConnectOptions>) -> Option<String> {
    with_role_of(opts, |r| match r? {
        PoolRole::Tenant(TenantPlace::Schema(s)) => Some(s.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "mysql")]
    use crate::sql::MySqlPoolOptions;
    #[cfg(all(feature = "postgres", feature = "sse", feature = "tenancy"))]
    use crate::sql::PgPool;

    /// sqlx 0.9.1 keeps `hostaddr` apart from `host`; the pool dials it, so
    /// identity and server matching read it first.
    #[cfg(feature = "postgres")]
    #[test]
    fn pg_dial_host_reads_hostaddr_before_host() {
        let host = |url: &str| {
            let o: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
            pg_dial_host(&o).into_owned()
        };
        assert_eq!(host("postgres://u@db.internal/t"), "db.internal");
        assert_eq!(
            host("postgres://u@db.internal/t?hostaddr=10.0.0.5"),
            "10.0.0.5"
        );
        assert_eq!(host("postgres://u@x/t?hostaddr=::1"), "::1");
        assert_eq!(host("postgres://u@other/t?host=db.internal"), "db.internal");
        // A socket directory is dialled even when `hostaddr` is set.
        assert_eq!(
            host("postgres://u@x/t?host=/var/run/postgresql&hostaddr=10.0.0.5"),
            "/var/run/postgresql"
        );
    }

    /// Tagging a pool keeps the SSE scope string of 0.90.0: a `search_path`
    /// option alone tells schemas apart; a `SET`-on-connect pool adds its tag.
    #[cfg(all(feature = "postgres", feature = "sse", feature = "tenancy"))]
    #[tokio::test]
    async fn tagging_keeps_the_sse_scope_stable() {
        let base: sqlx::postgres::PgConnectOptions =
            "postgres://u@127.0.0.1:1/reg".parse().unwrap();
        let tenant = |schema: &str| PoolRole::Tenant(TenantPlace::Schema(schema.to_owned()));
        let startup =
            PgPool::connect_lazy_with(base.clone().options([("search_path", "\"acme\"")]));
        let before = Pool::pg_schema_scope(&startup);
        tag_role(&startup, tenant("acme"));
        assert_eq!(Pool::pg_schema_scope(&startup), before);
        let set_form = PgPool::connect_lazy_with(base.clone());
        tag_role(&set_form, tenant("acme"));
        assert_eq!(Pool::pg_schema_scope(&set_form), "|acme");
        let db_tenant = PgPool::connect_lazy_with(base);
        tag_role(
            &db_tenant,
            PoolRole::Tenant(TenantPlace::Database("reg".into())),
        );
        assert_eq!(Pool::pg_schema_scope(&db_tenant), "|");
        // Two schema tenants on one `SET`-form base still key apart.
        let other = PgPool::connect_lazy_with("postgres://u@127.0.0.1:1/reg".parse().unwrap());
        tag_role(&other, tenant("globex"));
        assert_ne!(
            Pool::Postgres(set_form).scope_key(),
            Pool::Postgres(other).scope_key()
        );
    }

    /// Two pools to one host name but different addresses are not one database.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn scope_key_tells_hostaddrs_apart() {
        let key = |url: &str| Pool::connect_lazy(url).unwrap().scope_key();
        assert_ne!(
            key("postgres://u@db/t?hostaddr=10.0.0.5"),
            key("postgres://u@db/t?hostaddr=10.0.0.6")
        );
        assert_eq!(
            key("postgres://u@db/t?hostaddr=10.0.0.5"),
            key("postgres://u@db/t?hostaddr=10.0.0.5")
        );
    }

    /// The dial-host memo answers per live options: a pool built where a
    /// dropped one lived still gets its own host.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_dial_host_memo_follows_the_options() {
        const A: &str = "postgres://u@db/t?hostaddr=10.0.0.5";
        const B: &str = "postgres://u@db/t?hostaddr=10.0.0.6";
        let fresh = |url: &str| {
            let o: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
            pg_dial_host(&o).into_owned()
        };
        assert_eq!((fresh(A), fresh(B)), ("10.0.0.5".into(), "10.0.0.6".into()));
        let (a, b) = (
            Pool::connect_lazy(A).unwrap().scope_key(),
            Pool::connect_lazy(B).unwrap().scope_key(),
        );
        for i in 0..200 {
            let (url, want) = if i % 2 == 0 { (A, a) } else { (B, b) };
            let p = Pool::connect_lazy(url).unwrap();
            assert_eq!(p.scope_key(), want, "round {i}");
            assert_eq!(p.scope_key(), want, "round {i}, memoised");
        }
    }

    /// MySQL pools ask for 0.8's connection collation unless the URL names one.
    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_options_carry_the_connection_collation() {
        let o = mysql_connect_options("mysql://u@h/d").unwrap();
        assert_eq!(o.get_collation(), Some("utf8mb4_unicode_ci"));
        let o = mysql_connect_options("mysql://u@h/d?collation=utf8mb4_bin").unwrap();
        assert_eq!(o.get_collation(), Some("utf8mb4_bin"));
        // Another charset keeps its own default collation (utf8mb4_unicode_ci would be refused).
        let o = mysql_connect_options("mysql://u@h/d?charset=latin1").unwrap();
        assert_eq!(o.get_collation(), None);
    }

    #[tokio::test]
    async fn unrecognized_scheme_errors_clearly() {
        let err = Pool::connect("oracle://user@host/db").await.unwrap_err();
        match err {
            PoolError::UnsupportedScheme(s) => assert_eq!(s, "oracle"),
            other => panic!("wrong error variant: {other:?}"),
        }
    }

    /// The error keeps the scheme, never the password.
    #[tokio::test]
    async fn an_unsupported_scheme_error_drops_the_password() {
        let errs = [
            Pool::connect("oracle://u:hunter2@h/db").await.unwrap_err(),
            Pool::connect_with_timeout("oracle://u:hunter2@h/db", Duration::from_secs(1))
                .await
                .unwrap_err(),
            Pool::connect_lazy("postgresql//u:hunter2@h/db").unwrap_err(),
        ];
        for err in errs {
            let shown = format!("{err} {err:?}");
            assert!(!shown.contains("hunter2"), "{shown}");
        }
        let err = Pool::connect_lazy("postgresql//u:hunter2@h/db").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("missing or invalid URL scheme — expected postgres://"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn empty_url_errors_clearly() {
        let err = Pool::connect("").await.unwrap_err();
        assert!(matches!(err, PoolError::UnsupportedScheme(_)));
    }

    /// Operators read this diagnosis in the console; Cargo is not theirs.
    #[cfg(any(not(feature = "postgres"), not(feature = "mysql")))]
    #[tokio::test]
    async fn a_diagnosis_for_a_missing_backend_names_no_cargo_feature() {
        let url = if cfg!(feature = "postgres") {
            "mysql://user:secret@host:3306/db"
        } else {
            "postgres://user:secret@host/db"
        };
        let msg = Pool::connect_diagnosed(url, Duration::from_secs(1))
            .await
            .err()
            .expect("no driver for this scheme")
            .to_string();
        assert!(!msg.contains("Cargo") && !msg.contains("features"), "{msg}");
        assert!(msg.contains("this server cannot connect"), "{msg}");
    }

    /// The detail must not echo the URL, which can carry a password.
    #[tokio::test]
    async fn a_diagnosis_for_an_unknown_scheme_does_not_echo_the_url() {
        let msg = Pool::connect_diagnosed("oracle://u:secret@h/db", Duration::from_secs(1))
            .await
            .err()
            .expect("unknown scheme")
            .to_string();
        assert!(!msg.contains("secret"), "{msg}");
    }

    #[cfg(all(feature = "postgres", not(feature = "mysql")))]
    #[tokio::test]
    async fn mysql_url_errors_when_feature_not_enabled() {
        let err = Pool::connect("mysql://user:pass@host:3306/db")
            .await
            .unwrap_err();
        match err {
            PoolError::FeatureNotEnabled { scheme, feature } => {
                assert_eq!(scheme, "mysql");
                assert_eq!(feature, "mysql");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn from_pg_pool_wraps() {
        // `connect_lazy` does not dial, but sqlx still spawns on the
        // current Tokio runtime, so this needs `#[tokio::test]`.
        let pg = crate::sql::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://localhost:1/none")
            .unwrap();
        let pool: Pool = pg.into();
        assert_eq!(pool.backend_name(), "postgres");
        assert!(pool.as_postgres().is_some());
        #[cfg(feature = "mysql")]
        assert!(pool.as_mysql().is_none());
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn from_mysql_pool_wraps() {
        let my = MySqlPoolOptions::new()
            .max_connections(1)
            .connect_lazy("mysql://user:pass@localhost:1/none")
            .unwrap();
        let pool: Pool = my.into();
        assert_eq!(pool.backend_name(), "mysql");
        assert!(pool.as_mysql().is_some());
        #[cfg(feature = "postgres")]
        assert!(pool.as_postgres().is_none());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_url_connect_succeeds_in_memory() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        assert_eq!(pool.backend_name(), "sqlite");
        assert!(pool.as_sqlite().is_some());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_from_pool_dispatches_to_sqlite_dialect() {
        // A hand-built `Pool::Sqlite` gets the right dialect too.
        let sqlite_pool = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let pool: Pool = sqlite_pool.into();
        assert_eq!(pool.backend_name(), "sqlite");
        let d = pool.dialect();
        assert_eq!(d.kind(), DialectKind::Sqlite);
        assert!(d.supports_returning());
        assert_eq!(d.bool_literal(true), "1");
        assert!(pool.as_sqlite().is_some());
        #[cfg(feature = "postgres")]
        assert!(pool.as_postgres().is_none());
        #[cfg(feature = "mysql")]
        assert!(pool.as_mysql().is_none());
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn mysql_pool_dialect_is_mysql() {
        // The dialect must be MySQL's even with no server to reach.
        let my = MySqlPoolOptions::new()
            .max_connections(1)
            .connect_lazy("mysql://user:pass@localhost:1/none")
            .unwrap();
        let pool: Pool = my.into();
        let d = pool.dialect();
        assert_eq!(d.kind(), DialectKind::Mysql);
        assert_eq!(d.quote_ident("col"), "`col`");
        assert_eq!(d.placeholder(1), "?");
        assert!(!d.supports_returning());
    }
}
