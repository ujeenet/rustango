//! Run one test body against every backend that is compiled in and
//! configured — the shared harness behind [`tri_dialect_test!`](crate::tri_dialect_test).
//!
//! ## Why this exists
//!
//! The integration suite is shaped by dialect rather than by feature.
//! Of 215 `*_sqlite_live.rs` files, 17 stems have a sibling
//! file for another backend and **197 have no MySQL or PG counterpart at
//! all** — not because those features are SQLite-only, but because
//! writing the second and third copy by hand costs more than it returns.
//! The `orm_*` scenario files already solved this for eight features;
//! nothing generalized it.
//!
//! Those two numbers are checked by `docs_live_suite_counts`, because
//! hand-written counts go stale, which is the same defect this module's
//! own guard exists to catch elsewhere.
//!
//! Each of those files carries ~55 lines of per-dialect module that is
//! the same everywhere: a `OnceLock<Mutex>`, a `fresh_pool` that reads an
//! env var, hand-written `CREATE TABLE` per dialect, and a `macro_rules!`
//! fanning the scenario list out — with the list repeated once per
//! backend. This module owns all of that once.
//!
//! ## The skip policy, decided in one place
//!
//! **Unset means "this backend is not configured here" and skips. Set but
//! unreachable is a broken database and panics.**
//!
//! That distinction matters: a suite that turns a failed connect into
//! a skip reports `ok. N passed` having done nothing. [`Backend::pool`]
//! implements the decision once.
//!
//! ## Divergence is declared, never flattened
//!
//! The risk in sharing a test body across dialects is that genuine
//! differences get averaged away — the assertion weakens to whatever all
//! three can satisfy, and the suite goes quieter while looking greener.
//!
//! [`by_dialect!`](crate::by_dialect) is the answer: it takes an arm per
//! backend and **will not compile with one missing**, so a divergence has
//! to be written down rather than assumed. Each arm carries a `because`
//! string that is printed when the assertion fails, so the next reader
//! gets the reason and not just the number.
//!
//! [`Backend::pool`]: crate::testkit::matrix::Backend::pool

#[cfg(feature = "tenancy")]
use crate::core::tenant::BackendKind;
use crate::sql;
use crate::sql::server::DatabaseName;
use std::sync::OnceLock;
use std::time::SystemTime;
use std::{env, process, thread};
use tokio::runtime::Builder;
use tokio::sync::Mutex;

use crate::sql::{mysql, DialectKind, Pool};

/// A backend a tri-dialect test can run against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Backend {
    /// Reads `DATABASE_URL`. Needs a server.
    Postgres,
    /// Reads `MYSQL_TEST_URL` — deliberately **not** `DATABASE_URL`,
    /// which names the Postgres server in every CI job that sets both.
    MySql,
    /// `sqlite::memory:`. Needs no server and is always available, which
    /// is why most of the live suite chose it and stopped there.
    Sqlite,
}

impl Backend {
    /// The env var this backend's URL comes from, or `None` for SQLite,
    /// which needs no configuration.
    #[must_use]
    pub fn env_var(self) -> Option<&'static str> {
        match self {
            Backend::Postgres => Some("DATABASE_URL"),
            Backend::MySql => Some("MYSQL_TEST_URL"),
            Backend::Sqlite => None,
        }
    }

    /// This backend's [`crate::sql::DialectKind`], so a test can match a
    /// pool back to its `Backend`.
    #[must_use]
    pub fn kind(self) -> DialectKind {
        match self {
            Backend::Postgres => DialectKind::Postgres,
            Backend::MySql => DialectKind::Mysql,
            Backend::Sqlite => DialectKind::Sqlite,
        }
    }

    /// The backend a tenant of `kind` runs on.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn of_tenant(kind: BackendKind) -> Self {
        match kind {
            BackendKind::Postgres => Backend::Postgres,
            BackendKind::MySql => Backend::MySql,
            BackendKind::Sqlite => Backend::Sqlite,
        }
    }

    /// What [`crate::sql::Dialect::name`] calls this backend.
    #[must_use]
    pub fn dialect_name(self) -> &'static str {
        self.kind().name()
    }

    /// Open a pool, or `None` when this backend is not configured here.
    /// Under nextest it is the running slot's own database (see [`Self::url`]),
    /// so tests in parallel processes never share tables.
    ///
    /// # Panics
    ///
    /// When the env var is **set but the server cannot be reached**. That
    /// is a broken environment, not an absent one, and reporting it as a
    /// skip is what let 66 suites pass against nothing. The
    /// message carries the URL and the driver's own error.
    pub async fn pool(self) -> Option<Pool> {
        #[cfg(feature = "tenancy")]
        super::skip_purge_settle();
        match self {
            #[cfg(feature = "postgres")]
            Backend::Postgres => {
                let url = live_url("DATABASE_URL", "postgres")?;
                assert_scheme(
                    self,
                    "DATABASE_URL",
                    &url,
                    &["postgres://", "postgresql://"],
                );
                Some(connect_isolated("DATABASE_URL", &url).await)
            }
            #[cfg(feature = "mysql")]
            Backend::MySql => {
                let url = live_url("MYSQL_TEST_URL", "mysql")?;
                assert_scheme(self, "MYSQL_TEST_URL", &url, &["mysql://", "mariadb://"]);
                Some(connect_isolated("MYSQL_TEST_URL", &url).await)
            }
            #[cfg(feature = "sqlite")]
            Backend::Sqlite => Some(
                Pool::connect("sqlite::memory:")
                    .await
                    .expect("in-memory SQLite is always available"),
            ),
            // A backend whose feature is off cannot produce a pool. Not
            // a skip with a message — the test simply does not exist on
            // this build, and the macro never reaches here.
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// The URL [`Self::pool`] connects to, for a suite that needs a second
    /// connection to the same database. `None` when unset, and for SQLite.
    /// Under nextest that is the slot database. This does not create it:
    /// call [`Self::pool`] first.
    #[must_use]
    pub fn url(self) -> Option<String> {
        let var = self.env_var()?;
        let url = env::var(var).ok()?;
        Some(match nextest_slot() {
            Some(slot) => SlotDatabase::of(var, &url, slot).url,
            None => url,
        })
    }

    /// The server URL as configured, not the slot's database, for a test
    /// that creates databases of its own; `None` (SQLite too) prints the
    /// standard skip line for `test`'s arm.
    ///
    /// # Panics
    /// When [`REQUIRE_LIVE_VAR`] names this backend and its URL is unset.
    #[must_use]
    pub fn admin_url(self, test: &str) -> Option<String> {
        let url = match self {
            Backend::Postgres => live_url("DATABASE_URL", "postgres"),
            Backend::MySql => live_url("MYSQL_TEST_URL", "mysql"),
            Backend::Sqlite => None,
        };
        if url.is_none() {
            self.skip_arm(test);
        }
        url
    }

    /// Print the line for `test`'s arm on this backend, skipped because
    /// its env var is unset.
    pub fn skip_arm(self, test: &str) {
        let (var, name) = match self {
            Backend::Postgres => ("DATABASE_URL", "Postgres"),
            Backend::MySql => ("MYSQL_TEST_URL", "MySQL"),
            Backend::Sqlite => ("no env var", "SQLite"),
        };
        eprintln!("{var} not set — skipping the {name} arm of `{test}`");
    }
}

/// Names the backends a CI job must run (`postgres,mysql`): their arms
/// panic instead of skipping when the URL is missing, since a skipped arm
/// reports `ok`.
pub const REQUIRE_LIVE_VAR: &str = "RUSTANGO_REQUIRE_LIVE";

/// The URL in `var` for `backend`, or `None` to skip the arm.
///
/// # Panics
/// When [`REQUIRE_LIVE_VAR`] names `backend` and `var` is unset.
#[must_use]
pub fn live_url(var: &str, backend: &str) -> Option<String> {
    required_url(
        env::var(var).ok(),
        env::var(REQUIRE_LIVE_VAR).ok().as_deref(),
        var,
        backend,
    )
}

fn required_url(
    url: Option<String>,
    require: Option<&str>,
    var: &str,
    backend: &str,
) -> Option<String> {
    let required = require.is_some_and(|r| r.split(',').any(|b| b.trim() == backend));
    if url.is_none() && required {
        panic!("{REQUIRE_LIVE_VAR} names {backend} but {var} is not set: the arm would skip");
    }
    url
}

/// `url` cut around its database: the server part, the database name, and
/// the query with its `?`, which may hold a `/` (`sslrootcert=/ca.pem`).
fn split_database(url: &str) -> Option<(&str, &str, &str)> {
    let (main, query) = url.split_at(url.find('?').unwrap_or(url.len()));
    let host = main.find("://")? + "://".len();
    let slash = host + main[host..].find('/')?;
    Some((&main[..slash], &main[slash + 1..], query))
}

/// `url` with `name` as its database; `None` when it names none.
fn with_database(url: &str, name: &str) -> Option<String> {
    let (server, _, query) = split_database(url)?;
    Some(format!("{server}/{name}{query}"))
}

/// nextest's global slot: unique among the tests running at one moment,
/// across every binary. Unset under `cargo test`.
fn nextest_slot() -> Option<u64> {
    env::var("NEXTEST_TEST_GLOBAL_SLOT").ok()?.parse().ok()
}

/// The database a test in one nextest slot runs on: `<db>-s<slot>` next
/// to the configured one, so parallel tests never share tables.
#[derive(Debug, PartialEq, Eq)]
struct SlotDatabase {
    name: DatabaseName,
    url: String,
}

impl SlotDatabase {
    /// # Panics
    /// When `url` names no database, or one that cannot become a slug.
    fn of(var: &str, url: &str, slot: u64) -> Self {
        let (server, db, query) = split_database(url)
            .filter(|(_, db, _)| !db.is_empty())
            .unwrap_or_else(|| panic!("{var} `{url}` must name a database"));
        let slug = format!("{}-s{slot}", db.to_ascii_lowercase().replace('_', "-"));
        let name = DatabaseName::new(slug)
            .unwrap_or_else(|e| panic!("{var}: no slot database for `{db}`: {e}"));
        let url = format!("{server}/{}{query}", name.as_str());
        Self { name, url }
    }

    /// Create the database unless it exists, from an admin connection on
    /// `admin_url`'s server.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    async fn ensure(&self, var: &str, admin_url: &str) {
        let admin = Pool::connect_admin(admin_url, None, std::time::Duration::from_secs(10))
            .await
            .unwrap_or_else(|e| panic!("{var} is set but unreachable ({admin_url}): {e}"));
        let d = admin.dialect();
        let exists = || async {
            let stmt = d.database_exists_sql(&self.name).expect("a server backend");
            let rows: Vec<(i64,)> = sql::raw_query_stmt(stmt, &admin)
                .await
                .unwrap_or_else(|e| panic!("looking up {}: {e}", self.name));
            rows.first().is_some_and(|(n,)| *n > 0)
        };
        let sql = d
            .create_database_sql(&self.name, None)
            .expect("a server backend");
        // PG refuses a create while another one copies template1; retry that.
        for attempt in 1..=5 {
            if exists().await {
                break;
            }
            match sql::raw_execute_pool(&sql, Vec::new(), &admin).await {
                Ok(_) => break,
                Err(e) if attempt == 5 => {
                    assert!(exists().await, "creating {}: {e}", self.name);
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
            }
        }
        admin.close().await;
    }
}

/// Connect to `url`'s database, or under nextest to this slot's own.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn connect_isolated(var: &str, url: &str) -> Pool {
    let url = match nextest_slot() {
        Some(slot) => {
            let db = SlotDatabase::of(var, url, slot);
            db.ensure(var, url).await;
            db.url
        }
        None => url.to_owned(),
    };
    Pool::connect(&url)
        .await
        .unwrap_or_else(|e| panic!("{var} is set but unreachable ({url}): {e}"))
}

/// The URL for a backend must actually name that backend.
///
/// `Pool::connect` dispatches on the scheme, so
/// `DATABASE_URL=sqlite://dev.db` — a supported configuration for an
/// app — hands the *Postgres* arm a SQLite pool. Every `tri_postgres`
/// test then runs against SQLite and reports `ok`, which is the
/// failure this module exists to close, arriving through the one door
/// it had left open: unset is a skip and unreachable is a panic, but
/// "set to a different engine" must not be accepted silently.
///
/// # Panics
///
/// When the scheme does not match the backend. That is a misconfigured
/// environment, not an absent one, and reporting it as a pass is the
/// whole problem.
#[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(dead_code))]
fn assert_scheme(backend: Backend, var: &str, url: &str, expected: &[&str]) {
    assert!(
        expected.iter().any(|p| url.starts_with(p)),
        "{var} is set to `{url}`, which is not a {} URL — expected one of {expected:?}.\n\n\
         `Pool::connect` dispatches on the scheme, so this would have run every \
         {} arm against a different engine and reported `ok`. Point {var} at a real \
         {} server, or unset it to skip that arm.",
        backend.dialect_name(),
        backend.dialect_name(),
        backend.dialect_name(),
    );
}

/// Skip a live test locally, but fail it in CI, where a skip reads as a pass.
///
/// # Panics
///
/// When the `CI` env var is set.
pub fn skip_outside_ci(why: &str) {
    assert!(env::var_os("CI").is_none(), "{why} — CI must provide it");
    eprintln!("skipping: {why}");
}

/// What a live arm needs from its server beyond the backend. The reason a
/// server lacks it is the framework's own refusal, so lifting a gate runs
/// the arm again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Needs {
    /// Migrations engine v2, which refuses MariaDB and old servers.
    EngineV2,
    /// Provisioned tenant databases, refused before PostgreSQL 15.
    #[cfg(feature = "tenancy")]
    TenantDatabases,
    /// MySQL's `SYSTEM_USER`, which MariaDB lacks.
    #[cfg(feature = "tenancy")]
    SystemUser,
}

impl Needs {
    /// Why `pool`'s server cannot run an arm needing this; `None` if it can.
    ///
    /// # Panics
    /// When the server cannot be read: a failed read never skips.
    pub async fn refused(self, pool: &Pool) -> Option<String> {
        match self {
            Needs::EngineV2 => crate::migrate::v2::ledger::refuse_unsupported(pool)
                .await
                .err()
                .map(|e| e.to_string()),
            #[cfg(feature = "tenancy")]
            Needs::TenantDatabases => {
                if pool.dialect().logins().is_none() {
                    return None;
                }
                let admin = crate::tenancy::server_admin::ServerAdmin::over(pool)
                    .await
                    .expect("admin over the pool");
                let report = admin.probe().await.expect("probe");
                admin.close().await;
                report.version_gate().map(str::to_owned)
            }
            #[cfg(feature = "tenancy")]
            Needs::SystemUser => match crate::sql::logins::ServerCaps::read(pool)
                .await
                .expect("server caps")
            {
                Some(caps) if pool.dialect().kind() == DialectKind::Mysql => {
                    (!caps.system_user).then(|| format!("{} has no SYSTEM_USER", caps.version))
                }
                _ => None,
            },
        }
    }

    /// `true`, after printing why, when `test` cannot run on `pool`'s server.
    ///
    /// # Panics
    /// As [`Self::refused`].
    pub async fn unmet(self, pool: &Pool, test: &str) -> bool {
        let Some(why) = self.refused(pool).await else {
            return false;
        };
        eprintln!("skipping `{test}`: {why}");
        true
    }
}

/// `env::var(var)`, or a skip that fails in CI. For suites whose only
/// backend is this server, so every CI job running them sets `var`.
pub fn required_env(var: &str) -> Option<String> {
    let v = env::var(var).ok();
    if v.is_none() {
        skip_outside_ci(&format!("{var} is not set"));
    }
    v
}

/// Whether `pool`'s server is MariaDB, for the few answers in which it
/// differs from MySQL.
///
/// # Panics
/// When the server cannot be read.
pub async fn is_mariadb(pool: &Pool) -> bool {
    if pool.dialect().kind() != DialectKind::Mysql {
        return false;
    }
    let sql = "SELECT CAST(VERSION() AS CHAR)";
    let rows: Vec<(String,)> = sql::raw_query_pool(sql, Vec::new(), pool)
        .await
        .expect("the server's version");
    mysql::is_mariadb(&rows[0].0)
}

/// The schema tenants' login roles (`rgo_t_*`) holding rights in the database
/// at `url`. Role names embed the database name, so a test's own database
/// proves which ones it made. Roles are server-wide: drop them with the database.
#[cfg(feature = "postgres")]
pub async fn tenant_roles_in(url: &str) -> Vec<String> {
    if !url.starts_with("postgres") {
        return Vec::new();
    }
    let Ok(pool) = Pool::connect(url).await else {
        return Vec::new();
    };
    let roles: Vec<(String,)> = sql::raw_query_pool(
        "SELECT r.rolname::text FROM pg_roles r WHERE r.rolname LIKE 'rgo\\_t\\_%' \
         AND EXISTS (SELECT 1 FROM pg_namespace n CROSS JOIN LATERAL aclexplode(n.nspacl) a \
                     WHERE a.grantee = r.oid)",
        Vec::new(),
        &pool,
    )
    .await
    .unwrap_or_default();
    pool.close().await;
    roles.into_iter().map(|r| r.0).collect()
}

/// PG extensions a CI job's image declares it lacks.
#[cfg(feature = "postgres")]
const MISSING_PG_EXTENSIONS: &str = "RUSTANGO_TEST_MISSING_PG_EXTENSIONS";

/// May a failed `CREATE EXTENSION name` skip? Locally always; in CI only
/// when the job lists `name` in [`MISSING_PG_EXTENSIONS`].
#[cfg(feature = "postgres")]
fn extension_may_skip(ci: bool, missing: Option<&str>, name: &str) -> bool {
    !ci || missing.is_some_and(|m| m.split(',').any(|x| x.trim() == name))
}

/// `CREATE EXTENSION IF NOT EXISTS name`; `false` means skip the test.
///
/// # Panics
///
/// In CI, when the extension cannot be created and the job does not
/// declare it missing.
#[cfg(feature = "postgres")]
pub async fn pg_extension(pool: &Pool, name: &str) -> bool {
    let sql = format!("CREATE EXTENSION IF NOT EXISTS {name}");
    // Parallel suites race on PG's catalog row; the loser's error means "exists".
    let Err(e) = crate::migrate::ensure::run_statements(pool, &[sql]).await else {
        return true;
    };
    let ci = env::var_os("CI").is_some();
    let missing = env::var(MISSING_PG_EXTENSIONS).ok();
    assert!(
        extension_may_skip(ci, missing.as_deref(), name),
        "`{name}` extension unavailable in CI ({e}); use an image that ships it \
         or list it in {MISSING_PG_EXTENSIONS}"
    );
    eprintln!("skipping: `{name}` extension unavailable ({e})");
    false
}

/// Serializes the tests **within one suite** that share a live server.
///
/// ## What this does not do
///
/// It does not serialize across suites. Cargo compiles each file in
/// `tests/` into its own
/// binary and runs those binaries as separate processes, so this
/// `static` is a different `Mutex` in each one. Two suites running
/// concurrently against the same PostgreSQL can still drop each other's
/// tables, exactly as before.
///
/// What it does buy is one lock per suite instead of one per file that
/// has to remember to declare one.
///
/// Cross-process isolation comes from [`Backend::pool`] instead: under
/// nextest each slot runs on its own database.
#[must_use]
pub fn live_lock() -> &'static Mutex<()> {
    #[cfg(feature = "tenancy")]
    super::skip_purge_settle();
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

/// Drop `table` if it exists, quoted for this pool's dialect.
///
/// Live backends keep their tables between runs, so a suite that creates
/// with `IF NOT EXISTS` silently inherits the previous run's columns.
///
/// # Panics
///
/// If the `DROP` fails for any reason other than the table's absence.
pub async fn drop_table(pool: &Pool, table: &str) {
    let d = pool.dialect();
    let sql = format!("DROP TABLE IF EXISTS {}", d.quote_ident(table));
    sql::raw_execute_pool(&sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("dropping {table} on {}: {e}", d.name()));
}

/// A database of one test's own on `pool`'s server, for a lib test whose
/// table name is fixed: nextest runs each test in its own process, so
/// [`live_lock`] cannot keep two of them off one table. Dropped with it.
#[cfg(all(test, any(feature = "sqlite", feature = "tenancy")))]
pub(crate) struct OwnDatabase {
    pub(crate) pool: Pool,
    drop: Option<(String, String, String)>,
}

#[cfg(all(test, any(feature = "sqlite", feature = "tenancy")))]
impl OwnDatabase {
    /// SQLite's in-memory pool is already private, so it is used as is.
    pub(crate) async fn on(pool: &Pool) -> Self {
        let Some(var) = [Backend::Postgres, Backend::MySql]
            .into_iter()
            .find(|b| b.kind() == pool.dialect().kind())
            .and_then(Backend::env_var)
        else {
            return Self {
                pool: pool.clone(),
                drop: None,
            };
        };
        let admin_url = env::var(var).expect("the arm's URL is set");
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_nanos();
        let name =
            DatabaseName::new(format!("rgo-own-{}-{nanos}", process::id())).expect("a legal name");
        let sql = pool
            .dialect()
            .create_database_sql(&name, None)
            .expect("a server backend");
        sql::raw_execute_pool(&sql, Vec::new(), pool)
            .await
            .expect("create database");
        let url = with_database(&admin_url, name.as_str()).expect("URL names a database");
        let own = Pool::connect(&url).await.expect("connect own database");
        let drop = pool
            .dialect()
            .force_drop_database_sql(&name)
            .or_else(|| pool.dialect().drop_database_sql(&name))
            .expect("a server backend");
        Self {
            pool: own,
            drop: Some((admin_url, name.as_str().to_owned(), drop)),
        }
    }
}

#[cfg(all(test, any(feature = "sqlite", feature = "tenancy")))]
impl Drop for OwnDatabase {
    fn drop(&mut self) {
        let Some((admin_url, name, sql)) = self.drop.take() else {
            return;
        };
        // Own thread and runtime: this may run inside a test's runtime or its unwind.
        let done = thread::spawn(move || {
            let rt = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let admin = Pool::connect(&admin_url).await.map_err(|e| e.to_string())?;
                end_mysql_sessions(&admin, &name).await;
                let res = sql::raw_execute_pool(&sql, Vec::new(), &admin).await;
                admin.close().await;
                res.map(drop).map_err(|e| e.to_string())
            })
        })
        .join();
        if let Err(e) = done.unwrap_or_else(|_| Err("drop thread panicked".to_owned())) {
            eprintln!("could not drop a test's own database: {e}");
        }
    }
}

/// Drop `M`'s table and recreate it from `M::SCHEMA`.
///
/// The DDL comes from the same emitter the migration runner uses, so the
/// test exercises the schema the framework actually produces. That is the
/// reason a port is mechanical rather than expensive:
/// `queryset_pluck_sqlite_live.rs` hand-writes `title TEXT NOT NULL` for
/// a `max_length = 80` field, which is right on SQLite and wrong on
/// MySQL — where the emitter produces `VARCHAR(80)`, and a hand-written
/// `TEXT` walks into the TEXT-in-index rejection.
///
/// Indexes, `unique_together` included, and CHECK rules come from the same
/// emitter, so a composite-unique model is enforced here too.
///
/// # Panics
///
/// If the table cannot be created.
pub async fn fresh_table<M: crate::core::Model>(pool: &Pool) {
    drop_table(pool, M::SCHEMA.table).await;
    crate::testkit::create_tables_for::<M>(pool)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "creating {} on {}: {e}",
                M::SCHEMA.table,
                pool.dialect().name()
            )
        });
}

/// A **file-backed** SQLite pool, for suites that need more than one
/// connection to see the same data.
///
/// A good number of SQLite suites reach for a temp file, citing in-memory
/// databases being per-connection. **That premise does not hold here**:
/// sqlx shares an in-memory database across a pool's connections, and a
/// barrier-forced test with eight simultaneous connections passes
/// against `sqlite::memory:` as readily as against a file. So this
/// helper is not the unlock those suites thought it was.
///
/// It is kept because a real file still differs in ways in-memory cannot
/// emulate — WAL journalling, file locking, and anything a second
/// *process* must open — and because converting the suites that were
/// written on that premise should not also change their storage under
/// them. Whether they still need it
/// is worth checking, one at a time, with evidence.
///
/// The path is built from `std` rather than the `tempfile` crate, which
/// is a **dev-dependency** here — `testkit` compiles into the library, so
/// it cannot reach one.
///
/// The file is deliberately not cleaned up. A temp handle dropped at the
/// end of setup takes the database with it while the pool is still open,
/// and that surfaces much later as unrelated `disk I/O error` rows. The
/// suites this replaces leaked it too, via `mem::forget`; leaking a few
/// KB into the OS temp directory per run is the cheaper mistake.
///
/// # Panics
///
/// If the pool cannot be opened.
#[cfg(feature = "sqlite")]
pub async fn sqlite_file_pool() -> Pool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    // pid + a counter: two suites in one process must not share a file,
    // and two processes must not either.
    let mut path = env::temp_dir();
    path.push(format!(
        "rustango-testkit-{}-{}.db",
        process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    // A leftover from a previous run with the same pid would otherwise
    // be inherited, schema and rows included.
    //
    // The `-wal` and `-shm` sidecars have to go with it. sqlx opens
    // file-backed SQLite in WAL mode, so committed rows can live in the
    // write-ahead log rather than the database file: removing only the
    // `.db` and leaving a `-wal` behind lets SQLite replay the previous
    // run's transactions into what this call just promised was a fresh
    // database. pids are recycled, so that is a real collision and not
    // a theoretical one — and it would surface as rows appearing in a
    // suite that never inserted them.
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(p));
    }

    let url = format!("sqlite://{}?mode=rwc", path.display());
    // A loaded CI disk can stall the first open past the 5 s default; the
    // pool's `busy_timeout` is 5 s too, so a lock stall would read as a pool timeout.
    Pool::connect_diagnosed(&url, std::time::Duration::from_secs(30))
        .await
        .unwrap_or_else(|e| panic!("file-backed SQLite at {url}: {e}"))
}

/// Pick a value per backend, with every backend spelled out.
///
/// This is the answer to the one real risk in sharing a test body across
/// dialects: that a genuine difference gets averaged away. The tempting
/// move, when PG says `3` and SQLite says `0`, is to assert something
/// both satisfy — `>= 0`, or nothing at all. The suite then goes quieter
/// while looking greener, and the dialect gap it was built to expose
/// stops being visible.
///
/// So there is no default arm and no fallback. Every compiled-in backend
/// must be named, or this does not compile. A divergence has to be
/// written down.
///
/// The `because` string is not decoration — it is printed when the value
/// is used in a failing assertion, so the next person reads the reason
/// rather than rediscovering it.
///
/// ```ignore
/// let want = by_dialect! { pool,
///     postgres => 3,
///     mysql    => 3,
///     sqlite   => 0, because "SQLite has no STDDEV_POP; the emitter \
///                             falls back to NULL and COUNT sees no rows",
/// };
/// assert_eq!(got, want.value, "{}", want.why);
/// ```
///
/// Omitting a dialect does not compile, and this is the guard for that.
/// The claim has already been false once — an earlier draft looked the
/// arms up at runtime while documenting itself as compile-time enforced
/// (see the note inside the macro) — so it is pinned by a test rather
/// than by prose. `compile_fail` doctests run under `postgres_test`'s
/// `cargo test --workspace --all-features`, so this executes.
///
/// ```compile_fail
/// # use rustango::by_dialect;
/// # fn f(pool: &rustango::sql::Pool) {
/// // No `sqlite` arm: a macro match failure, not a runtime panic on
/// // whichever CI leg happens to run SQLite.
/// let _ = by_dialect! { pool,
///     postgres => 1, because "pg",
///     mysql    => 1, because "my",
/// };
/// # }
/// ```
///
/// A missing `because` is the same kind of error:
///
/// ```compile_fail
/// # use rustango::by_dialect;
/// # fn f(pool: &rustango::sql::Pool) {
/// let _ = by_dialect! { pool,
///     postgres => 1, because "pg",
///     mysql    => 1, because "my",
///     sqlite   => 1,
/// };
/// # }
/// ```
///
/// The positive control — all three arms with their reasons — is the
/// `ignore` example above, and every `*_tri.rs` suite in the tree.
#[macro_export]
macro_rules! by_dialect {
    // All three backends, in a fixed order, each with its reason.
    //
    // Fixed order and no optional arms is what makes the guarantee real:
    // this is a single rule, so omitting a dialect is a macro match
    // failure at compile time rather than a panic on the one CI leg that
    // happens to run it. An earlier draft accumulated arms into a slice
    // and looked them up at runtime — which documented itself as
    // compile-time enforced and was not.
    //
    // `because` is mandatory for the same reason. When the values agree
    // across dialects the reason is still the useful part: it records
    // that the author checked, rather than that they copied.
    ($pool:expr,
     postgres => $pg:expr, because $pgw:expr,
     mysql    => $my:expr, because $myw:expr,
     sqlite   => $sq:expr, because $sqw:expr $(,)?
    ) => {{
        match $pool.dialect().kind() {
            $crate::sql::DialectKind::Postgres => $crate::testkit::matrix::Divergence {
                value: $pg,
                why: $pgw,
            },
            $crate::sql::DialectKind::Mysql => $crate::testkit::matrix::Divergence {
                value: $my,
                why: $myw,
            },
            $crate::sql::DialectKind::Sqlite => $crate::testkit::matrix::Divergence {
                value: $sq,
                why: $sqw,
            },
            // `DialectKind` is `#[non_exhaustive]`; the three arms above are
            // the ones the macro makes the caller spell out.
            #[allow(unreachable_patterns)]
            _ => unreachable!("by_dialect!: no arm for this dialect"),
        }
    }};
}

/// What [`by_dialect!`](crate::by_dialect) resolves to: the value for
/// this pool's dialect, and why it is what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divergence<T> {
    /// The expectation for the dialect the pool is on.
    pub value: T,
    /// The `because` string for that arm.
    ///
    /// Never empty: `by_dialect!` has one rule and `because` is
    /// mandatory on all three arms, so an omitted one is a compile
    /// error rather than an empty string.
    pub why: &'static str,
}

impl<T> Divergence<T> {
    /// The value, discarding the reason — for the common case where the
    /// assertion message does not need it.
    pub fn into_value(self) -> T {
        self.value
    }
}

/// Fan a list of scenario functions out into one `#[tokio::test]` per
/// backend.
///
/// This writes the per-backend modules once: the pool comes from
/// [`Backend::pool`](self::Backend::pool) and the table from
/// [`fresh_table`], so what is left is the scenario list.
///
/// Each scenario is an `async fn(&Pool)`. The generated test takes the
/// shared [`live_lock`], opens the backend's pool, skips with a message
/// if that backend is not configured here, and calls the scenario.
///
/// ```ignore
/// tri_dialect_test! {
///     model: Demo,
///     scenarios: [
///         returns_plan_text,
///         returns_plan_json,
///     ],
/// }
/// ```
///
/// generates `tri_postgres::returns_plan_text`, `tri_mysql::returns_plan_text`,
/// `tri_sqlite::returns_plan_text`, and so on — each gated on rustango's
/// backend feature (not the calling crate's), so a build without `mysql`
/// simply has no MySQL tests rather than tests that skip.
#[macro_export]
macro_rules! tri_dialect_test {
    // The common case: tables come from a model's schema, SQLite is
    // in-memory.
    (model: $model:ty, scenarios: [ $($name:ident),* $(,)? ] $(,)?) => {
        $crate::tri_dialect_test!(@build
            sqlite_pool = $crate::testkit::matrix::Backend::Sqlite.pool(),
            setup = $crate::testkit::matrix::fresh_table::<$model>,
            scenarios = [$($name),*]);
    };

    // A model, but SQLite must be file-backed — for WAL journalling,
    // file locking, or a second *process*.
    //
    // Not for cross-connection visibility: sqlx shares an in-memory
    // database across a pool's connections, measured with a barrier
    // forcing eight simultaneous ones. `sqlite_file_pool`'s own doc says
    // so.
    (model: $model:ty, sqlite: file, scenarios: [ $($name:ident),* $(,)? ] $(,)?) => {
        $crate::tri_dialect_test!(@build
            sqlite_pool = $crate::testkit::matrix::sqlite_file_pool(),
            setup = $crate::testkit::matrix::fresh_table::<$model>,
            scenarios = [$($name),*]);
    };

    // No model: the suite builds its own tables — `ensure_table`
    // for the job queue, a migration run, whatever it is. `setup` is an
    // `async fn(&Pool)`.
    (setup: $setup:path, scenarios: [ $($name:ident),* $(,)? ] $(,)?) => {
        $crate::tri_dialect_test!(@build
            sqlite_pool = $crate::testkit::matrix::Backend::Sqlite.pool(),
            setup = $setup,
            scenarios = [$($name),*]);
    };

    (setup: $setup:path, sqlite: file, scenarios: [ $($name:ident),* $(,)? ] $(,)?) => {
        $crate::tri_dialect_test!(@build
            sqlite_pool = $crate::testkit::matrix::sqlite_file_pool(),
            setup = $setup,
            scenarios = [$($name),*]);
    };

    // The one place the three modules are written. Everything above
    // normalizes into this so the bodies cannot drift — which is the
    // failure this whole harness exists to stop, and it would be a poor
    // joke to reintroduce it inside the macro.
    (@build
        sqlite_pool = $sqlite_pool:expr,
        setup = $setup:expr,
        scenarios = [ $($name:ident),* ]
    ) => {
        $crate::__if_pg! {
            mod tri_postgres {
                use super::*;

                $(
                    #[tokio::test]
                    async fn $name() {
                        let _guard = $crate::testkit::matrix::live_lock().lock().await;
                        let Some(pool) =
                            $crate::testkit::matrix::Backend::Postgres.pool().await
                        else {
                            $crate::testkit::matrix::Backend::Postgres.skip_arm(stringify!($name));
                            return;
                        };
                        ($setup)(&pool).await;
                        super::$name(&pool).await;
                    }
                )*
            }
        }

        $crate::__if_my! {
            mod tri_mysql {
                use super::*;

                $(
                    #[tokio::test]
                    async fn $name() {
                        let _guard = $crate::testkit::matrix::live_lock().lock().await;
                        let Some(pool) =
                            $crate::testkit::matrix::Backend::MySql.pool().await
                        else {
                            $crate::testkit::matrix::Backend::MySql.skip_arm(stringify!($name));
                            return;
                        };
                        ($setup)(&pool).await;
                        super::$name(&pool).await;
                    }
                )*
            }
        }

        $crate::__if_sqlite! {
            mod tri_sqlite {
                use super::*;

                $(
                    #[tokio::test]
                    async fn $name() {
                        // The database is private, but signals and caches are
                        // process-global and shared with the live arms.
                        let _guard = $crate::testkit::matrix::live_lock().lock().await;
                        let pool = $sqlite_pool.await;
                        let Some(pool) = Into::<Option<$crate::sql::Pool>>::into(
                            $crate::testkit::matrix::IntoPoolOption(pool)
                        ) else {
                            unreachable!("SQLite is always available")
                        };
                        ($setup)(&pool).await;
                        super::$name(&pool).await;
                    }
                )*
            }
        }
    };
}

/// Lets the macro accept either `Pool` or `Option<Pool>` for the SQLite
/// arm without knowing which it got.
///
/// `Backend::Sqlite.pool()` yields `Option<Pool>` for symmetry with the
/// live backends; `sqlite_file_pool()` yields a bare `Pool`, because
/// there is nothing to be absent. Rather than force one shape on both
/// and make the common case awkward, the macro wraps whatever it has.
#[doc(hidden)]
pub struct IntoPoolOption<T>(pub T);

impl From<IntoPoolOption<Pool>> for Option<Pool> {
    fn from(w: IntoPoolOption<Pool>) -> Self {
        Some(w.0)
    }
}

impl From<IntoPoolOption<Option<Pool>>> for Option<Pool> {
    fn from(w: IntoPoolOption<Option<Pool>>) -> Self {
        w.0
    }
}

/// Why a test fixture ([`ScratchDb`], `two_tenants::TwoTenants`) could not be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FixtureError {
    /// A database could not be reached.
    #[error(transparent)]
    Connect(#[from] crate::sql::PoolError),
    /// A setup statement failed.
    #[error(transparent)]
    Exec(#[from] crate::sql::ExecError),
    /// Building the fixture's tables failed.
    #[error(transparent)]
    Migrate(#[from] crate::migrate::MigrateError),
    /// Migrating or opening a tenant failed.
    #[cfg(feature = "tenancy")]
    #[error(transparent)]
    Tenancy(#[from] crate::tenancy::TenancyError),
    /// No temp dir for the fixture's files.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The admin URL names no database to put the scratch one next to.
    #[error("`{0}` names no database")]
    NoDatabaseInUrl(String),
}

/// A database of one test's own on a PG or MySQL server, dropped with the
/// guard, also when the test panics. Schema tenants' login roles go with it.
#[derive(Debug)]
pub struct ScratchDb {
    name: String,
    admin_url: String,
    url: String,
    logins: Vec<String>,
}

impl ScratchDb {
    /// Creates `<prefix>_<pid>_<nanos>` on the server behind `admin_url`.
    ///
    /// # Panics
    /// When the server refuses; see [`Self::try_create`].
    pub async fn create(admin_url: &str, prefix: &str) -> Self {
        Self::try_create(admin_url, prefix)
            .await
            .unwrap_or_else(|e| panic!("create scratch database {prefix}: {e}"))
    }

    /// [`Self::create`], with the error returned.
    ///
    /// # Errors
    /// The connect or `CREATE DATABASE` failure.
    pub async fn try_create(admin_url: &str, prefix: &str) -> Result<Self, FixtureError> {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self::try_named(admin_url, &format!("{prefix}_{}_{nanos}", process::id())).await
    }

    /// Creates `name` exactly, dropping a copy an earlier run left.
    ///
    /// # Panics
    /// When the server refuses.
    pub async fn named(admin_url: &str, name: &str) -> Self {
        Self::try_named(admin_url, name)
            .await
            .unwrap_or_else(|e| panic!("create scratch database {name}: {e}"))
    }

    async fn try_named(admin_url: &str, name: &str) -> Result<Self, FixtureError> {
        let url = with_database(admin_url, name)
            .ok_or_else(|| FixtureError::NoDatabaseInUrl(admin_url.to_owned()))?;
        let admin = Pool::connect(admin_url).await?;
        let quoted = admin.dialect().quote_ident(name);
        for sql in [
            format!("DROP DATABASE IF EXISTS {quoted}"),
            format!("CREATE DATABASE {quoted}"),
        ] {
            let done = sql::raw_execute_pool(&sql, Vec::new(), &admin).await;
            if let Err(e) = done {
                admin.close().await;
                return Err(e.into());
            }
        }
        admin.close().await;
        Ok(Self {
            url,
            name: name.to_owned(),
            admin_url: admin_url.to_owned(),
            logins: Vec::new(),
        })
    }

    /// Guards `name`, which the test has the code under test create: drops
    /// a copy an earlier run left, but creates nothing.
    ///
    /// # Panics
    /// When the server refuses.
    pub async fn adopt(admin_url: &str, name: &str) -> Self {
        let made = Self::named(admin_url, name).await;
        let admin = Pool::connect(admin_url).await.expect("connect admin");
        let sql = format!("DROP DATABASE {}", admin.dialect().quote_ident(name));
        sql::raw_execute_pool(&sql, Vec::new(), &admin)
            .await
            .expect("drop database");
        admin.close().await;
        made
    }

    /// Drops `login`, a PG role or a MySQL user, with the database. Call it
    /// before the login is made, so a test that fails leaves none behind.
    pub fn owns_login(&mut self, login: &str) {
        self.logins.push(login.to_owned());
    }

    /// The database's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A URL on the database, with the admin URL's credentials.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// PostgreSQL's `WITH (FORCE)` for MySQL and MariaDB. Their `DROP DATABASE`
/// waits for an open transaction, and the drop blocks the test's runtime: a
/// rollback still queued there would never be sent.
async fn end_mysql_sessions(admin: &Pool, database: &str) {
    if admin.dialect().kind() != DialectKind::Mysql {
        return;
    }
    let sql = "SELECT CAST(ID AS SIGNED) FROM information_schema.PROCESSLIST WHERE DB = ?";
    let open: Result<Vec<(i64,)>, _> = sql::raw_query_pool(sql, vec![database.into()], admin).await;
    match open {
        Ok(ids) => {
            for (id,) in ids {
                // One that ended by itself meanwhile is an error, and fine.
                let _ = sql::raw_execute_pool(&format!("KILL {id}"), Vec::new(), admin).await;
            }
        }
        Err(e) => eprintln!("could not list the sessions on {database}: {e}"),
    }
}

impl Drop for ScratchDb {
    fn drop(&mut self) {
        let (admin_url, name, url) = (self.admin_url.clone(), self.name.clone(), self.url.clone());
        let logins = std::mem::take(&mut self.logins);
        // Own thread and runtime: this may run inside a test's runtime or its unwind.
        let dropped = thread::spawn(move || {
            let rt = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                #[cfg(feature = "postgres")]
                let roles = tenant_roles_in(&url).await;
                #[cfg(not(feature = "postgres"))]
                let roles: Vec<String> = {
                    let _ = &url;
                    Vec::new()
                };
                let admin = Pool::connect(&admin_url).await.map_err(|e| e.to_string())?;
                let dialect = admin.dialect();
                let force = if dialect.kind() == DialectKind::Postgres {
                    " WITH (FORCE)"
                } else {
                    ""
                };
                let sql = format!(
                    "DROP DATABASE IF EXISTS {}{force}",
                    dialect.quote_ident(&name)
                );
                end_mysql_sessions(&admin, &name).await;
                let res = sql::raw_execute_pool(&sql, Vec::new(), &admin).await;
                // MySQL refuses `DROP ROLE` as a prepared statement.
                let login_kind = match dialect.kind() {
                    DialectKind::Mysql => "USER",
                    _ => "ROLE",
                };
                // Logins are server-wide; once the database is gone nothing holds them.
                for login in roles.into_iter().chain(logins) {
                    let quoted = dialect.quote_ident(&login);
                    let sql = format!("DROP {login_kind} IF EXISTS {quoted}");
                    if let Err(e) = sql::raw_execute_pool(&sql, Vec::new(), &admin).await {
                        eprintln!("could not drop the login {login}: {e}");
                    }
                }
                admin.close().await;
                res.map(drop).map_err(|e| e.to_string())
            })
        })
        .join();
        if let Err(e) = dropped.unwrap_or_else(|_| Err("drop thread panicked".to_owned())) {
            eprintln!("could not drop scratch database {}: {e}", self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "sqlite")]
    use crate::sql::Auto;

    #[test]
    fn a_required_backend_without_a_url_panics() {
        assert_eq!(required_url(None, None, "DATABASE_URL", "postgres"), None);
        assert_eq!(
            required_url(None, Some("mysql"), "DATABASE_URL", "postgres"),
            None
        );
        let url = Some("postgres://x/y".to_owned());
        assert_eq!(
            required_url(url.clone(), Some("postgres"), "DATABASE_URL", "postgres"),
            url
        );
        let caught = std::panic::catch_unwind(|| {
            required_url(None, Some("mysql, postgres"), "DATABASE_URL", "postgres")
        });
        assert!(caught.is_err());
    }

    /// The env var each backend reads. `MYSQL_TEST_URL` is the one that
    /// matters: every CI job setting both points `DATABASE_URL` at
    /// PostgreSQL, so a MySQL suite reading it would connect to the
    /// wrong server and pass.
    #[test]
    fn each_backend_reads_its_own_env_var() {
        assert_eq!(Backend::Postgres.env_var(), Some("DATABASE_URL"));
        assert_eq!(Backend::MySql.env_var(), Some("MYSQL_TEST_URL"));
        assert_eq!(
            Backend::Sqlite.env_var(),
            None,
            "SQLite is in-memory and must never gate on configuration"
        );
    }

    /// Each slot gets its own database next to the configured one; the
    /// rest of the URL is kept.
    #[test]
    fn a_slot_database_sits_next_to_the_configured_one() {
        let db = SlotDatabase::of("V", "mysql://u:p@h:3306/rustango_test?ssl-mode=disabled", 3);
        assert_eq!(db.name.as_str(), "rustango-test-s3");
        assert_eq!(
            db.url,
            "mysql://u:p@h:3306/rustango-test-s3?ssl-mode=disabled"
        );
        let db = SlotDatabase::of("V", "postgres://u@h/Live_Iso", 0);
        assert_eq!(db.url, "postgres://u@h/live-iso-s0");
    }

    /// A `/` in the query does not start the database name.
    #[test]
    fn a_path_in_the_query_stays_there() {
        let url = "postgres://u:p@h:5432/app?sslrootcert=/etc/ca.pem";
        assert_eq!(
            with_database(url, "own").as_deref(),
            Some("postgres://u:p@h:5432/own?sslrootcert=/etc/ca.pem")
        );
        assert_eq!(
            with_database("mysql://h/app", "own").as_deref(),
            Some("mysql://h/own")
        );
        assert_eq!(with_database("postgres://u@h:5432?a=/b", "own"), None);
    }

    #[test]
    #[should_panic(expected = "must name a database")]
    fn a_slot_database_needs_a_database_in_the_url() {
        let _ = SlotDatabase::of("V", "postgres://u@h:5432", 1);
    }

    /// The names must match `Dialect::name`, which logs and test labels use.
    #[test]
    fn dialect_names_match_the_dialect_impls() {
        assert_eq!(Backend::Postgres.dialect_name(), "postgres");
        assert_eq!(Backend::MySql.dialect_name(), "mysql");
        assert_eq!(Backend::Sqlite.dialect_name(), "sqlite");
    }

    /// Proven against real pools rather than a second copy of the table:
    /// whatever is configured here must report the kind its `Backend` claims.
    #[tokio::test]
    async fn a_pool_reports_the_name_its_backend_claims() {
        let mut checked = 0;
        for backend in [Backend::Postgres, Backend::MySql, Backend::Sqlite] {
            if let Some(pool) = backend.pool().await {
                assert_eq!(
                    pool.dialect().kind(),
                    backend.kind(),
                    "{backend:?} opens a pool of another dialect, so `by_dialect!` \
                     would pick the wrong arm"
                );
                checked += 1;
            }
        }
        // SQLite needs no configuration, so when it is compiled in there
        // is no honest way to check nothing. Without it, a build with
        // only `postgres` and no `DATABASE_URL` legitimately has no
        // backend — that is a skip, not a failure. Demanding a pool
        // unconditionally made this fail on `--features tenancy`, which
        // is the feature set the pre-push hook uses.
        #[cfg(feature = "sqlite")]
        assert!(
            checked > 0,
            "SQLite is compiled in and needs no configuration, so at least \
             one backend must have been checked — a zero here means the \
             loop is not reaching `Backend::pool` at all"
        );
        #[cfg(not(feature = "sqlite"))]
        if checked == 0 {
            eprintln!(
                "no backend configured on this build (sqlite not compiled in, \
                 no DATABASE_URL / MYSQL_TEST_URL) — nothing to check"
            );
        }
    }

    /// `by_dialect!` selects the arm for the pool it is given, and hands
    /// back that arm's reason.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn by_dialect_selects_the_running_dialects_arm() {
        let pool = Backend::Sqlite.pool().await.expect("sqlite");

        let picked = crate::by_dialect! { &pool,
            postgres => 1, because "pg",
            mysql    => 2, because "my",
            sqlite   => 3, because "sq",
        };
        assert_eq!(picked.value, 3, "should take the SQLite arm");
        assert_eq!(
            picked.why, "sq",
            "the reason must travel with the value — it is what a failing \
             assertion prints"
        );
    }

    /// In CI a missing extension fails unless the job's image declares it.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_missing_extension_skips_only_outside_ci_or_when_declared() {
        assert!(extension_may_skip(false, None, "vector"));
        assert!(!extension_may_skip(true, None, "vector"));
        assert!(!extension_may_skip(true, Some("postgis"), "vector"));
        assert!(extension_may_skip(true, Some("hstore, postgis"), "postgis"));
        assert!(!extension_may_skip(
            true,
            Some("postgis_topology"),
            "postgis"
        ));
    }

    /// An unset backend skips; it does not fail and does not fabricate a
    /// pool. This is the half of the policy that stays permissive.
    #[tokio::test]
    async fn an_unconfigured_backend_yields_no_pool() {
        // Guarded rather than assumed: if the developer running this has
        // MYSQL_TEST_URL exported, the correct outcome is a pool.
        if env::var("MYSQL_TEST_URL").is_ok() {
            eprintln!("MYSQL_TEST_URL is set — skipping the unset-path assertion");
            return;
        }
        assert!(
            Backend::MySql.pool().await.is_none(),
            "an unset env var means `not configured here`, which skips"
        );
    }

    /// Model for [`fresh_table_creates_a_writable_table_from_the_schema`].
    /// At module scope because `#[derive(Model)]` emits `super::`-relative
    /// paths and cannot be declared inside a function body.
    #[derive(crate::Model, Debug, Clone)]
    #[rustango(table = "matrix_selftest_row")]
    #[rustango(app = "testkit_matrix_selftest")]
    #[allow(dead_code)]
    #[cfg(feature = "sqlite")]
    pub struct Row {
        #[rustango(primary_key)]
        id: Auto<i64>,
        #[rustango(max_length = 32)]
        label: String,
    }

    /// A file-backed pool is one database across *simultaneous*
    /// connections.
    ///
    /// The barrier is load-bearing: without it eight spawned inserts
    /// finish fast enough to be served by one pooled connection —
    /// measured `max_connections=10` with `size=1` — so they prove
    /// nothing about sharing. Holding every connection open until all
    /// eight exist forces the pool to open eight.
    ///
    /// **What this does not show.** It was written to prove a file
    /// differs from `sqlite::memory:`, and it does not: the same test
    /// passes against `:memory:`. sqlx shares an in-memory database
    /// across a pool's connections, so the premise behind those suites
    /// reaching for a temp file — `jobs_sqlite_live` says in-memory
    /// "defeats the multi-worker test" — does not hold here, at least
    /// for connection sharing. Those suites may be simplifiable; that
    /// is a separate question and wants its own evidence.
    ///
    /// The invariant asserted is still worth holding: writers on distinct
    /// connections, all held at once, land in one database. They write in
    /// turn: racing the write lock hit `database is locked` on Windows CI
    /// even with the 5 s busy timeout.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_file_backed_pool_is_one_database_across_connections() {
        use crate::sql::CounterPool as _;
        use std::sync::Arc;

        const N: usize = 8;
        let pool = sqlite_file_pool().await;
        fresh_table::<Row>(&pool).await;

        let barrier = Arc::new(tokio::sync::Barrier::new(N));
        let turn = Arc::new(Mutex::new(()));
        let mut tasks = Vec::new();
        for i in 0..N {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            let turn = Arc::clone(&turn);
            tasks.push(tokio::spawn(async move {
                let sq = pool
                    .as_sqlite()
                    .expect("sqlite_file_pool returns a SQLite pool");
                // Hold a connection, and do not let go until every task
                // holds one too.
                let mut conn = sq.acquire().await.expect("acquire");
                barrier.wait().await;
                let _turn = turn.lock().await;
                sqlx::query("INSERT INTO matrix_selftest_row (label) VALUES (?)")
                    .bind(format!("row-{i}"))
                    .execute(&mut *conn)
                    .await
                    .expect("insert on a held connection");
            }));
        }
        for t in tasks {
            t.await.expect("writer task");
        }

        assert_eq!(
            Row::objects().count(&pool).await.expect("count"),
            N as i64,
            "all {N} writers held their own connection at once and must still \
             share one database — a short count would mean each connection got \
             its own, which is what `:memory:` was assumed to do and measurably \
             does not"
        );
    }

    /// `fresh_table` builds from `M::SCHEMA` and leaves a table the ORM
    /// can actually write to — the property that makes a port mechanical
    /// instead of a hand-translation of DDL.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn fresh_table_creates_a_writable_table_from_the_schema() {
        use crate::sql::FetcherPool as _;

        let pool = Backend::Sqlite.pool().await.expect("sqlite");
        fresh_table::<Row>(&pool).await;

        // Round-trip through the ORM, not a raw statement: the point is
        // that the emitted DDL matches what the ORM expects to write.
        let mut row = Row {
            id: Auto::Unset,
            label: "hello".into(),
        };
        row.save(&pool).await.expect("insert into emitted table");

        let found: Vec<Row> = Row::objects().fetch(&pool).await.expect("fetch");
        assert_eq!(found.len(), 1, "the row written should be the row read");
        assert_eq!(found[0].label, "hello");

        // And it is *fresh*: a second call drops and recreates rather
        // than inheriting the previous run's rows.
        fresh_table::<Row>(&pool).await;
        let after: Vec<Row> = Row::objects().fetch(&pool).await.expect("fetch");
        assert!(
            after.is_empty(),
            "fresh_table must drop the table, not reuse it — a live backend \
             keeps tables between runs and a stale one silently inherits \
             the previous schema"
        );
    }
}
