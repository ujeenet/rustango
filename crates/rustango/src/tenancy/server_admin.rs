//! Create and drop a database-mode tenant's database and login from a
//! server admin connection, and check that the admin may.
//!
//! Postgres and MySQL get a database named as the slug plus a login
//! granted only that database. SQLite gets `<dir>/<slug>.db` and no login.
//! All SQL comes from the [`crate::sql::Dialect`] emitters.
//!
//! Tenant databases need PostgreSQL 15 or later: before 15 every login may
//! create tables in `public` of every shared database (registry, template1).

use crate::migrate::TableLockTimeout;
use crate::sql::DialectKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::sql::connect_diagnosis::{ConnectDiagnosis, ConnectFault};
use crate::sql::logins::{
    has_delete_history, version_at_least, AdminStmt, At, Grant, GrantTarget, ServerCaps,
    MARIADB_DB_PRIVILEGES, MYSQL_DB_PRIVILEGES,
};
use crate::sql::server::{mysql_global_privileges, DbIdent, LoginScope, Rights, ServerHost};
use crate::sql::{Collation, DatabaseName, ExecError, Login, LoginName, LoginPassword, Pool};

use super::TenancyError;
use crate::sql::sqlx;

/// Why a tenant database operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TenantDbError {
    #[error("database `{0}` already exists — choose another slug, or drop it first")]
    DatabaseExists(DatabaseName),
    #[error("login `{0}` already exists — choose another, or drop it first")]
    LoginExists(LoginName),
    /// Open sessions, or a lock another session held past the wait.
    #[error("database `{0}` is in use: another session holds it open or locked, so it was not dropped — end that session and drop again")]
    InUse(DatabaseName),
    /// The tenant's own sessions kept the database busy after they were ended.
    #[error("database `{0}` still had this tenant's sessions after they were ended — drop again")]
    Busy(DatabaseName),
    /// A drop failed after new sessions were refused, and letting them in
    /// again failed too.
    #[error(
        "{cause}; letting new sessions in again also failed ({reopen}), so database \
         `{database}` refuses connections until it is dropped or set to ALLOW_CONNECTIONS true"
    )]
    LeftClosed {
        database: DatabaseName,
        cause: Box<TenantDbError>,
        reopen: Box<TenantDbError>,
    },
    #[error("the admin login may not {step}: {detail}")]
    Denied { step: &'static str, detail: String },
    /// The admin's own database or login, or a name passed to
    /// [`ServerAdmin::with_protected`].
    #[error("refusing to drop `{0}` — it is protected")]
    Protected(String),
    #[error("{0}")]
    Connect(ConnectDiagnosis),
    #[error("{0}")]
    Unsupported(&'static str),
    /// The server refused a statement holding a password; its text may
    /// quote it, so only the step is named.
    #[error("the server refused to {0}; the cause is not shown because it may quote the password")]
    PasswordStatement(&'static str),
    #[error(transparent)]
    Exec(#[from] ExecError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The operation failed and undoing it failed too.
    #[error("{cause}; undoing it also failed ({undo}), so {leftover} may remain")]
    RollbackFailed {
        cause: Box<TenantDbError>,
        undo: Box<TenantDbError>,
        leftover: String,
    },
}
crate::sql::retry_error!(TenantDbError, [Exec]);

impl From<TenantDbError> for TenancyError {
    fn from(e: TenantDbError) -> Self {
        match e {
            TenantDbError::Exec(e) => Self::Exec(e),
            TenantDbError::Io(e) => Self::Io(e),
            TenantDbError::InUse(db) => Self::InUse {
                what: format!("database `{db}`"),
            },
            TenantDbError::Connect(d) => Self::Validation(d.summary()),
            // The causes carry driver text: logged, not shown.
            TenantDbError::RollbackFailed {
                cause,
                undo,
                leftover,
            } => {
                tracing::error!(
                    target: "rustango::tenancy::server_admin",
                    cause = %crate::sql::connect_diagnosis::redact(&cause.to_string()),
                    undo = %crate::sql::connect_diagnosis::redact(&undo.to_string()),
                    "creating a tenant database failed and could not be undone"
                );
                Self::Validation(format!(
                    "creating the tenant database failed and could not be undone, so {leftover} \
                     may remain"
                ))
            }
            other => Self::Validation(other.to_string()),
        }
    }
}

/// What the admin login may do on its server.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[allow(clippy::struct_excessive_bools)] // one flag per right probed
pub struct PrivilegeReport {
    pub backend: DialectKind,
    pub server_version: Option<String>,
    /// PostgreSQL's major version; `None` on other backends.
    pub pg_major: Option<u32>,
    pub can_login: bool,
    /// Why the login was refused, when it was.
    pub login_error: Option<ConnectDiagnosis>,
    /// Create and drop databases. SQLite: the directory is writable.
    pub can_create_database: bool,
    /// Create and drop logins. Always `true` on SQLite.
    pub can_create_user: bool,
    /// Grant a login all rights on one database (MySQL: GRANT OPTION on
    /// every database-level privilege). Always `true` on SQLite.
    pub can_grant: bool,
    /// `false` when the rights could not be read: the `can_*` flags are
    /// then unknown, not denied.
    pub(crate) rights_read: bool,
    /// The login as the server names it; `None` when refused.
    pub(crate) account: Option<crate::sql::ServerAccount>,
    /// The SQLite directory probed.
    pub(crate) dir: Option<PathBuf>,
}

impl PrivilegeReport {
    /// Everything [`ServerAdmin::create_tenant_database`] needs.
    #[must_use]
    pub fn can_provision(&self) -> bool {
        self.blocker().is_none()
    }

    /// The rights a new tenant database needs, each yes, no or unknown.
    #[must_use]
    pub fn rights(&self) -> super::rights::RightsReport {
        super::rights::RightsReport::for_new_database(self)
    }

    /// Why this server's version refuses tenant databases, if it does.
    #[must_use]
    pub fn version_gate(&self) -> Option<&'static str> {
        self.pg_major.is_some_and(|m| m < 15).then_some(
            "PostgreSQL 15 or later is needed: before 15 every login may create \
             tables in the shared databases",
        )
    }

    /// The first reason tenant databases cannot be made here.
    #[must_use]
    pub fn blocker(&self) -> Option<&'static str> {
        if !self.can_login {
            Some("the admin login is refused")
        } else if let Some(gate) = self.version_gate() {
            Some(gate)
        } else if !self.rights_read {
            // Unknown rights do not block: the create itself will tell.
            None
        } else if !self.can_create_database {
            Some("the admin login may not create databases")
        } else if !self.can_create_user {
            Some("the admin login may not create logins")
        } else if !self.can_grant {
            Some("the admin login may not grant rights on a database")
        } else {
            None
        }
    }

    /// MySQL 8.0.14+ keeps a retained password valid until it is
    /// discarded; MariaDB and Postgres have no dual passwords.
    #[must_use]
    pub fn dual_passwords(&self) -> bool {
        self.backend == DialectKind::Mysql
            && self.server_version.as_deref().is_some_and(|v| {
                !crate::sql::mysql::is_mariadb(v) && version_at_least(v, (8, 0, 14))
            })
    }

    /// Logged in, rights read, none held.
    #[cfg(test)]
    pub(crate) fn for_tests(backend: DialectKind) -> Self {
        Self {
            can_login: true,
            login_error: None,
            rights_read: true,
            ..Self::refused(
                backend,
                ConnectDiagnosis {
                    fault: ConnectFault::Other,
                    endpoint: String::new(),
                    detail: String::new(),
                },
            )
        }
    }

    fn refused(backend: DialectKind, why: ConnectDiagnosis) -> Self {
        Self {
            backend,
            server_version: None,
            pg_major: None,
            can_login: false,
            login_error: Some(why),
            can_create_database: false,
            can_create_user: false,
            can_grant: false,
            rights_read: false,
            account: None,
            dir: None,
        }
    }
}

/// A stage of [`ServerAdmin::create_tenant_database_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CreateStage {
    Database,
    Login,
    Grant,
}

/// A tenant database just made.
#[non_exhaustive]
pub struct Created {
    pub database: DatabaseName,
    /// `None` on SQLite.
    pub login: Option<Login>,
    url: String,
}

impl Created {
    /// A server database whose login the login service made.
    pub(crate) fn on_server(database: DatabaseName, login: Login, url: String) -> Self {
        Self {
            database,
            login: Some(login),
            url,
        }
    }

    /// The tenant's connection URL, as its own login. Holds the password.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl std::fmt::Debug for Created {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Created")
            .field("database", &self.database)
            .field("login", &self.login)
            .field("url", &crate::sql::connect_diagnosis::redact(&self.url))
            .finish()
    }
}

/// An admin connection to a database server, or a SQLite directory.
pub struct ServerAdmin {
    target: Target,
    /// Database and login names `drop_tenant_database` refuses.
    protected: Vec<String>,
    /// For new databases, where the backend takes one.
    collation: Option<Collation>,
}

enum Target {
    Server {
        pool: Pool,
        origin: Origin,
        /// Read once at connect.
        caps: ServerCaps,
    },
    Sqlite {
        dir: PathBuf,
    },
}

/// Where a server admin's pool came from.
enum Origin {
    /// Opened from this URL, and closed with the admin.
    Url { url: String, timeout: Duration },
    /// Another pool's clone ([`ServerAdmin::over`]): never closed here,
    /// and it opens no other database.
    Borrowed,
}

/// What a borrowed admin cannot do.
const BORROWED: &str = "an admin over an existing pool cannot open other databases";

/// `user@host` (MySQL: the host follows the last `@`), or a bare user.
pub(crate) fn split_account(account: &str, has_host: bool) -> crate::sql::ServerAccount {
    match account.rsplit_once('@').filter(|_| has_host) {
        Some((user, host)) => crate::sql::ServerAccount {
            user: user.to_owned(),
            host: Some(host.to_owned()),
        },
        None => crate::sql::ServerAccount {
            user: account.to_owned(),
            host: None,
        },
    }
}

/// Whether `rows` of (privilege, grantable) cover `GRANT ALL ON db.*`.
fn mysql_can_grant(rows: &[(String, bool)], mariadb: bool) -> bool {
    let grantable = |p: &str| rows.iter().any(|(r, g)| *g && r.eq_ignore_ascii_case(p));
    let extra: &[&str] = if mariadb { MARIADB_DB_PRIVILEGES } else { &[] };
    MYSQL_DB_PRIVILEGES
        .iter()
        .chain(extra)
        .all(|p| grantable(p))
}

/// What the admin may do to one tenant's database and login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TenantRights {
    pub(crate) drop_database: bool,
    pub(crate) alter_login: bool,
    pub(crate) end_sessions: bool,
}

/// Sessions open in a tenant database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Sessions {
    /// Tagged as this tenant's pools, on any pod.
    pub(crate) own: i64,
    /// Anything else: an operator, a backup, another app.
    pub(crate) foreign: i64,
}

/// `16` from `16.15` or `14.9 (Debian 14.9-1)`.
fn pg_major(version: &str) -> Option<u32> {
    let digits: String = version.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The user and database an admin URL names, URL-decoded.
fn url_user_and_database(url: &str) -> (Option<String>, Option<String>) {
    let parts = super::logins::url_parts(url);
    (parts.user, parts.database)
}

impl ServerAdmin {
    /// Connect to the server behind `url` (`postgres://` or `mysql://`)
    /// as its admin login. DDL runs on the maintenance target; the URL's
    /// database and login are protected from [`Self::drop_tenant_database`].
    ///
    /// # Errors
    /// [`TenantDbError::Connect`] naming the fault.
    pub async fn connect(url: &str, timeout: Duration) -> Result<Self, TenantDbError> {
        Self::connect_with(url, None, timeout).await
    }

    /// [`Self::connect`], running DDL from `maintenance` instead of the
    /// default target, for a server without a `postgres` database.
    ///
    /// # Errors
    /// [`TenantDbError::Connect`] naming the fault.
    pub async fn connect_with(
        url: &str,
        maintenance: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, TenantDbError> {
        let pool = Pool::connect_admin(url, maintenance, timeout)
            .await
            .map_err(TenantDbError::Connect)?;
        let caps = ServerCaps::read(&pool)
            .await?
            .ok_or(TenantDbError::Unsupported("this backend has no logins"))?;
        let (user, db) = url_user_and_database(url);
        Ok(Self {
            target: Target::Server {
                pool,
                origin: Origin::Url {
                    url: url.to_owned(),
                    timeout,
                },
                caps,
            },
            protected: user
                .into_iter()
                .chain(db)
                .chain(maintenance.map(ToOwned::to_owned))
                .collect(),
            collation: None,
        })
    }

    /// SQLite tenants live as `<dir>/<slug>.db`.
    #[must_use]
    pub fn sqlite_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            target: Target::Sqlite { dir: dir.into() },
            protected: Vec::new(),
            collation: None,
        }
    }

    /// Create MySQL databases with `collation` instead of utf8mb4's
    /// default, which ignores case. Other backends ignore it.
    #[must_use]
    pub fn with_collation(mut self, collation: Option<Collation>) -> Self {
        self.collation = collation;
        self
    }

    /// Database and login names `drop_tenant_database` must refuse, such
    /// as the registry's. Callers should still drop only names they
    /// recorded when creating the tenant.
    #[must_use]
    pub fn with_protected<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.protected.extend(names.into_iter().map(Into::into));
        self
    }

    pub(crate) fn is_protected(&self, name: &str) -> bool {
        self.protected.iter().any(|p| p.eq_ignore_ascii_case(name))
    }

    /// The file a SQLite tenant lives in; `None` for a server.
    #[must_use]
    pub fn sqlite_path(&self, db: &DatabaseName) -> Option<PathBuf> {
        match &self.target {
            Target::Sqlite { dir } => Some(sqlite_file(dir, db)),
            Target::Server { .. } => None,
        }
    }

    /// Connect as `url`'s login and report its rights. A refused login is
    /// a report with `can_login: false`, not an error.
    ///
    /// # Errors
    /// [`TenantDbError::Connect`] when the server cannot be reached.
    pub async fn probe_url(url: &str, timeout: Duration) -> Result<PrivilegeReport, TenantDbError> {
        Self::probe_url_with(url, None, timeout).await
    }

    /// [`Self::probe_url`] through [`Self::connect_with`].
    ///
    /// # Errors
    /// As [`Self::probe_url`].
    pub async fn probe_url_with(
        url: &str,
        maintenance: Option<&str>,
        timeout: Duration,
    ) -> Result<PrivilegeReport, TenantDbError> {
        match Self::connect_with(url, maintenance, timeout).await {
            Ok(admin) => {
                let report = admin.probe().await;
                admin.close().await;
                report
            }
            Err(TenantDbError::Connect(d))
                if matches!(
                    d.fault,
                    ConnectFault::AuthFailed | ConnectFault::LoginNotAllowed
                ) =>
            {
                let backend = if url.starts_with("mysql") {
                    DialectKind::Mysql
                } else {
                    DialectKind::Postgres
                };
                Ok(PrivilegeReport::refused(backend, d))
            }
            Err(e) => Err(e),
        }
    }

    /// What this admin login may do.
    ///
    /// MySQL reads the session's grants, active roles included; a
    /// database-pattern grant is not counted.
    ///
    /// # Errors
    /// The driver's error if a catalog query fails.
    pub async fn probe(&self) -> Result<PrivilegeReport, TenantDbError> {
        let pool = match &self.target {
            Target::Sqlite { dir } => return Ok(probe_dir(dir)),
            Target::Server { pool, .. } => pool,
        };
        let d = pool.dialect();
        let mut report = PrivilegeReport {
            backend: d.kind(),
            server_version: None,
            pg_major: None,
            can_login: true,
            login_error: None,
            can_create_database: false,
            can_create_user: false,
            can_grant: false,
            rights_read: false,
            account: None,
            dir: None,
        };
        // Shown only, so a failure leaves it out.
        if let Some(sql) = d.current_account_sql() {
            let rows: Option<Vec<(String,)>> =
                crate::sql::raw_query_pool(sql, Vec::new(), pool).await.ok();
            report.account = rows
                .and_then(|r| r.into_iter().next())
                .map(|(a,)| split_account(&a, d.kind() == crate::sql::DialectKind::Mysql));
        }
        if let Some(sql) = d.server_version_sql() {
            let rows: Vec<(String,)> = crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
            report.server_version = rows.into_iter().next().map(|(v,)| v);
        }
        if d.kind() == crate::sql::DialectKind::Postgres {
            report.pg_major = report.server_version.as_deref().and_then(pg_major);
        }
        let Some(sql) = d.login_grants_sql().or_else(|| d.login_privileges_sql()) else {
            return Ok(report);
        };
        if d.kind() == crate::sql::DialectKind::Postgres {
            let rows: Vec<(bool, bool, bool)> =
                crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
            if let Some((sup, createdb, createrole)) = rows.into_iter().next() {
                report.rights_read = true;
                report.can_create_database = sup || createdb;
                report.can_create_user = sup || createrole;
                // The creator owns the database, so may grant on it.
                report.can_grant = report.can_create_database;
            }
        } else {
            // Unreadable grants are unknown, not denied.
            let Ok(lines) = crate::sql::raw_query_pool::<(String,)>(sql, Vec::new(), pool).await
            else {
                return Ok(report);
            };
            let lines: Vec<String> = lines.into_iter().map(|(l,)| l).collect();
            let rows = mysql_global_privileges(&lines);
            report.rights_read = true;
            let has = |p: &str| rows.iter().any(|(r, _)| r.eq_ignore_ascii_case(p));
            // DROP too: a failed create is undone by dropping.
            report.can_create_database = has("CREATE") && has("DROP");
            report.can_create_user = has("CREATE USER");
            let history = report
                .server_version
                .as_deref()
                .is_some_and(has_delete_history);
            report.can_grant = mysql_can_grant(&rows, history);
        }
        Ok(report)
    }

    /// Create `name`, then `login` with `password`, then grant `login`
    /// all rights on `name` only. A failure after the first step drops
    /// what this call made. An existing database or login is refused,
    /// never adopted. SQLite ignores `login` and `password`.
    ///
    /// # Errors
    /// [`TenantDbError::DatabaseExists`] / [`TenantDbError::LoginExists`],
    /// [`TenantDbError::Denied`] for a missing right, or the step's error.
    pub async fn create_tenant_database(
        &self,
        name: &DatabaseName,
        login: &Login,
        password: &LoginPassword,
    ) -> Result<Created, TenantDbError> {
        self.create_tenant_database_with(name, login, password, |_| async {})
            .await
    }

    /// [`Self::create_tenant_database`], awaiting `on_stage` as each
    /// stage starts. SQLite has only [`CreateStage::Database`].
    ///
    /// # Errors
    /// As [`Self::create_tenant_database`].
    pub async fn create_tenant_database_with<F, Fut>(
        &self,
        name: &DatabaseName,
        login: &Login,
        password: &LoginPassword,
        mut on_stage: F,
    ) -> Result<Created, TenantDbError>
    where
        F: FnMut(CreateStage) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (pool, url, timeout, caps) = match &self.target {
            Target::Sqlite { dir } => {
                on_stage(CreateStage::Database).await;
                return create_sqlite(dir, name);
            }
            Target::Server {
                pool,
                origin: Origin::Url { url, timeout },
                caps,
            } => (pool, url, *timeout, caps),
            Target::Server {
                origin: Origin::Borrowed,
                ..
            } => return Err(TenantDbError::Unsupported(BORROWED)),
        };
        // Built first: nothing to undo when the admin URL cannot yield one.
        let tenant = tenant_url(url, login, password, name)?;
        let d = pool.dialect();
        let logins = d
            .logins()
            .ok_or(TenantDbError::Unsupported("this backend has no logins"))?;
        let grants = own_database_grants(pool, url, caps, name, login)?;
        let sql = d.create_database_sql(name, self.collation.as_ref()).ok_or(
            TenantDbError::Unsupported("this backend has no databases to create"),
        )?;
        on_stage(CreateStage::Database).await;
        step(pool, &sql, "create a database")
            .await
            .map_err(|e| exists_as(e, || TenantDbError::DatabaseExists(name.clone())))?;

        let mut login_made = false;
        let rest = async {
            on_stage(CreateStage::Login).await;
            let taken = || TenantDbError::LoginExists(login.name().clone());
            // `None` when the admin may not read the user catalog.
            let existed = login_exists(pool, login).await;
            if existed == Some(true) {
                return Err(taken());
            }
            let sql = logins.create_login_sql(login, password);
            if let Err(e) = step(pool, &sql, "create a login").await {
                let f = match &e {
                    TenantDbError::Exec(x) => fault(x),
                    TenantDbError::Denied { .. } => Fault::Denied,
                    _ => Fault::Other,
                };
                // The server may have made it before the error reached us.
                login_made = undo_login_after_failure(f, existed);
                return Err(exists_as(e, taken));
            }
            login_made = true;
            on_stage(CreateStage::Grant).await;
            run_grants(
                pool,
                url,
                timeout,
                name,
                &grants,
                "grant a login its database",
            )
            .await
        }
        .await;

        if let Err(cause) = rest {
            let undo = undo_create(pool, name, login_made.then_some(login)).await;
            return Err(match undo {
                Ok(()) => cause,
                Err(undo) => TenantDbError::RollbackFailed {
                    cause: Box::new(cause),
                    undo: Box::new(undo),
                    leftover: if login_made {
                        format!("database `{name}` and login `{}`", login.name())
                    } else {
                        format!("database `{name}`")
                    },
                },
            });
        }
        Ok(Created {
            database: name.clone(),
            login: Some(login.clone()),
            url: tenant,
        })
    }

    /// Create database `name` alone, refusing one that exists; its login
    /// comes from the login service.
    ///
    /// # Errors
    /// [`TenantDbError::DatabaseExists`], [`TenantDbError::Unsupported`] for
    /// SQLite or a borrowed pool, or the step's error.
    pub(crate) async fn create_database_alone(
        &self,
        name: &DatabaseName,
    ) -> Result<(), TenantDbError> {
        let pool = match &self.target {
            Target::Server {
                pool,
                origin: Origin::Url { .. },
                ..
            } => pool,
            Target::Server { .. } => return Err(TenantDbError::Unsupported(BORROWED)),
            Target::Sqlite { .. } => {
                return Err(TenantDbError::Unsupported("a SQLite tenant has no login"))
            }
        };
        let sql = pool
            .dialect()
            .create_database_sql(name, self.collation.as_ref())
            .ok_or(TenantDbError::Unsupported(
                "this backend has no databases to create",
            ))?;
        step(pool, &sql, "create a database")
            .await
            .map_err(|e| exists_as(e, || TenantDbError::DatabaseExists(name.clone())))
    }

    /// Create `name` for a tenant's app, then grant `login` all rights on it,
    /// as on the tenant's own database. SQLite makes the file and grants
    /// nothing. A failed grant drops the new database again.
    ///
    /// # Errors
    /// [`TenantDbError::DatabaseExists`], a missing right, or the step's error.
    pub(crate) async fn create_app_database(
        &self,
        name: &DatabaseName,
        login: Option<&Login>,
    ) -> Result<(), TenantDbError> {
        let (pool, url, timeout, caps) = match &self.target {
            Target::Sqlite { dir } => return create_sqlite(dir, name).map(drop),
            Target::Server {
                pool,
                origin: Origin::Url { url, timeout },
                caps,
            } => (pool, url, *timeout, caps),
            Target::Server { .. } => return Err(TenantDbError::Unsupported(BORROWED)),
        };
        self.create_database_alone(name).await?;
        let Some(login) = login else {
            return Ok(());
        };
        let granted = async {
            let grants = own_database_grants(pool, url, caps, name, login)?;
            run_grants(
                pool,
                url,
                timeout,
                name,
                &grants,
                "grant a login an app database",
            )
            .await
        }
        .await;
        if let Err(cause) = granted {
            if let Err(undo) = self.drop_database(name, None).await {
                return Err(TenantDbError::RollbackFailed {
                    cause: Box::new(cause),
                    undo: Box::new(undo),
                    leftover: format!("database `{name}`"),
                });
            }
            return Err(cause);
        }
        Ok(())
    }

    /// The admin URL a server admin logged in with.
    pub(crate) fn admin_url(&self) -> Option<&str> {
        match &self.target {
            Target::Server {
                origin: Origin::Url { url, .. },
                ..
            } => Some(url),
            _ => None,
        }
    }

    /// Drop `name` and then `login`; each is skipped when absent.
    /// SQLite deletes the file and its `-wal` / `-shm` / `-journal`.
    ///
    /// Drops whatever valid names it is given, short of the protected
    /// ones: pass the names recorded when the tenant was created.
    ///
    /// # Errors
    /// [`TenantDbError::Protected`], [`TenantDbError::InUse`] while
    /// sessions are open, or the step's error.
    pub async fn drop_tenant_database(
        &self,
        name: &DatabaseName,
        login: &Login,
    ) -> Result<(), TenantDbError> {
        if matches!(self.target, Target::Server { .. }) && self.is_protected(login.name().as_str())
        {
            return Err(TenantDbError::Protected(login.name().to_string()));
        }
        self.drop_database(name, None).await?;
        self.drop_login(login).await
    }

    /// Drop `name`, first ending the sessions tagged `tag` (a tenant's
    /// pools on every pod). Any other session still makes it
    /// [`TenantDbError::InUse`]. SQLite deletes the files.
    ///
    /// # Errors
    /// [`TenantDbError::Protected`], [`TenantDbError::InUse`],
    /// [`TenantDbError::Denied`], or the step's error.
    pub async fn drop_database(
        &self,
        name: &DatabaseName,
        tag: Option<&str>,
    ) -> Result<(), TenantDbError> {
        self.drop_database_with(name, tag, ForeignKeys::Checked)
            .await
    }

    pub(crate) async fn drop_database_with(
        &self,
        name: &DatabaseName,
        tag: Option<&str>,
        fks: ForeignKeys,
    ) -> Result<(), TenantDbError> {
        if self.is_protected(name.as_str()) {
            return Err(TenantDbError::Protected(name.to_string()));
        }
        let pool = match &self.target {
            Target::Sqlite { dir } => return drop_sqlite(dir, name).await,
            Target::Server { pool, .. } => pool,
        };
        let Some(tag) = tag else {
            return drop_server(pool, name, None, false).await;
        };
        drop_closed(pool, &name.into(), tag, fks)
            .await
            .map_err(|e| e.for_database(name))
    }

    /// Drop a database an app made for a tenant, ending the tenant's
    /// sessions (`tag`) first, then take back `login`'s grant on it: MySQL
    /// keeps database grants after the drop, Postgres does not.
    ///
    /// # Errors
    /// As [`Self::drop_database`], or a failed revoke.
    pub(crate) async fn drop_app_database(
        &self,
        name: &DatabaseName,
        login: Option<&Login>,
        tag: &str,
    ) -> Result<(), TenantDbError> {
        // Its tables may point at the tenant's own database, and back.
        self.drop_database_with(name, Some(tag), ForeignKeys::Ignored)
            .await?;
        let (Some(login), Target::Server { pool, origin, caps }) = (login, &self.target) else {
            return Ok(());
        };
        if pool.dialect().kind() != DialectKind::Mysql {
            return Ok(());
        }
        let Origin::Url { url, .. } = origin else {
            return Err(TenantDbError::Unsupported(BORROWED));
        };
        let logins = pool
            .dialect()
            .logins()
            .ok_or(TenantDbError::Unsupported("this backend has no logins"))?;
        let server = ServerHost::of_url(url).ok_or(TenantDbError::Unsupported(
            "the admin URL has no host to reuse",
        ))?;
        let on = GrantTarget::Own(LoginScope::database(server, name.into()));
        let revokes = logins
            .revoke_sql(caps, &on, &login.account())
            .map_err(|_| TenantDbError::Unsupported("this backend has no tenant databases"))?;
        for r in &revokes {
            step(pool, &r.sql, "revoke a login's app database").await?;
        }
        Ok(())
    }

    /// Drop `login` if it exists. Nothing on SQLite.
    ///
    /// # Errors
    /// [`TenantDbError::Protected`], [`TenantDbError::Denied`], or the
    /// driver's error.
    pub async fn drop_login(&self, login: &Login) -> Result<(), TenantDbError> {
        let Target::Server { pool, .. } = &self.target else {
            return Ok(());
        };
        if self.is_protected(login.name().as_str()) {
            return Err(TenantDbError::Protected(login.name().to_string()));
        }
        match pool.dialect().logins() {
            Some(e) => step(pool, &e.drop_login_sql(login), "drop a login").await,
            None => Ok(()),
        }
    }

    /// Give `login` `password`. `retain_current` keeps the old password
    /// valid until [`Self::discard_old_password`], where the server can.
    ///
    /// # Errors
    /// [`TenantDbError::Unsupported`] on SQLite, [`TenantDbError::Denied`],
    /// or the driver's error.
    pub async fn alter_password(
        &self,
        login: &Login,
        password: &LoginPassword,
        retain_current: bool,
    ) -> Result<(), TenantDbError> {
        let Target::Server { pool, caps, .. } = &self.target else {
            return Err(TenantDbError::Unsupported("a SQLite tenant has no login"));
        };
        if self.is_protected(login.name().as_str()) {
            return Err(TenantDbError::Protected(login.name().to_string()));
        }
        let sql = pool
            .dialect()
            .logins()
            .ok_or(TenantDbError::Unsupported("this backend has no logins"))?
            .alter_login_password_sql(caps, login, password, retain_current);
        const WHAT: &str = "change a login's password";
        match crate::sql::raw_execute_pool(&sql, Vec::new(), pool).await {
            Ok(_) => Ok(()),
            // Driver text can quote the statement, password included.
            Err(e) if fault(&e) == Fault::Denied => Err(TenantDbError::Denied {
                step: WHAT,
                detail: "access denied".to_owned(),
            }),
            Err(_) => Err(TenantDbError::PasswordStatement(WHAT)),
        }
    }

    /// Forget the password [`Self::alter_password`] retained. `Ok` where
    /// nothing is retained.
    ///
    /// # Errors
    /// [`TenantDbError::Denied`], or the driver's error.
    pub async fn discard_old_password(&self, login: &Login) -> Result<(), TenantDbError> {
        let Target::Server { pool, caps, .. } = &self.target else {
            return Ok(());
        };
        let discard = pool.dialect().logins();
        match discard.and_then(|e| e.discard_old_password_sql(caps, login)) {
            Some(sql) => step(pool, &sql, "discard a login's old password").await,
            None => Ok(()),
        }
    }

    /// What this admin may do to `name` and `login`. `true` where the
    /// server-wide rights [`Self::probe`] reads decide it.
    pub(crate) async fn tenant_rights(
        &self,
        name: &DatabaseName,
        login: Option<&Login>,
    ) -> Result<TenantRights, TenantDbError> {
        let all = TenantRights {
            drop_database: true,
            alter_login: true,
            end_sessions: true,
        };
        let (Target::Server { pool, .. }, Some(login)) = (&self.target, login) else {
            return Ok(all);
        };
        let rights = pool.dialect().logins();
        let Some(stmt) = rights.and_then(|e| e.tenant_rights_sql(name, login)) else {
            return Ok(all);
        };
        let rows: Vec<(Option<bool>, Option<bool>, Option<bool>)> =
            crate::sql::raw_query_stmt(stmt, pool).await?;
        let Some((db, user, end)) = rows.into_iter().next() else {
            return Ok(all);
        };
        // Absent objects are dropped `IF EXISTS`, so they need no right.
        Ok(TenantRights {
            drop_database: db.unwrap_or(true),
            alter_login: user.unwrap_or(true),
            end_sessions: end.unwrap_or(true),
        })
    }

    /// Sessions open in `name`, split by the `tag` a tenant's pools use.
    /// Zero where the backend cannot tell.
    pub(crate) async fn sessions(
        &self,
        name: &DatabaseName,
        tag: &str,
    ) -> Result<Sessions, TenantDbError> {
        let Target::Server { pool, .. } = &self.target else {
            return Ok(Sessions::default());
        };
        sessions_in(pool, name.as_str(), tag).await
    }

    /// Whether the server knows `collation`; `None` when it cannot tell.
    pub async fn supports_collation(&self, collation: &Collation) -> Option<bool> {
        let Target::Server { pool, .. } = &self.target else {
            return None;
        };
        let stmt = pool.dialect().collation_exists_sql(collation)?;
        let rows: Vec<(i64,)> = crate::sql::raw_query_stmt(stmt, pool).await.ok()?;
        rows.first().map(|(n,)| *n > 0)
    }

    /// Refuse a database or login of these names that already exists,
    /// without creating anything. A name the admin cannot check passes.
    ///
    /// # Errors
    /// [`TenantDbError::DatabaseExists`] / [`TenantDbError::LoginExists`].
    pub async fn names_free(
        &self,
        name: &DatabaseName,
        login: &Login,
    ) -> Result<(), TenantDbError> {
        let pool = match &self.target {
            Target::Sqlite { dir } => {
                return if sqlite_file(dir, name).exists() {
                    Err(TenantDbError::DatabaseExists(name.clone()))
                } else {
                    Ok(())
                };
            }
            Target::Server { pool, .. } => pool,
        };
        if let Some(stmt) = pool.dialect().database_exists_sql(name) {
            let rows: Vec<(i64,)> = crate::sql::raw_query_stmt(stmt, pool)
                .await
                .unwrap_or_default();
            if rows.first().is_some_and(|(n,)| *n > 0) {
                return Err(TenantDbError::DatabaseExists(name.clone()));
            }
        }
        if login_exists(pool, login).await == Some(true) {
            return Err(TenantDbError::LoginExists(login.name().clone()));
        }
        Ok(())
    }

    /// Undo a [`Created`]: drop its database and login, ending sessions
    /// inside. Takes the value a create returned, so nothing that existed
    /// before can reach it.
    pub(crate) async fn roll_back(&self, created: Created) -> Result<(), TenantDbError> {
        match &self.target {
            Target::Sqlite { dir } => drop_sqlite(dir, &created.database).await,
            Target::Server { pool, .. } => {
                undo_create(pool, &created.database, created.login.as_ref()).await
            }
        }
    }

    /// An admin pool inside database `name`, for the caller to close;
    /// `None` for a SQLite directory.
    ///
    /// # Errors
    /// [`TenantDbError::Connect`].
    pub(crate) async fn connect_to(
        &self,
        name: &DatabaseName,
    ) -> Result<Option<Pool>, TenantDbError> {
        match &self.target {
            Target::Sqlite { .. } => Ok(None),
            Target::Server { .. } => self.open_inside(name.as_str()).await.map(Some),
        }
    }

    /// The admin pool; `None` for a SQLite directory.
    pub(crate) fn server_pool(&self) -> Option<&Pool> {
        match &self.target {
            Target::Server { pool, .. } => Some(pool),
            Target::Sqlite { .. } => None,
        }
    }

    /// An admin pool inside database `db`, whose name may hold `_`.
    ///
    /// # Errors
    /// [`TenantDbError::Unsupported`] for SQLite or a borrowed admin, or
    /// [`TenantDbError::Connect`].
    pub(crate) async fn connect_inside(&self, db: &DbIdent) -> Result<Pool, TenantDbError> {
        self.open_inside(db.as_str()).await
    }

    /// The one way into a database as the admin.
    async fn open_inside(&self, name: &str) -> Result<Pool, TenantDbError> {
        match &self.target {
            Target::Server {
                origin: Origin::Url { url, timeout },
                ..
            } => connect_to(url, name, *timeout).await,
            Target::Server {
                origin: Origin::Borrowed,
                ..
            } => Err(TenantDbError::Unsupported(BORROWED)),
            Target::Sqlite { .. } => {
                Err(TenantDbError::Unsupported("a SQLite tenant has no login"))
            }
        }
    }

    /// An admin over `pool`, such as the registry's in schema mode: no new
    /// pool on the request path, and [`Self::close`] leaves `pool` open.
    ///
    /// # Errors
    /// [`TenantDbError::Unsupported`] for SQLite, or a failed caps read.
    pub(crate) async fn over(pool: &Pool) -> Result<Self, TenantDbError> {
        let caps = ServerCaps::read(pool)
            .await?
            .ok_or(TenantDbError::Unsupported("this backend has no logins"))?;
        Ok(Self {
            target: Target::Server {
                pool: pool.clone(),
                origin: Origin::Borrowed,
                caps,
            },
            protected: Vec::new(),
            collation: None,
        })
    }

    /// The server's caps; `None` for a SQLite directory.
    pub(crate) fn caps(&self) -> Option<&ServerCaps> {
        match &self.target {
            Target::Server { caps, .. } => Some(caps),
            Target::Sqlite { .. } => None,
        }
    }

    /// Close the admin connection; a borrowed pool stays open.
    pub async fn close(self) {
        if let Target::Server {
            pool,
            origin: Origin::Url { .. },
            ..
        } = self.target
        {
            pool.close().await;
        }
    }
}

/// The admin at `url`, inside database `name`.
async fn connect_to(url: &str, name: &str, timeout: Duration) -> Result<Pool, TenantDbError> {
    Pool::connect_admin(url, Some(name), timeout)
        .await
        .map_err(TenantDbError::Connect)
}

/// Undo a failed create. `force` ends sessions inside the new database
/// (Postgres 13+): the admin's own just-closed one can still be exiting.
async fn undo_create(
    pool: &Pool,
    name: &DatabaseName,
    login: Option<&Login>,
) -> Result<(), TenantDbError> {
    drop_server(pool, name, login, true).await
}

/// Whether a failed CREATE login may have left one behind that is ours
/// to drop: an unclear failure, and the login was absent beforehand.
fn undo_login_after_failure(fault: Fault, existed_before: Option<bool>) -> bool {
    !matches!(fault, Fault::Exists | Fault::Denied) && existed_before == Some(false)
}

/// `Some(true)` when `login` exists; `None` when it cannot be checked.
async fn login_exists(pool: &Pool, login: &Login) -> Option<bool> {
    let stmt = pool.dialect().logins()?.login_exists_sql(login);
    let rows: Vec<(i64,)> = crate::sql::raw_query_stmt(stmt, pool).await.ok()?;
    rows.first().map(|(n,)| *n > 0)
}

/// Sessions open in database `db`, split by the `tag` a tenant's pools
/// use. Zero where the backend cannot tell.
pub(crate) async fn sessions_in(
    pool: &Pool,
    db: &str,
    tag: &str,
) -> Result<Sessions, TenantDbError> {
    let Some(stmt) = pool.dialect().database_sessions_sql(db, tag) else {
        return Ok(Sessions::default());
    };
    let rows: Vec<(i64, i64)> = crate::sql::raw_query_stmt(stmt, pool).await?;
    Ok(rows
        .into_iter()
        .next()
        .map(|(own, foreign)| Sessions { own, foreign })
        .unwrap_or_default())
}

/// Why [`drop_closed`] left the database in place.
#[derive(Debug)]
pub(crate) enum ClosedDropError {
    /// A session not tagged as this tenant's pools is open.
    Foreign,
    /// The tenant's own sessions were still there when the wait ran out.
    Busy,
    /// Another session held a lock on the database for all of [`drop_lock_wait`].
    Locked,
    Db(TenantDbError),
    /// `cause`, and new sessions could not be let in again.
    LeftClosed {
        cause: Box<ClosedDropError>,
        reopen: TenantDbError,
    },
}

impl ClosedDropError {
    /// As [`ServerAdmin::drop_database`] reports it for `name`.
    fn for_database(self, name: &DatabaseName) -> TenantDbError {
        match self {
            Self::Foreign | Self::Locked => TenantDbError::InUse(name.clone()),
            Self::Busy => TenantDbError::Busy(name.clone()),
            Self::Db(e) => e,
            Self::LeftClosed { cause, reopen } => TenantDbError::LeftClosed {
                database: name.clone(),
                cause: Box::new(cause.for_database(name)),
                reopen: Box::new(reopen),
            },
        }
    }
}

/// Past the org-change settle time, when no pod serves the tenant any more.
const DROP_GRACE: Duration = Duration::from_secs(5);
const DROP_RETRY_EVERY: Duration = Duration::from_millis(250);

/// How long a drop goes on: the settle time plus [`DROP_GRACE`].
fn drop_wait() -> Duration {
    super::resolver::org_change_settles_within() + DROP_GRACE
}

/// How long a purge's statement waits for another session's lock. Without
/// one PostgreSQL waits for ever and MySQL for a year.
pub(crate) fn drop_lock_wait() -> TableLockTimeout {
    TableLockTimeout::from_secs(drop_wait().as_secs()).unwrap_or_default()
}

/// Whether a drop heeds the foreign keys of other databases (MySQL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForeignKeys {
    Checked,
    /// For a tenant's database and its siblings, which all go.
    Ignored,
}

/// Run one statement of a drop on a connection of its own that waits at
/// most [`drop_lock_wait`] for a lock. The connection closes after, so no
/// other borrower gets its settings; behind a pooler in transaction mode
/// the server's connection would keep them.
pub(crate) async fn execute_bounded(
    pool: &Pool,
    sql: &str,
    fks: ForeignKeys,
) -> Result<(), ExecError> {
    let mut conn = pool.acquire().await?;
    bound_lock_waits(&mut conn).await?;
    if fks == ForeignKeys::Ignored {
        ignore_foreign_keys(&mut conn).await?;
    }
    crate::sql::raw_execute_on(sql, Vec::new(), &mut conn).await?;
    Ok(())
}

/// Bound every lock wait on `conn`, which then closes on drop.
pub(crate) async fn bound_lock_waits(conn: &mut crate::sql::PoolConn) -> Result<(), ExecError> {
    Ok(drop_lock_wait().on_conn(conn).await?)
}

/// Turn foreign key checks off on `conn`; call [`bound_lock_waits`] first,
/// so it never goes back to its pool like this.
pub(crate) async fn ignore_foreign_keys(conn: &mut crate::sql::PoolConn) -> Result<(), ExecError> {
    if let Some(sql) = conn.dialect().ignore_foreign_keys_sql() {
        crate::sql::raw_execute_on(sql, Vec::new(), conn).await?;
    }
    Ok(())
}

/// Drop each `(sql, what)` in one transaction, so all go or none
/// (Postgres). The wait's setting ends with it, also behind a pooler.
pub(crate) async fn drop_together(
    pool: &Pool,
    drops: &[(String, String)],
) -> Result<(), TenancyError> {
    let mut conn = pool.acquire().await?;
    let mut tx = drop_lock_wait().begin(&mut conn).await?;
    for (sql, what) in drops {
        crate::sql::raw_execute_tx(sql, Vec::new(), &mut tx)
            .await
            .map_err(|e| TenancyError::of_drop(e, || what.clone()))?;
    }
    tx.commit().await?;
    Ok(())
}

/// The statements that give `login` [`Rights::Migrate`] on database `name`.
fn own_database_grants(
    pool: &Pool,
    url: &str,
    caps: &ServerCaps,
    name: &DatabaseName,
    login: &Login,
) -> Result<Vec<AdminStmt>, TenantDbError> {
    let logins = pool
        .dialect()
        .logins()
        .ok_or(TenantDbError::Unsupported("this backend has no logins"))?;
    let server = ServerHost::of_url(url).ok_or(TenantDbError::Unsupported(
        "the admin URL has no host to reuse",
    ))?;
    let own = Grant::new(
        GrantTarget::Own(LoginScope::database(server, name.into())),
        Rights::Migrate,
    );
    logins
        .grant_sql(caps, &own, &login.account())
        .map_err(|_| TenantDbError::Unsupported("this backend has no tenant databases"))
}

/// Run `grants`: server-level ones on `pool`, the rest on a session inside
/// `name`, closed before returning, since a session inside blocks a drop.
async fn run_grants(
    pool: &Pool,
    url: &str,
    timeout: Duration,
    name: &DatabaseName,
    grants: &[AdminStmt],
    what: &'static str,
) -> Result<(), TenantDbError> {
    let (on_server, inside): (Vec<_>, Vec<_>) = grants.iter().partition(|g| g.at == At::Server);
    for g in &on_server {
        step(pool, &g.sql, what).await?;
    }
    if inside.is_empty() {
        return Ok(());
    }
    let db = connect_to(url, name.as_str(), timeout).await?;
    let mut res = Ok(());
    for g in &inside {
        res = step(&db, &g.sql, what).await;
        if res.is_err() {
            break;
        }
    }
    db.close().await;
    res
}

/// Drop `db`, ending the sessions tagged `tag` (the tenant's pools on any
/// pod) first. A foreign session refuses it before anything changes. Where
/// the backend can (Postgres), new sessions are refused next, so no pod
/// reconnects in between; on failure the database is set back as it was.
/// Rerunnable, also after a crash half-way.
pub(crate) async fn drop_closed(
    pool: &Pool,
    db: &crate::sql::server::BroughtDatabase,
    tag: &str,
    fks: ForeignKeys,
) -> Result<(), ClosedDropError> {
    let d = pool.dialect();
    let open = sessions_in(pool, db.as_str(), tag)
        .await
        .map_err(ClosedDropError::Db)?;
    if open.foreign > 0 {
        return Err(ClosedDropError::Foreign);
    }
    // `Some(false)`: a run that crashed half-way refused sessions already.
    let open_before = match d.database_allows_connections_sql(db.as_str()) {
        Some(stmt) => {
            let rows: Vec<(bool,)> = crate::sql::raw_query_stmt(stmt, pool)
                .await
                .map_err(|e| ClosedDropError::Db(e.into()))?;
            match rows.first() {
                // A run before this one dropped it.
                None => return Ok(()),
                Some((open,)) => Some(*open),
            }
        }
        None => None,
    };
    let close = d.allow_connections_sql(db.as_str(), false);
    if let (Some(true), Some(sql)) = (open_before, close) {
        match let_in_step(pool, &sql, "refuse new sessions").await {
            Ok(()) => {}
            Err(TenantDbError::Exec(e)) if fault(&e) == Fault::Missing => return Ok(()),
            Err(TenantDbError::Exec(e)) if fault(&e) == Fault::Locked => {
                return Err(ClosedDropError::Locked)
            }
            Err(e) => return Err(ClosedDropError::Db(e)),
        }
    }
    let Err(cause) = drop_ending_sessions(pool, db, tag, fks).await else {
        return Ok(());
    };
    let reopen = d.allow_connections_sql(db.as_str(), true);
    let (Some(true), Some(sql)) = (open_before, reopen) else {
        return Err(cause);
    };
    match let_in_step(pool, &sql, "let new sessions in again").await {
        Ok(()) => Err(cause),
        Err(reopen) => Err(ClosedDropError::LeftClosed {
            cause: Box::new(cause),
            reopen,
        }),
    }
}

/// End the tenant's sessions and drop, again while one is still exiting,
/// for at most [`drop_wait`].
async fn drop_ending_sessions(
    pool: &Pool,
    db: &crate::sql::server::BroughtDatabase,
    tag: &str,
    fks: ForeignKeys,
) -> Result<(), ClosedDropError> {
    let d = pool.dialect();
    let deadline = std::time::Instant::now() + drop_wait();
    loop {
        let open = sessions_in(pool, db.as_str(), tag)
            .await
            .map_err(ClosedDropError::Db)?;
        if open.foreign > 0 {
            return Err(ClosedDropError::Foreign);
        }
        if let Some(stmt) = d.end_sessions_sql(db.as_str(), tag) {
            crate::sql::raw_query_stmt::<(i64,)>(stmt, pool)
                .await
                .map_err(|e| ClosedDropError::Db(denied_or_exec(e, "end the tenant's sessions")))?;
        }
        match drop_step(pool, &db.drop_sql(d), fks).await {
            Ok(()) => return Ok(()),
            Err(TenantDbError::Exec(e)) if fault(&e) == Fault::Locked => {
                return Err(ClosedDropError::Locked)
            }
            Err(TenantDbError::Exec(e)) if fault(&e) == Fault::InUse => {
                if std::time::Instant::now() >= deadline {
                    return Err(ClosedDropError::Busy);
                }
                tokio::time::sleep(DROP_RETRY_EVERY).await;
            }
            Err(e) => return Err(ClosedDropError::Db(e)),
        }
    }
}

/// Database first: Postgres refuses to drop a role still granted one.
async fn drop_server(
    pool: &Pool,
    name: &DatabaseName,
    login: Option<&Login>,
    force: bool,
) -> Result<(), TenantDbError> {
    let d = pool.dialect();
    let forced = force.then(|| d.force_drop_database_sql(name)).flatten();
    if let Some(sql) = forced.or_else(|| d.drop_database_sql(name)) {
        drop_step(pool, &sql, ForeignKeys::Checked)
            .await
            .map_err(|e| match e {
                TenantDbError::Exec(ref x) if matches!(fault(x), Fault::InUse | Fault::Locked) => {
                    TenantDbError::InUse(name.clone())
                }
                other => other,
            })?;
    }
    if let Some(sql) = login.zip(d.logins()).map(|(l, e)| e.drop_login_sql(l)) {
        step(pool, &sql, "drop a login").await?;
    }
    Ok(())
}

/// A deterministic login name for `db`: the slug itself when it is a
/// valid login (MySQL's 32 characters, not `root`), else a prefix plus
/// a hash of the whole slug.
///
/// # Panics
/// Never: a slug prefix plus `-<hex>` always passes [`LoginName::new`].
#[must_use]
pub fn tenant_login_name(db: &DatabaseName) -> LoginName {
    use sha2::{Digest, Sha256};
    let slug = db.as_str();
    LoginName::new(slug).unwrap_or_else(|_| {
        let h = Sha256::digest(slug.as_bytes());
        // 15 + `-` + 16 hex digits = 32 characters.
        let head = slug[..slug.len().min(15)].trim_end_matches('-');
        let mut name = format!("{head}-");
        for b in &h[..8] {
            let _ = std::fmt::Write::write_fmt(&mut name, format_args!("{b:02x}"));
        }
        LoginName::new(name).expect("a slug prefix plus a hash is a valid login name")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Exists,
    Denied,
    InUse,
    /// A lock wait that ran out.
    Locked,
    Missing,
    Other,
}

/// Classified on the SQLSTATE (Postgres) or error number (MySQL); a denial
/// is the shared classifier's.
fn fault(e: &ExecError) -> Fault {
    if e.is_permission_denied() {
        return Fault::Denied;
    }
    if e.is_lock_wait() {
        return Fault::Locked;
    }
    let ExecError::Driver(sqlx::Error::Database(db)) = e else {
        return Fault::Other;
    };
    #[cfg(feature = "mysql")]
    if let Some(my) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return match my.number() {
            // 1007 database exists, 1396 CREATE USER failed (it exists).
            1007 | 1396 => Fault::Exists,
            _ => Fault::Other,
        };
    }
    pg_fault(db.code().as_deref(), db.constraint())
}

/// The Postgres decision, apart from the driver type so it can be tested.
fn pg_fault(code: Option<&str>, constraint: Option<&str>) -> Fault {
    match (code, constraint) {
        // duplicate_database, duplicate_object
        (Some("42P04" | "42710"), _) => Fault::Exists,
        // A concurrent create of the same name loses on the catalog index.
        (Some("23505"), Some("pg_database_datname_index" | "pg_authid_rolname_index")) => {
            Fault::Exists
        }
        // object_in_use
        (Some("55006"), _) => Fault::InUse,
        // invalid_catalog_name: no such database
        (Some("3D000"), _) => Fault::Missing,
        _ => Fault::Other,
    }
}

/// An "already exists" failure as the caller's typed error.
fn exists_as(e: TenantDbError, typed: impl FnOnce() -> TenantDbError) -> TenantDbError {
    match e {
        TenantDbError::Exec(ref x) if fault(x) == Fault::Exists => typed(),
        other => other,
    }
}

/// Run one DDL statement; a missing right becomes [`TenantDbError::Denied`].
async fn step(pool: &Pool, sql: &str, what: &'static str) -> Result<(), TenantDbError> {
    match crate::sql::raw_execute_pool(sql, Vec::new(), pool).await {
        Ok(_) => Ok(()),
        Err(e) => Err(denied_or_exec(e, what)),
    }
}

/// [`step`] for a drop: it waits a bounded time for another session's lock.
async fn drop_step(pool: &Pool, sql: &str, fks: ForeignKeys) -> Result<(), TenantDbError> {
    execute_bounded(pool, sql, fks)
        .await
        .map_err(|e| denied_or_exec(e, "drop a database"))
}

/// [`step`] for whether a database takes sessions (Postgres), bounded like
/// a drop; in a transaction, so the setting ends with it.
async fn let_in_step(pool: &Pool, sql: &str, what: &'static str) -> Result<(), TenantDbError> {
    let run = async {
        let mut conn = pool.acquire().await?;
        let mut tx = drop_lock_wait().begin(&mut conn).await?;
        crate::sql::raw_execute_tx(sql, Vec::new(), &mut tx).await?;
        tx.commit().await
    };
    run.await.map_err(|e| denied_or_exec(e, what))
}

fn denied_or_exec(e: ExecError, what: &'static str) -> TenantDbError {
    match fault(&e) {
        Fault::Denied => TenantDbError::Denied {
            step: what,
            detail: e.to_string(),
        },
        _ => TenantDbError::Exec(e),
    }
}

/// The admin URL's server and TLS keys, with `login` and `db`.
fn tenant_url(
    admin_url: &str,
    login: &Login,
    password: &LoginPassword,
    db: &DatabaseName,
) -> Result<String, TenantDbError> {
    let url = super::logins::TenantUrl::on_server(admin_url, db.as_str())
        .map_err(|_| TenantDbError::Unsupported("the admin URL has no host to reuse"))?;
    Ok(url
        .with_userinfo(login.name().as_str(), Some(password.expose()))
        .expose()
        .to_owned())
}

fn sqlite_file(dir: &Path, db: &DatabaseName) -> PathBuf {
    dir.join(format!("{db}.db"))
}

/// sqlx percent-decodes the path, so `%`, `?` and `#` are encoded.
fn sqlite_url(path: &Path) -> Result<String, TenantDbError> {
    let path = path.to_str().ok_or(TenantDbError::Unsupported(
        "the SQLite directory is not UTF-8",
    ))?;
    let mut out = String::from("sqlite://");
    for c in path.chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out.push_str("?mode=rwc");
    Ok(out)
}

/// `create_new`, so an existing file is refused without a race.
fn create_sqlite(dir: &Path, name: &DatabaseName) -> Result<Created, TenantDbError> {
    let path = sqlite_file(dir, name);
    let url = sqlite_url(&path)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(TenantDbError::DatabaseExists(name.clone()));
        }
        Err(e) => return Err(e.into()),
    }
    Ok(Created {
        database: name.clone(),
        login: None,
        url,
    })
}

async fn drop_sqlite(dir: &Path, name: &DatabaseName) -> Result<(), TenantDbError> {
    drop_sqlite_file(&sqlite_file(dir, name)).await
}

/// Delete a SQLite database file and its side files; a missing one is fine.
pub(crate) async fn drop_sqlite_file(path: &Path) -> Result<(), TenantDbError> {
    let path = path.to_path_buf();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.clone().into_os_string();
        file.push(suffix);
        remove_closing_file(Path::new(&file)).await?;
    }
    for file in crate::migrate::sqlite_side_files(&path) {
        remove_closing_file(&file).await?;
    }
    Ok(())
}

/// Remove `file`, retrying briefly: on Windows a just-closed handle can
/// keep it locked (os error 32) for a moment. A missing file is fine.
async fn remove_closing_file(file: &Path) -> std::io::Result<()> {
    const TRIES: u32 = 10;
    for attempt in 1..=TRIES {
        match std::fs::remove_file(file) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if attempt == TRIES => return Err(e),
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
    Ok(())
}

/// The directory exists and a file can be made in it.
fn probe_dir(dir: &Path) -> PrivilegeReport {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let probe = dir.join(format!(".rustango-probe-{nanos}"));
    let writable = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    if writable {
        let _ = std::fs::remove_file(&probe);
    }
    PrivilegeReport {
        backend: DialectKind::Sqlite,
        server_version: None,
        pg_major: None,
        can_login: dir.is_dir(),
        login_error: None,
        can_create_database: writable,
        can_create_user: true,
        can_grant: true,
        rights_read: true,
        account: None,
        dir: Some(dir.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::server::mysql_privileges_on;
    #[cfg(feature = "postgres")]
    use crate::sql::Dialect as _;

    fn db(s: &str) -> DatabaseName {
        DatabaseName::new(s).unwrap()
    }

    #[test]
    fn login_name_fits_mysql() {
        assert_eq!(tenant_login_name(&db("acme-shop")).as_str(), "acme-shop");
        let long = db(&format!("{}-x", "a".repeat(40)));
        let other = db(&format!("{}-y", "a".repeat(40)));
        let (l1, l2) = (tenant_login_name(&long), tenant_login_name(&other));
        assert!(l1.as_str().len() <= 32);
        assert_ne!(l1, l2);
        assert_eq!(l1, tenant_login_name(&long));
        // A valid slug that is a reserved login gets the hashed form.
        assert!(tenant_login_name(&db("root")).as_str().starts_with("root-"));
        // 64 bits of hash, still within MySQL's 32 characters.
        let (_, hash) = l1.as_str().rsplit_once('-').unwrap();
        assert_eq!(hash.len(), 16, "{l1}");
        assert_eq!(l1.as_str().len(), 32, "{l1}");
    }

    #[test]
    fn concurrent_create_races_count_as_exists() {
        assert!(pg_fault(Some("42P04"), None) == Fault::Exists);
        assert!(pg_fault(Some("23505"), Some("pg_database_datname_index")) == Fault::Exists);
        assert!(pg_fault(Some("23505"), Some("pg_authid_rolname_index")) == Fault::Exists);
        assert!(pg_fault(Some("23505"), Some("users_email_key")) == Fault::Other);
        assert!(pg_fault(Some("55006"), None) == Fault::InUse);
        assert!(pg_fault(Some("3D000"), None) == Fault::Missing);
    }

    /// Only a login this call may have made is dropped after a failure.
    #[test]
    fn an_unclear_create_login_failure_drops_only_a_new_login() {
        assert!(undo_login_after_failure(Fault::Other, Some(false)));
        assert!(!undo_login_after_failure(Fault::Other, Some(true)));
        assert!(!undo_login_after_failure(Fault::Other, None));
        assert!(!undo_login_after_failure(Fault::Exists, Some(false)));
        assert!(!undo_login_after_failure(Fault::Denied, Some(false)));
    }

    #[test]
    fn dual_passwords_need_mysql_8_0_14() {
        let report = |backend, v: &str| PrivilegeReport {
            backend,
            server_version: Some(v.into()),
            ..PrivilegeReport::refused(
                backend,
                ConnectDiagnosis {
                    fault: ConnectFault::AuthFailed,
                    endpoint: String::new(),
                    detail: String::new(),
                },
            )
        };
        assert!(report(DialectKind::Mysql, "8.0.14").dual_passwords());
        assert!(report(DialectKind::Mysql, "8.4.2-log").dual_passwords());
        assert!(!report(DialectKind::Mysql, "8.0.13").dual_passwords());
        assert!(!report(DialectKind::Mysql, "5.7.44").dual_passwords());
        assert!(!report(DialectKind::Mysql, "11.4.2-MariaDB-ubu2404").dual_passwords());
        assert!(!report(DialectKind::Postgres, "16.4").dual_passwords());
    }

    #[test]
    fn delete_history_only_on_mariadb_10_3_4() {
        assert!(has_delete_history("11.8.9-MariaDB-ubu2404"));
        assert!(has_delete_history("10.3.4-MariaDB"));
        assert!(has_delete_history("5.5.5-10.11.2-MariaDB"));
        assert!(!has_delete_history("10.3.3-MariaDB"));
        assert!(!has_delete_history("10.2.44-MariaDB-log"));
        assert!(!has_delete_history("8.0.46"));
    }

    #[test]
    fn an_account_splits_on_the_last_at() {
        let a = split_account("ops@corp@10.0.%", true);
        assert_eq!(
            (a.user.as_str(), a.host.as_deref()),
            ("ops@corp", Some("10.0.%"))
        );
        let a = split_account("app@x", false);
        assert_eq!((a.user.as_str(), a.host), ("app@x", None));
    }

    #[test]
    fn mariadb_grant_needs_delete_history() {
        let mut rows: Vec<(String, bool)> = MYSQL_DB_PRIVILEGES
            .iter()
            .map(|p| ((*p).to_owned(), true))
            .collect();
        assert!(mysql_can_grant(&rows, false));
        assert!(!mysql_can_grant(&rows, true));
        rows.push(("DELETE HISTORY".into(), true));
        assert!(mysql_can_grant(&rows, true));
        rows[0].1 = false;
        assert!(!mysql_can_grant(&rows, false));
    }

    /// Lines as MySQL 8 and MariaDB 11 print them, roles included.
    #[test]
    fn show_grants_lines_give_global_rights() {
        let lines = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let rights = |rows: &[(String, bool)], mariadb: bool| {
            let has = |p: &str| rows.iter().any(|(r, _)| r == p);
            (
                has("CREATE") && has("DROP"),
                has("CREATE USER"),
                mysql_can_grant(rows, mariadb),
            )
        };
        // The scaffold's app login: its own databases only.
        let app = mysql_global_privileges(&lines(&[
            "GRANT USAGE ON *.* TO `rustango`@`%`",
            "GRANT ALL PRIVILEGES ON `rustango\\_%`.* TO `rustango`@`%`",
        ]));
        assert_eq!(rights(&app, false), (false, false, false));
        // MySQL folds an active role's rights into the user's line.
        let role = mysql_global_privileges(&lines(&[
            "GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, REFERENCES, INDEX, ALTER, \
             CREATE TEMPORARY TABLES, LOCK TABLES, EXECUTE, CREATE VIEW, SHOW VIEW, \
             CREATE ROUTINE, ALTER ROUTINE, CREATE USER, EVENT, TRIGGER ON *.* TO `u`@`%` \
             WITH GRANT OPTION",
            "GRANT APPLICATION_PASSWORD_ADMIN,AUDIT_ADMIN ON *.* TO `u`@`%` WITH GRANT OPTION",
            "GRANT `dba`@`%` TO `u`@`%`",
        ]));
        assert_eq!(rights(&role, false), (true, true, true));
        // MariaDB prints each role, nested ones too; the hash is skipped.
        let maria = mysql_global_privileges(&lines(&[
            "GRANT `outer_r` TO `u2`@`%`",
            "GRANT USAGE ON *.* TO `u2`@`%` IDENTIFIED BY PASSWORD '*B27918D2D9402882'",
            "GRANT `dba` TO `outer_r`",
            "GRANT ALL PRIVILEGES ON *.* TO `dba` WITH GRANT OPTION",
            "GRANT PROXY ON ``@`%` TO `root`@`%` WITH GRANT OPTION",
        ]));
        assert_eq!(rights(&maria, true), (true, true, true));
        // Rights without GRANT OPTION cannot be handed on.
        let no_opt = mysql_global_privileges(&lines(&["GRANT ALL PRIVILEGES ON *.* TO `u`@`%`"]));
        assert_eq!(rights(&no_opt, false), (true, true, false));
    }

    /// A database grant covers a sibling as MySQL matches it: an escaped
    /// `\_` only itself, a bare `_` or `%` as a wildcard.
    #[test]
    fn show_grants_lines_give_rights_on_one_database() {
        let lines: Vec<String> = [
            "GRANT USAGE ON *.* TO `t`@`%`",
            "GRANT SELECT, INSERT ON `acme\\_dw`.* TO `t`@`%`",
            "GRANT ALL PRIVILEGES ON `beta_dw`.* TO `t`@`%`",
            "GRANT DROP ON `gam%`.* TO `t`@`%`",
            "GRANT ALTER ON `odd``name`.* TO `t`@`%`",
            "GRANT DELETE ON `acme_dw`.`facts` TO `t`@`%`",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let on = |db: &str| {
            let mut p = mysql_privileges_on(&lines, db);
            p.sort();
            p.dedup();
            p
        };
        assert_eq!(on("acme_dw"), ["INSERT", "SELECT", "USAGE"]);
        assert_eq!(on("acmexdw"), ["USAGE"], "an escaped `_` is literal");
        assert!(
            on("betaxdw").contains(&"ALTER".to_owned()),
            "a bare `_` is a wildcard"
        );
        assert!(on("gamma_dw").contains(&"DROP".to_owned()));
        assert_eq!(on("odd`name"), ["ALTER", "USAGE"]);
        assert_eq!(on("other"), ["USAGE"]);
    }

    #[test]
    fn postgres_before_15_cannot_provision() {
        let mut r = PrivilegeReport {
            backend: DialectKind::Postgres,
            server_version: Some("14.9".into()),
            pg_major: pg_major("14.9 (Debian 14.9-1)"),
            can_login: true,
            login_error: None,
            can_create_database: true,
            can_create_user: true,
            can_grant: true,
            rights_read: true,
            account: None,
            dir: None,
        };
        assert_eq!(r.pg_major, Some(14));
        assert!(!r.can_provision());
        assert!(r.blocker().is_some_and(|b| b.contains("15")));
        r.pg_major = pg_major("16.15");
        assert!(r.can_provision(), "{:?}", r.blocker());
    }

    /// The rollback drop ends sessions inside the new database.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn rollback_drops_a_database_with_a_session_open() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let admin = ServerAdmin::connect(&url, Duration::from_secs(10))
            .await
            .unwrap();
        let Target::Server { pool, .. } = &admin.target else {
            unreachable!()
        };
        let name = db(&format!("rt{}-force", std::process::id()));
        let login = Login::new(tenant_login_name(&name));
        admin.drop_tenant_database(&name, &login).await.unwrap();
        let created = admin
            .create_tenant_database(&name, &login, &LoginPassword::generate())
            .await
            .unwrap();
        let session = Pool::connect(created.url()).await.unwrap();
        crate::sql::raw_execute_pool("SELECT 1", Vec::new(), &session)
            .await
            .unwrap();
        undo_create(pool, &name, Some(&login))
            .await
            .expect("rollback drop");
        session.close().await;
        let gone = Pool::connect_admin(&url, Some(name.as_str()), Duration::from_secs(10)).await;
        assert!(gone.is_err(), "the database survived");
    }

    /// A scratch tenant database on `DATABASE_URL`, dropped by [`Self::done`]
    /// or, after a panic, by the next run's [`Self::new`].
    #[cfg(feature = "postgres")]
    struct ScratchDrop {
        url: String,
        admin: ServerAdmin,
        name: DatabaseName,
        login: Login,
        tenant_url: String,
    }

    #[cfg(feature = "postgres")]
    impl ScratchDrop {
        async fn new(tag: &str) -> Option<Self> {
            let url = std::env::var("DATABASE_URL").ok()?;
            let admin = ServerAdmin::connect(&url, Duration::from_secs(10))
                .await
                .unwrap();
            let name = db(&format!("rt{}-{tag}", std::process::id()));
            let login = Login::new(tenant_login_name(&name));
            admin.drop_tenant_database(&name, &login).await.unwrap();
            let created = admin
                .create_tenant_database(&name, &login, &LoginPassword::generate())
                .await
                .unwrap();
            let tenant_url = created.url().to_owned();
            Some(Self {
                url,
                admin,
                name,
                login,
                tenant_url,
            })
        }

        fn pool(&self) -> &Pool {
            let Target::Server { pool, .. } = &self.admin.target else {
                unreachable!()
            };
            pool
        }

        async fn allows_connections(&self) -> bool {
            let stmt = crate::sql::Postgres
                .database_allows_connections_sql(self.name.as_str())
                .unwrap();
            let rows: Vec<(bool,)> = crate::sql::raw_query_stmt(stmt, self.pool()).await.unwrap();
            rows[0].0
        }

        async fn set_allow(&self, allow: bool) {
            let sql = crate::sql::Postgres
                .allow_connections_sql(self.name.as_str(), allow)
                .unwrap();
            crate::sql::raw_execute_pool(&sql, Vec::new(), self.pool())
                .await
                .unwrap();
        }

        async fn done(self) {
            self.set_allow(true).await;
            let force = crate::sql::Postgres
                .force_drop_database_sql(&self.name)
                .unwrap();
            crate::sql::raw_execute_pool(&force, Vec::new(), self.pool())
                .await
                .unwrap();
            self.admin
                .drop_tenant_database(&self.name, &self.login)
                .await
                .unwrap();
        }
    }

    /// A foreign session refuses the drop before anything changes: a
    /// database a crashed run left closed stays closed.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_closed_drop_refused_up_front_changes_nothing() {
        let Some(t) = ScratchDrop::new("upfront").await else {
            return;
        };
        let foreign = Pool::connect(&t.tenant_url).await.unwrap();
        let one = crate::sql::raw_execute_pool("SELECT 1", Vec::new(), &foreign).await;
        t.set_allow(false).await;
        let refused = drop_closed(
            t.pool(),
            &(&t.name).into(),
            "rustango-tenant:0",
            ForeignKeys::Checked,
        )
        .await;
        let open = t.allows_connections().await;
        foreign.close().await;
        t.done().await;
        one.unwrap();
        assert!(
            matches!(refused, Err(ClosedDropError::Foreign)),
            "{refused:?}"
        );
        assert!(!open, "the drop let sessions in");
    }

    /// A drop refused after new sessions were refused lets them in again.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_closed_drop_refused_after_closing_lets_sessions_in_again() {
        use crate::sql::sqlx::Connection as _;
        let Some(t) = ScratchDrop::new("reopen").await else {
            return;
        };
        // The ALTER waits on `pg_database` while a foreign session opens.
        let mut hold = sqlx::PgConnection::connect(&t.url).await.unwrap();
        sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_database IN SHARE MODE")
            .execute(&mut hold)
            .await
            .unwrap();
        let foreign_in = async {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                     AND query ~* '^ALTER DATABASE' AND strpos(query, $1) > 0",
                )
                .bind(t.name.as_str())
                .fetch_one(&mut hold)
                .await
                .unwrap();
                if waiting > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let foreign = Pool::connect(&t.tenant_url).await;
            let _ = sqlx::raw_sql("COMMIT").execute(&mut hold).await;
            foreign
        };
        let target = (&t.name).into();
        let (refused, foreign) = tokio::join!(
            drop_closed(t.pool(), &target, "rustango-tenant:0", ForeignKeys::Checked),
            foreign_in
        );
        let open = t.allows_connections().await;
        if let Ok(f) = &foreign {
            f.close().await;
        }
        t.done().await;
        foreign.expect("a foreign session opened while the ALTER waited");
        assert!(
            matches!(refused, Err(ClosedDropError::Foreign)),
            "{refused:?}"
        );
        assert!(open, "new sessions are still refused");
    }

    #[test]
    fn tenant_url_swaps_login_and_database_and_keeps_tls() {
        let login = Login::new(LoginName::new("acme-shop").unwrap());
        let pw = LoginPassword::new("p@ss/w'rd").unwrap();
        let url = tenant_url(
            "postgres://admin:se/cret@db.internal:5432/postgres?sslmode=require&user=x",
            &login,
            &pw,
            &db("acme-shop"),
        )
        .unwrap();
        assert_eq!(
            url,
            "postgres://acme-shop:p%40ss%2Fw%27rd@db.internal:5432/acme-shop?sslmode=require"
        );
        let url = tenant_url("mysql://root@h:3306", &login, &pw, &db("a")).unwrap();
        assert_eq!(url, "mysql://acme-shop:p%40ss%2Fw%27rd@h:3306/a");
    }

    #[test]
    fn created_debug_hides_the_password() {
        let c = Created {
            database: db("a"),
            login: None,
            url: "postgres://a:topsecret@h/a".into(),
        };
        assert!(!format!("{c:?}").contains("topsecret"));
    }
}
