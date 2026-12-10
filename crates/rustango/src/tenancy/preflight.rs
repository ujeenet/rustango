//! Reaching a tenant's database *before* anything is written to the
//! registry.
//!
//! `create-tenant` used to take `--database-url` on faith: it inserted
//! the `Org` row and only then ran migrations against whatever the URL
//! pointed at. A typo'd host, a wrong password, or a database that did
//! not exist yet left a **half-provisioned tenant** — a live registry
//! row the resolver will happily match, in front of a database with no
//! schema in it.
//!
//! (Schema-mode dodged this by accident: it runs `CREATE SCHEMA` before
//! the `INSERT`, so a failed insert orphans nothing. Database-mode had
//! no equivalent.)
//!
//! ## Why `SELECT 1` is not enough
//!
//! A tenant database this role can *read* but not `CREATE TABLE` in
//! passes a connect-and-ping check and then dies twenty migrations
//! later, having already been registered. So the probe optionally
//! creates a table and drops it — the only check that actually proves
//! the thing migrations are about to need.
//!
//! That is a write, so it is a flag. It defaults **on** for
//! provisioning (where a migration run is seconds away and a table is
//! nothing next to it) and can be turned off for a read-only look.

use std::time::Duration;

use crate::sql::connect_diagnosis::{redact, ConnectDiagnosis, ConnectFault};
use crate::sql::Pool;

/// How long to wait for the database to answer.
///
/// Deliberately **not** the pool's `RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS`
/// (5s by default). That value is tuned for a request path, where
/// failing fast protects the server. A pre-flight is an operator
/// standing at a form waiting for an answer, often against a cold or
/// distant database, and a false "unreachable" is worse than a wait.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// What to check.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Preflight {
    pub timeout: Duration,
    /// Create and drop a table, proving this role can do what
    /// migrations will need. See the module docs.
    pub probe_writes: bool,
}

impl Default for Preflight {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            probe_writes: true,
        }
    }
}

impl Preflight {
    /// Connect and ping only — no writes.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            probe_writes: false,
            ..Self::default()
        }
    }
}

/// What a successful pre-flight found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Reachable {
    /// Where we reached, password removed.
    pub endpoint: String,
    /// Whether the write probe ran and passed. `false` means it was
    /// switched off, not that it failed — a failure is an `Err`.
    pub writes_verified: bool,
}

/// Reach `url` and report whether it is usable as a tenant database.
///
/// # Errors
/// A [`ConnectDiagnosis`] naming the fault and what to change. Never a
/// raw driver string: the whole point is that "connection refused on
/// :5432" and "database `acme` does not exist" and "role `app` cannot
/// create tables" are three different operator actions.
pub async fn check(url: &str, opts: &Preflight) -> Result<Reachable, ConnectDiagnosis> {
    // A dedicated pool with its own timeout, closed before returning —
    // never the shared one. A probe that leaves a pool registered for a
    // tenant that then fails to provision is a leak, and one that
    // borrows the request path's 5s timeout reports healthy databases
    // as unreachable.
    let pool = Pool::connect_diagnosed(url, opts.timeout).await?;

    let result = probe(&pool, url, opts).await;
    // Close explicitly rather than letting the drop handler get to it
    // whenever: this function is called in a loop by an operator
    // retyping a URL, and each attempt should release its socket now.
    pool.close().await;
    result
}

async fn probe(pool: &Pool, url: &str, opts: &Preflight) -> Result<Reachable, ConnectDiagnosis> {
    // A real round-trip, not just a handshake: sqlx can hand back a
    // pooled connection that has not spoken to the server since it was
    // opened, so "connected" alone proves less than it looks.
    raw(pool, "SELECT 1").await.map_err(|e| diagnose(url, &e))?;

    if opts.probe_writes {
        verify_writes(pool, url).await?;
    }

    Ok(Reachable {
        endpoint: redact(url),
        writes_verified: opts.probe_writes,
    })
}

/// One raw statement against whichever backend this is.
async fn raw(pool: &Pool, sql: &str) -> Result<(), crate::sql::ExecError> {
    crate::sql::raw_execute_pool(sql, Vec::new(), pool).await?;
    Ok(())
}

/// Classify an `ExecError` the same way a connect failure is
/// classified, by reaching the `sqlx::Error` it wraps.
fn diagnose(url: &str, e: &crate::sql::ExecError) -> ConnectDiagnosis {
    match e {
        crate::sql::ExecError::Driver(inner) => ConnectDiagnosis::of(url, inner),
        other => ConnectDiagnosis::new(ConnectFault::Other, url, other.to_string()),
    }
}

/// Create a table and drop it.
///
/// The name is unique per process *and* per call: two pre-flights
/// running at once against one database — an operator on the console
/// while a webhook provisions, say — must not collide, or a perfectly
/// good database gets reported as broken.
async fn verify_writes(pool: &Pool, url: &str) -> Result<(), ConnectDiagnosis> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let table = format!(
        "rustango_preflight_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );

    if let Err(e) = raw(pool, &format!("CREATE TABLE {table} (id INTEGER)")).await {
        // A failed CREATE here is almost always a grant problem, but
        // the driver's code is what decides — a disk-full or a
        // read-only replica is not a permissions story and should not
        // be reported as one.
        let d = diagnose(url, &e);
        return Err(match d.fault {
            ConnectFault::Other => {
                ConnectDiagnosis::new(ConnectFault::PermissionDenied, url, d.detail)
            }
            _ => d,
        });
    }

    // Best-effort: the grant question is already answered, and leaving
    // a one-column table behind is a smaller problem than failing a
    // pre-flight that actually passed.
    let _ = raw(pool, &format!("DROP TABLE {table}")).await;
    Ok(())
}

/// One sibling database (Postgres: schema) `[tenancy.schema_aliases]`
/// gives a tenant, as its login sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SiblingRight {
    /// The physical name.
    pub(crate) name: String,
    /// It exists already.
    pub(crate) exists: bool,
    /// The login may create it: MySQL `CREATE` globally or on a matching
    /// database pattern; Postgres `CREATE` on the database. `None` when
    /// the server would not say.
    pub(crate) can_create: Option<bool>,
}

impl SiblingRight {
    /// A migration would fail to create it.
    pub(crate) fn blocked(&self) -> bool {
        !self.exists && self.can_create == Some(false)
    }
}

/// The siblings migrations would create for the tenant at `url`, and
/// whether its login may. Empty with no rule, or when no managed model
/// has `schema = "…"`. MySQL roles are not read: a right held only
/// through a role reads as missing.
///
/// # Errors
/// The connection, or a catalog read, fails; the rule refuses the
/// database (no match under `no_tenant = "error"`).
pub(crate) async fn sibling_rights(
    url: &str,
    timeout: Duration,
) -> Result<Vec<SiblingRight>, crate::tenancy::TenancyError> {
    use crate::tenancy::TenancyError;
    if !crate::sql::schema_alias::schema_aliases_configured() {
        return Ok(Vec::new());
    }
    let snapshot = crate::migrate::SchemaSnapshot::from_registry();
    let mut logical: Vec<&str> = snapshot
        .tables
        .iter()
        .filter_map(|t| t.schema.as_deref())
        .collect();
    logical.sort_unstable();
    logical.dedup();
    if logical.is_empty() {
        return Ok(Vec::new());
    }
    let pool = Pool::connect_diagnosed(url, timeout)
        .await
        .map_err(|d| TenancyError::Validation(d.summary()))?;
    // The tenant's database: its names, as its own pools will have them.
    crate::sql::tag_tenant_database(&pool);
    let result = async {
        let names = crate::sql::schema_alias::for_pool(&pool);
        let own = crate::sql::schema_alias::pool_target_name(&pool);
        let mut out = Vec::new();
        for l in logical {
            let name = names.physical(l)?.to_owned();
            if own.as_deref() == Some(name.as_str()) {
                continue;
            }
            let (exists, can_create) = sibling_right(&pool, &name).await?;
            out.push(SiblingRight {
                name,
                exists,
                can_create,
            });
        }
        Ok(out)
    }
    .await;
    pool.close().await;
    result
}

/// MySQL's `'user'@'host'` grantee of the session.
const MYSQL_GRANTEE: &str = "CONCAT(CHAR(39), SUBSTRING_INDEX(CURRENT_USER(), '@', 1), \
     CHAR(39), '@', CHAR(39), SUBSTRING_INDEX(CURRENT_USER(), '@', -1), CHAR(39))";

async fn sibling_right(
    pool: &Pool,
    name: &str,
) -> Result<(bool, Option<bool>), crate::sql::ExecError> {
    let p = || vec![crate::core::SqlValue::from(name.to_owned())];
    match pool.dialect().kind() {
        crate::sql::DialectKind::Mysql => {
            let sql = format!(
                "SELECT CAST((SELECT COUNT(*) FROM information_schema.SCHEMATA \
                 WHERE SCHEMA_NAME = q.n) AS SIGNED), \
                 CAST((SELECT COUNT(*) FROM information_schema.USER_PRIVILEGES u \
                 WHERE u.GRANTEE = g.g AND u.PRIVILEGE_TYPE = 'CREATE') + \
                 (SELECT COUNT(*) FROM information_schema.SCHEMA_PRIVILEGES s \
                 WHERE s.GRANTEE = g.g AND s.PRIVILEGE_TYPE = 'CREATE' \
                 AND q.n LIKE s.TABLE_SCHEMA) AS SIGNED) \
                 FROM (SELECT ? AS n) q, (SELECT {MYSQL_GRANTEE} AS g) g"
            );
            let rows = crate::sql::raw_query_pool::<(i64, i64)>(&sql, p(), pool).await?;
            let (exists, grants) = rows.into_iter().next().unwrap_or((0, 0));
            Ok((exists > 0, Some(grants > 0)))
        }
        crate::sql::DialectKind::Postgres => {
            let rows = crate::sql::raw_query_pool::<(bool, bool)>(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1), \
                 has_database_privilege(current_database(), 'CREATE')",
                p(),
                pool,
            )
            .await?;
            let (exists, create) = rows.into_iter().next().unwrap_or((false, false));
            Ok((exists, Some(create)))
        }
        crate::sql::DialectKind::Sqlite => Ok((false, None)),
    }
}
