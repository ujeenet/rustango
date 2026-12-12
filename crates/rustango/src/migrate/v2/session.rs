//! The DDL session of an autocommit unit (6.3) and reaping it on resume
//! (6.5): a dead client does not stop its DDL, so the next run ends the
//! recorded session before it probes.
//!
//! Hand-written per backend, as the ledger: these are server catalog calls.

use crate::migrate::LockWaitScope as Scope;
use crate::migrate::MigrateError;
use crate::sql::Pool;
use crate::sql::{PoolConn, PooledConn};

/// The server session an autocommit unit ran on; stored in the ledger's
/// `session` column while the unit runs. SQLite has none.
/// Stored format: additive; a new backend fails older readers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub(crate) enum Session {
    /// `pid` and `backend_start` together: a pid alone is reused. The
    /// unit's statements: a pooler's server connection serves other clients
    /// too, so the backend must run one of them (none recorded: not checked).
    Postgres {
        pid: i64,
        backend_start: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        statements: Vec<String>,
    },
    /// `CONNECTION_ID()`, with what proves a live thread is still this one:
    /// the server (`@@server_uuid`, start time from `Uptime`), the user and
    /// the unit's statement, which names its table.
    Mysql {
        id: u64,
        server_uuid: String,
        server_started: i64,
        user: String,
        statement: String,
    },
}

impl std::fmt::Display for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Postgres { pid, .. } => write!(f, "pid {pid}"),
            Self::Mysql { id, .. } => write!(f, "thread {id}"),
        }
    }
}

/// A runner-owned connection for one autocommit unit, closed after it, and
/// its session. PG asks the server to check for a gone client every second.
pub(crate) struct DdlConn {
    conn: PoolConn,
    pub(crate) session: Option<Session>,
}

impl DdlConn {
    /// `statements` are what the unit runs on it: they prove the session
    /// is still the unit's (MySQL by its single statement).
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn open(
        pool: &Pool,
        statements: &[String],
        lock: crate::migrate::TableLockTimeout,
    ) -> Result<Self, MigrateError> {
        // SQLite has no DDL session: it is not read there.
        let _ = statements;
        let mut conn = pool.acquire().await?;
        conn.close_on_drop();
        // The DDL lock timeout (6.6); session-wide, the connection closes after.
        lock.on_conn(&mut conn).await?;
        if let Some(sql) = no_statement_timeout(conn.dialect().kind(), Scope::Session) {
            execute(&mut conn, sql).await?;
        }
        let session = match conn.conn() {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => {
                use sqlx::Executor as _;
                // PG 14+; older servers lack the setting and keep the default.
                let _ = (&mut **c)
                    .execute(sqlx::raw_sql("SET client_connection_check_interval = 1000"))
                    .await;
                let (pid, backend_start): (i32, String) =
                    sqlx::query_as(PG_SESSION_SQL).fetch_one(&mut **c).await?;
                Some(Session::Postgres {
                    pid: i64::from(pid),
                    backend_start,
                    statements: statements.to_vec(),
                })
            }
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => {
                let (id, user): (u64, String) = sqlx::query_as(
                    "SELECT CONNECTION_ID(), SUBSTRING_INDEX(CURRENT_USER(), '@', 1)",
                )
                .fetch_one(&mut **c)
                .await?;
                let (server_uuid, server_started) = mysql_server(&mut **c).await?;
                Some(Session::Mysql {
                    id,
                    server_uuid,
                    server_started,
                    user,
                    statement: statements.first().cloned().unwrap_or_default(),
                })
            }
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(_) => None,
        };
        Ok(Self { conn, session })
    }

    /// One statement, unprepared, committing on its own.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn execute(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        execute(&mut self.conn, sql).await
    }
}

/// What lifts the statement timeout for a schema unit: a role or database
/// default (`statement_timeout`, `max_execution_time`) must not kill a long
/// DDL or index build. Data units set their own. SQLite has none.
pub(crate) fn no_statement_timeout(
    kind: crate::sql::DialectKind,
    scope: Scope,
) -> Option<&'static str> {
    match (kind, scope) {
        (crate::sql::DialectKind::Postgres, Scope::Tx) => Some("SET LOCAL statement_timeout = 0"),
        (crate::sql::DialectKind::Postgres, Scope::Session) => Some("SET statement_timeout = 0"),
        // Always the session's: its connection closes after the unit.
        (crate::sql::DialectKind::Mysql, _) => Some("SET SESSION max_execution_time = 0"),
        _ => None,
    }
}

/// MySQL server identity: `@@server_uuid` and its start time (now - Uptime).
#[cfg(feature = "mysql")]
async fn mysql_server(c: &mut sqlx::MySqlConnection) -> Result<(String, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT @@server_uuid, CAST(UNIX_TIMESTAMP() - VARIABLE_VALUE AS SIGNED) \
         FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'",
    )
    .fetch_one(c)
    .await
}

/// The DDL session's last statement before the unit's own.
const PG_SESSION_SQL: &str =
    "SELECT pid, backend_start::text FROM pg_stat_activity WHERE pid = pg_backend_pid()";

/// Whether a backend's `pg_stat_activity.query` is the unit's: one of its
/// statements (the view cuts long text), or the session read before them.
fn pg_runs_unit(query: &str, statements: &[String]) -> bool {
    let q = query.trim();
    q == PG_SESSION_SQL || (!q.is_empty() && statements.iter().any(|s| s.trim().starts_with(q)))
}

/// Start times read twice can differ by the second that ticked between.
const START_SLACK_SECS: i64 = 2;

async fn execute(conn: &mut PoolConn, sql: &str) -> Result<(), sqlx::Error> {
    use sqlx::Executor as _;
    match conn.conn() {
        #[cfg(feature = "postgres")]
        PooledConn::Postgres(c) => (&mut **c)
            .execute(crate::sql::audited::raw_sql(sql.to_owned()))
            .await
            .map(drop),
        #[cfg(feature = "mysql")]
        PooledConn::Mysql(c) => (&mut **c)
            .execute(crate::sql::audited::raw_sql(sql.to_owned()))
            .await
            .map(drop),
        #[cfg(feature = "sqlite")]
        PooledConn::Sqlite(c) => (&mut **c)
            .execute(crate::sql::audited::raw_sql(sql.to_owned()))
            .await
            .map(drop),
    }
}

/// Why a recorded session could not be ended.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReapError {
    #[error(
        "cannot end the previous DDL session ({0}), which belongs to another role: run as that \
         role, or {1}"
    )]
    NoRights(Session, &'static str),
    #[error("previous DDL session {0} still running after {1:?}; the ledger is untouched")]
    StillRunning(Session, std::time::Duration),
    #[error(
        "the recorded DDL session ({0}) is not provably the one there now: {1}; it was not \
         ended, and the ledger is untouched"
    )]
    Mismatch(Session, String),
    #[error(transparent)]
    Db(#[from] MigrateError),
}

/// What reaping found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reaped {
    /// The session was ended, or is provably gone.
    Gone,
    /// It ran on another server (a failover), accepted with
    /// `--accept-failover`: not ended; the probe decides. The diff says why.
    Failover(String),
}

/// End `s` if it still runs, then wait until it is gone, at most `wait`.
///
/// # Errors
/// Missing rights to end it, a session that outlives `wait`, or a driver failure.
pub(crate) async fn reap(
    pool: &Pool,
    s: &Session,
    wait: std::time::Duration,
    accept_failover: bool,
) -> Result<Reaped, ReapError> {
    match s {
        Session::Postgres {
            pid,
            backend_start,
            statements,
        } => {
            let binds = || {
                vec![
                    crate::core::SqlValue::I64(*pid),
                    crate::core::SqlValue::String(backend_start.clone()),
                ]
            };
            const PG_GRANT: &str = "GRANT pg_signal_backend, pg_read_all_stats TO the migrate role";
            // Another role's session shows its pid but hides its start: it
            // cannot be told from a reused pid, so it is never taken as gone.
            let seen: Vec<(Option<String>, Option<String>)> = crate::sql::raw_query_pool(
                "SELECT backend_start::text, query FROM pg_stat_activity WHERE pid = $1",
                vec![crate::core::SqlValue::I64(*pid)],
                pool,
            )
            .await
            .map_err(MigrateError::from)?;
            match seen.first() {
                None => return Ok(Reaped::Gone),
                Some((None, _)) => return Err(ReapError::NoRights(s.clone(), PG_GRANT)),
                Some((Some(start), _)) if start != backend_start => return Ok(Reaped::Gone),
                Some((_, query)) if !statements.is_empty() => {
                    let query = query.as_deref().unwrap_or("");
                    if !pg_runs_unit(query, statements) {
                        return Err(ReapError::Mismatch(
                            s.clone(),
                            format!("pid {pid} now runs `{query}`, not the unit's statement"),
                        ));
                    }
                }
                Some(_) => {}
            }
            // Only when pid and start still match: a pid alone may be reused.
            let ended: Result<Vec<(bool,)>, _> = crate::sql::raw_query_pool(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE pid = $1 AND backend_start::text = $2",
                binds(),
                pool,
            )
            .await;
            if let Err(e) = ended {
                if sqlstate(&e).as_deref() == Some("42501") {
                    return Err(ReapError::NoRights(s.clone(), PG_GRANT));
                }
                return Err(MigrateError::from(e).into());
            }
            gone(wait, s, || async {
                let n: Vec<(i64,)> = crate::sql::raw_query_pool(
                    "SELECT COUNT(*) FROM pg_stat_activity \
                     WHERE pid = $1 AND backend_start::text = $2",
                    binds(),
                    pool,
                )
                .await
                .map_err(MigrateError::from)?;
                Ok(n.first().map_or(0, |r| r.0) == 0)
            })
            .await
        }
        Session::Mysql {
            id,
            server_uuid,
            server_started,
            user,
            statement,
        } => {
            let mut conn = pool.acquire().await.map_err(MigrateError::from)?;
            let MysqlNow {
                uuid: uuid_now,
                started: started_now,
                user: user_now,
                sees_all,
                seen,
            } = mysql_now(&mut conn, *id)
                .await
                .map_err(MigrateError::Driver)?;
            // Another server, or the same one restarted: thread ids restart too.
            let diff = format!(
                "the server is {uuid_now} started at {started_now}, the session ran on \
                 {server_uuid} started at {server_started}"
            );
            if &uuid_now != server_uuid {
                // A failover: the old server may still run the DDL; nothing here can end it.
                if accept_failover {
                    return Ok(Reaped::Failover(diff));
                }
                return Err(ReapError::Mismatch(
                    s.clone(),
                    format!("{diff}; pass --accept-failover <reason> if the old server is gone"),
                ));
            }
            if started_now > server_started + START_SLACK_SECS {
                // The server restarted since: every thread of the old run is gone.
                return Ok(Reaped::Gone);
            }
            if (started_now - server_started).abs() > START_SLACK_SECS {
                return Err(ReapError::Mismatch(s.clone(), diff));
            }
            match seen {
                // Gone, if it was ours to see; another user's thread needs PROCESS.
                None if &user_now == user || sees_all => return Ok(Reaped::Gone),
                None => {
                    return Err(ReapError::NoRights(
                        s.clone(),
                        "GRANT CONNECTION_ADMIN, PROCESS ON *.* TO the migrate user",
                    ))
                }
                Some((u, info))
                    if &u != user || info.as_deref().map(str::trim) != Some(statement.trim()) =>
                {
                    return Err(ReapError::Mismatch(
                        s.clone(),
                        format!(
                            "thread {id} now runs `{}` as `{u}`, not the unit's statement as `{user}`",
                            info.as_deref().unwrap_or("nothing")
                        ),
                    ));
                }
                Some(_) => {}
            }
            match execute(&mut conn, &format!("KILL {id}")).await {
                Ok(()) => {}
                // 1094: no such thread, it is already gone.
                Err(e) if mysql_code(&e) == Some(1094) => return Ok(Reaped::Gone),
                // 1095: not the owner, and no CONNECTION_ADMIN.
                Err(e) if mysql_code(&e) == Some(1095) => {
                    return Err(ReapError::NoRights(
                        s.clone(),
                        "GRANT CONNECTION_ADMIN, PROCESS ON *.* TO the migrate user",
                    ))
                }
                Err(e) => return Err(MigrateError::Driver(e).into()),
            }
            drop(conn);
            gone(wait, s, || async {
                let n: Vec<(i64,)> = crate::sql::raw_query_pool(
                    "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID = ?",
                    vec![crate::core::SqlValue::I64(
                        i64::try_from(*id).unwrap_or(i64::MAX),
                    )],
                    pool,
                )
                .await
                .map_err(MigrateError::from)?;
                Ok(n.first().map_or(0, |r| r.0) == 0)
            })
            .await
        }
    }
}

/// The server identity, the current user and what thread `id` runs, if visible.
#[cfg_attr(
    not(any(feature = "postgres", feature = "sqlite")),
    allow(irrefutable_let_patterns, unreachable_code)
)]
async fn mysql_now(conn: &mut PoolConn, id: u64) -> Result<MysqlNow, sqlx::Error> {
    #[cfg(feature = "mysql")]
    if let PooledConn::Mysql(c) = conn.conn() {
        let (uuid, started) = mysql_server(&mut **c).await?;
        // PROCESS shows every user's threads: this login's own grant, or
        // another user's thread in view, proves it.
        let me = "SUBSTRING_INDEX(CURRENT_USER(), '@', 1)";
        let sql = format!(
            "SELECT {me}, EXISTS (SELECT 1 FROM information_schema.USER_PRIVILEGES \
             WHERE PRIVILEGE_TYPE = 'PROCESS' AND {} = {me}) \
             OR EXISTS (SELECT 1 FROM information_schema.PROCESSLIST WHERE USER <> {me})",
            super::ledger::GRANTEE_USER
        );
        let (user, sees_all): (String, bool) = crate::sql::audited::query_as(sql)
            .fetch_one(&mut **c)
            .await?;
        let seen: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT USER, INFO FROM information_schema.PROCESSLIST WHERE ID = ?")
                .bind(id)
                .fetch_optional(&mut **c)
                .await?;
        return Ok(MysqlNow {
            uuid,
            started,
            user,
            sees_all,
            seen,
        });
    }
    let _ = (conn, id);
    Err(sqlx::Error::Protocol(
        "a MySQL session on another backend".into(),
    ))
}

/// The server, login and thread as seen now, to compare with a recorded session.
struct MysqlNow {
    uuid: String,
    started: i64,
    user: String,
    /// The login sees every user's threads.
    sees_all: bool,
    /// The thread's user and statement, if visible.
    seen: Option<(String, Option<String>)>,
}

async fn gone<F, Fut>(
    wait: std::time::Duration,
    s: &Session,
    is_gone: F,
) -> Result<Reaped, ReapError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<bool, MigrateError>>,
{
    let until = std::time::Instant::now() + wait;
    loop {
        if is_gone().await? {
            return Ok(Reaped::Gone);
        }
        if std::time::Instant::now() >= until {
            return Err(ReapError::StillRunning(s.clone(), wait));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

fn sqlstate(e: &crate::sql::ExecError) -> Option<String> {
    match e {
        crate::sql::ExecError::Driver(sqlx::Error::Database(d)) => d.code().map(|c| c.into_owned()),
        _ => None,
    }
}

fn mysql_code(e: &sqlx::Error) -> Option<u16> {
    #[cfg(feature = "mysql")]
    if let Some(d) = e.as_database_error() {
        if let Some(m) = d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
            return Some(m.number());
        }
    }
    let _ = e;
    None
}
