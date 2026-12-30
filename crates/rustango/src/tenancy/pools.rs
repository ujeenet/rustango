//! [`TenantPools`] — lazy connection registry for multi-tenant rustango.
//!
//! Two storage modes coexist:
//!
//! * **Schema mode** (`Org.storage_mode == "schema"`). Tenant data
//!   lives in a Postgres schema inside the registry DB. Each tenant gets
//!   two small `search_path`-scoped pools, for [`TenantPools::scoped_pool`]
//!   and for [`TenantPools::acquire`], so a busy tenant never takes the
//!   registry's connections.
//!
//! * **Database mode** (`Org.storage_mode == "database"`). Tenant data
//!   lives in a separate Postgres database. `Org.database_url` is a
//!   *secret reference* — [`SecretsResolver`] turns it into the actual
//!   connection URL, then we lazy-build a dedicated `PgPool` and cache
//!   it. Strong isolation, per-tenant connection budget. On Postgres
//!   [`TenantPools::acquire`] takes from a second pool of its own, so a
//!   held connection never waits on the queries' pool.
//!
//! ## Cache shape
//!
//! Both caches are `RwLock<HashMap<slug, CachedPool>>`, bounded, and
//! LRU past their cap: the most idle entry is evicted and the new
//! tenant takes the slot. The cap is the live pool count, so the
//! connection budgets below are real. Before 0.57.12 database mode
//! refused forever and schema mode rebuilt a pool per request.
//! Each entry remembers the `database_url` / schema it was
//! built from; an `Org` naming another one is a miss.
//!
//! Schema-mode tenants don't consume the *database* cache. Their
//! separate caches hold the `search_path`-scoped pools
//! [`TenantPools::scoped_pool`] and [`TenantPools::acquire`] use.
//!
//! The two budgets are deliberately separate: one shared cap would let
//! schema-mode tenants silently eat a mixed deployment's database-mode
//! capacity.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, Weak};

#[cfg(feature = "postgres")]
use super::logins::{
    readiness, Fleet, GrantPlan, Grantor, LoginAdmin, LoginScope, Migrates, OwnLogin, ProbeAt,
    Readiness, TenantAuth, TenantLogin,
};
use crate::sql::sqlx::{self, Database};
#[cfg(feature = "postgres")]
use crate::sql::{PgPool, PgPoolOptions};
use tokio::sync::RwLock;
use tracing::Instrument as _;

use super::error::TenancyError;
use super::secrets::{ChainSecretsResolver, SecretsResolver, TenantSecrets};
#[cfg(feature = "postgres")]
use crate::core::tenant::effective_schema;
use crate::core::tenant::{BackendKind, Org, StorageMode};

/// Configuration for [`TenantPools`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TenantPoolsConfig {
    /// Maximum number of database-mode pools cached simultaneously.
    /// Past it the most idle tenant is evicted and reconnects on its
    /// next request. Schema-mode tenants don't count against this.
    ///
    /// It is the live pool count, so the connection ceiling is this
    /// times `database_pool_max_connections`. `0` disables caching.
    /// Default: 64.
    pub max_cached_database_pools: usize,
    /// Per-pool `max_connections` for database-mode tenants. On Postgres
    /// each tenant has two such pools, its queries' and the held
    /// connections' (no idle ones), so budget twice this. Keep
    /// small enough that a fleet fan-out doesn't exhaust Postgres'
    /// `max_connections`, but large enough that a single tenant's
    /// concurrent admin traffic (page render + thumbnail fan-out
    /// + background tasks) doesn't deadlock — the framework's
    /// `Tenant` extractor pins one connection for the handler's
    /// whole lifetime, so handlers that also call `fetch_pool(...)`
    /// inside need at least one extra slot to make progress.
    /// 4 is far too tight for that pattern; 16 leaves headroom
    /// without flooding upstream PG. Default: 16.
    pub database_pool_max_connections: u32,

    // Connection-time tuning: sqlx's defaults for timeout, lifetime and
    // idle time do not suit slow upstreams such as vault-resolved DSNs or
    // distant databases.
    /// Per-pool `min_connections` for database-mode tenants. When
    /// non-zero, sqlx keeps that many connections warm at all
    /// times — first-request latency drops because the TCP /
    /// TLS / auth round-trip is paid at boot rather than on the
    /// hot path. Recommend `1` for production tenants that get
    /// regular traffic, `0` for cold tenants with sparse hits
    /// (the default; preserves pre-0.27.7 behavior). Default: 0.
    pub database_pool_min_connections: u32,

    /// `acquire_timeout` for database-mode tenant pools — how long
    /// `pool.acquire()` waits for an available connection before
    /// erroring with `PoolTimedOut`. Sqlx's default is 30s.
    /// Default: 30s.
    pub database_pool_acquire_timeout: std::time::Duration,

    /// `idle_timeout` — close connections that have sat idle this
    /// long. `None` keeps idle connections forever (sqlx default).
    /// Set when running against a load balancer / Postgres with
    /// `idle_in_transaction_session_timeout` to avoid stale-
    /// connection errors. Default: `Some(10 minutes)`.
    pub database_pool_idle_timeout: Option<std::time::Duration>,

    /// `max_lifetime` — force a connection to be recycled after
    /// this duration, regardless of activity. Helps with rolling
    /// PG credential rotations (vault leases, cloud IAM tokens).
    /// `None` disables. Default: `Some(30 minutes)`.
    pub database_pool_max_lifetime: Option<std::time::Duration>,

    /// When `true`, the server builder (`Builder::into_router`) builds
    /// pools for every active database-mode tenant before it serves,
    /// through [`TenantPools::prewarm_database_tenants`]. Bounded by
    /// `max_cached_database_pools`. Schema-mode tenants are not
    /// pre-warmed: their pools are built on first use. Default: `false`.
    pub prewarm_active_tenants: bool,

    // Schema-mode scoped-pool caching.
    /// Maximum number of schema-mode *scoped* pools cached
    /// simultaneously — the `search_path`-baked pools handed out by
    /// [`TenantPools::scoped_pool`].
    ///
    /// Counted separately from `max_cached_database_pools` on
    /// purpose: sharing one budget would silently halve a mixed
    /// deployment's database-mode capacity the moment schema-mode
    /// tenants started consuming slots.
    ///
    /// Past the cap the most idle scoped pool is evicted and the new
    /// tenant takes its slot. Safe here because a scoped pool is
    /// cheap to rebuild: same server, only `search_path` differs.
    /// Before 0.57.12 it returned an uncached pool per call instead,
    /// uncapped.
    ///
    /// Budget the worst case as `max_cached_scoped_pools *
    /// (scoped_pool_max_connections + scoped_held_pool_max_connections)`
    /// concurrent connections against the registry server, plus the
    /// registry pool itself, and keep that under its `max_connections`.
    /// The defaults give 16 × (3 + 1) = 64, which with a 10-connection
    /// registry pool fits a stock Postgres' 100. Boot warns when the
    /// server's limit, less its reserved slots, is lower than this budget.
    /// Raise the knobs on a bigger server or behind PgBouncer.
    /// Default: 16.
    pub max_cached_scoped_pools: usize,

    /// `max_connections` of a schema-mode tenant's queries pool, the one
    /// `t.pool()` uses. A quiet tenant closes its connections after
    /// `database_pool_idle_timeout` (`min_connections = 0`).
    /// Default: 3.
    pub scoped_pool_max_connections: u32,

    /// `max_connections` of a schema-mode tenant's held pool, the one
    /// `Tenant::conn` takes from, apart from the queries pool so neither
    /// waits on the other. Past it a `Tenant::conn` waits up to
    /// `database_pool_acquire_timeout`, then fails with
    /// [`TenancyError::TenantConnBusy`]. Default: 1.
    pub scoped_held_pool_max_connections: u32,

    /// Most database-mode pools built at once, across tenants. A build
    /// waits up to `database_pool_acquire_timeout` for a slot, then fails
    /// with [`TenancyError::PoolBusy`] (a 503). `0` means no limit. Default: 16.
    pub max_concurrent_pool_builds: usize,

    /// Most database-mode pools built per minute; past it a build fails
    /// with [`TenancyError::PoolBusy`]. Bounds the reconnect storm when
    /// requests cycle through more tenants than the cache holds.
    /// `0` means no limit. Default: 600, and job workers and sweeps then
    /// have the same amount for themselves, so requests cannot starve them;
    /// any other value is one budget for all.
    pub max_pool_builds_per_minute: u32,

    /// The app's media disks. With the `media` feature, purging a tenant
    /// deletes its `rustango_media` objects from them first.
    /// Default: `None` (objects are counted and left).
    pub media_storage: Option<crate::storage::StorageRegistry>,

    /// Schema tenants' pools log in as a role of their own with rights on
    /// their schema only, so tenant SQL naming another schema is refused.
    /// The registry login needs `CREATEROLE`; passwords derive from
    /// `RUSTANGO_TENANT_ROLE_SECRET`. `false` shares the registry login,
    /// as before 0.66.0. Postgres only. Default: `true`.
    pub schema_tenant_roles: bool,

    /// Tests only: a purge's wait for other servers, instead of the settle time.
    #[cfg(feature = "testkit")]
    pub(crate) purge_settle: Option<std::time::Duration>,
}

#[cfg(feature = "testkit")]
impl TenantPoolsConfig {
    /// Tests only: how long a purge waits for other servers to see the
    /// tenant switched off. Wins over [`crate::testkit::skip_purge_settle`].
    #[doc(hidden)]
    #[must_use]
    pub fn with_purge_settle(mut self, wait: std::time::Duration) -> Self {
        self.purge_settle = Some(wait);
        self
    }

    pub(crate) fn purge_settle(&self) -> Option<std::time::Duration> {
        self.purge_settle
    }
}

with_setters!(TenantPoolsConfig {
    with_max_cached_database_pools => max_cached_database_pools: usize,
    with_database_pool_max_connections => database_pool_max_connections: u32,
    with_database_pool_min_connections => database_pool_min_connections: u32,
    with_database_pool_acquire_timeout => database_pool_acquire_timeout: std::time::Duration,
    with_database_pool_idle_timeout => database_pool_idle_timeout: Option<std::time::Duration>,
    with_database_pool_max_lifetime => database_pool_max_lifetime: Option<std::time::Duration>,
    with_prewarm_active_tenants => prewarm_active_tenants: bool,
    with_max_cached_scoped_pools => max_cached_scoped_pools: usize,
    with_scoped_pool_max_connections => scoped_pool_max_connections: u32,
    with_scoped_held_pool_max_connections => scoped_held_pool_max_connections: u32,
    with_max_concurrent_pool_builds => max_concurrent_pool_builds: usize,
    with_max_pool_builds_per_minute => max_pool_builds_per_minute: u32,
    with_media_storage => media_storage: Option<crate::storage::StorageRegistry>,
    with_schema_tenant_roles => schema_tenant_roles: bool,
});

#[cfg(feature = "postgres")]
impl TenantPoolsConfig {
    /// Most registry-server connections the schema-mode pools open:
    /// a queries pool and a held pool per cached tenant.
    pub(crate) fn scoped_connection_budget(&self) -> u64 {
        let per_tenant = u64::from(self.scoped_pool_max_connections)
            + u64::from(self.scoped_held_pool_max_connections);
        self.max_cached_scoped_pools as u64 * per_tenant
    }
}

#[cfg(all(feature = "config", feature = "manage"))]
impl TenantPoolsConfig {
    /// This config with the `[tenancy]` pool caps filled in. App code wins
    /// over settings: a cap it changed from the default stays, and the
    /// setting it hides is logged.
    pub(crate) fn with_settings(mut self, s: &crate::config::TenancySettings) -> Self {
        fn fill<T: PartialEq + Copy + std::fmt::Display>(
            key: &str,
            cap: &mut T,
            default: T,
            setting: Option<T>,
        ) {
            let Some(setting) = setting.filter(|v| v != cap) else {
                return;
            };
            if *cap == default {
                *cap = setting;
            } else {
                tracing::warn!(
                    target: "rustango::tenancy::pools",
                    kept = %cap,
                    ignored = %setting,
                    "[tenancy] {key} is ignored: the app already set it in code"
                );
            }
        }
        let d = Self::default();
        fill(
            "max_cached_database_pools",
            &mut self.max_cached_database_pools,
            d.max_cached_database_pools,
            s.max_cached_database_pools.map(Into::into),
        );
        fill(
            "database_pool_max_connections",
            &mut self.database_pool_max_connections,
            d.database_pool_max_connections,
            s.database_pool_max_connections.map(Into::into),
        );
        fill(
            "max_cached_scoped_pools",
            &mut self.max_cached_scoped_pools,
            d.max_cached_scoped_pools,
            s.max_cached_scoped_pools.map(Into::into),
        );
        fill(
            "scoped_pool_max_connections",
            &mut self.scoped_pool_max_connections,
            d.scoped_pool_max_connections,
            s.scoped_pool_max_connections.map(Into::into),
        );
        self
    }
}

impl Default for TenantPoolsConfig {
    fn default() -> Self {
        Self {
            max_cached_database_pools: 64,
            database_pool_max_connections: 16,
            // Below: zeros / None preserve pre-0.27.7 behavior so
            // existing apps don't see surprise behavior on upgrade.
            // Apps that want hot pools opt in via `.config(...)`.
            database_pool_min_connections: 0,
            database_pool_acquire_timeout: std::time::Duration::from_secs(30),
            database_pool_idle_timeout: Some(std::time::Duration::from_secs(10 * 60)),
            database_pool_max_lifetime: Some(std::time::Duration::from_secs(30 * 60)),
            prewarm_active_tenants: false,
            // 16 × (3 + 1) = 64 registry-server connections at worst: fits
            // a stock Postgres (max_connections = 100) with the registry pool.
            max_cached_scoped_pools: 16,
            scoped_pool_max_connections: 3,
            scoped_held_pool_max_connections: 1,
            max_concurrent_pool_builds: 16,
            max_pool_builds_per_minute: POOL_BUILDS_PER_MINUTE,
            media_storage: None,
            schema_tenant_roles: true,
            #[cfg(feature = "testkit")]
            purge_settle: None,
        }
    }
}

/// Outcome of [`TenantPools::prewarm_database_tenants`]. Counts —
/// not lists — so the type stays small enough to log + persist.
/// Per-tenant errors are written to the tracing log during
/// pre-warm; consumers needing them should subscribe to the
/// `crate::tenancy::pools` target.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct PrewarmReport {
    /// Number of active database-mode tenants the registry returned.
    pub total_active: usize,
    /// Number of pools successfully built and cached.
    pub warmed: usize,
    /// Number of tenants whose pool build failed (skipped, not
    /// fatal — see tracing logs for details).
    pub failed: usize,
    /// Number of tenants skipped because the cache cap was already
    /// reached. Bump `TenantPoolsConfig::max_cached_database_pools`
    /// to pre-warm more.
    pub skipped_cap: usize,
}

pub use crate::sql::tenant_conn::TenantConn;

mod sealed {
    pub trait Sealed {}
}

/// A backend tenancy runs on: Postgres, MySQL or SQLite. Sealed, so the
/// three are the whole set and generic tenancy code needs this one bound:
///
/// ```compile_fail,E0277
/// use rustango::sql::sqlx;
/// use rustango::tenancy::TenantPools;
/// fn pools<DB: sqlx::Database>(registry: rustango::sql::DbPool<DB>) -> TenantPools<DB> {
///     TenantPools::new(registry)
/// }
/// ```
pub trait TenantDb: Database + sealed::Sealed {
    /// The `Org::backend_kind` of a tenant this backend's pools serve.
    #[doc(hidden)]
    const BACKEND: BackendKind;

    /// Erase to the backend-agnostic [`crate::sql::Pool`].
    fn into_pool(pool: crate::sql::DbPool<Self>) -> crate::sql::Pool;

    /// Open a registry with the framework's pool setup: `[database]`
    /// tuning, the checkout ping and, on SQLite, WAL and a created file.
    #[doc(hidden)]
    fn connect_registry(
        url: &str,
    ) -> impl std::future::Future<Output = Result<crate::sql::DbPool<Self>, crate::sql::PoolError>> + Send;

    /// Connect options for a tenant database `url`, with the same per-backend
    /// setup as the registry (the MySQL connection collation).
    #[doc(hidden)]
    fn connect_options(
        url: &str,
    ) -> Result<<Self::Connection as sqlx::Connection>::Options, sqlx::Error>;
}

macro_rules! tenant_db {
    ($feature:literal, $db:ty, $kind:expr, $connect:ident, $options:path) => {
        #[cfg(feature = $feature)]
        impl sealed::Sealed for $db {}

        #[cfg(feature = $feature)]
        impl TenantDb for $db {
            const BACKEND: BackendKind = $kind;

            fn into_pool(pool: crate::sql::DbPool<Self>) -> crate::sql::Pool {
                crate::sql::Pool::from(pool)
            }

            fn connect_registry(
                url: &str,
            ) -> impl std::future::Future<
                Output = Result<crate::sql::DbPool<Self>, crate::sql::PoolError>,
            > + Send {
                crate::sql::Pool::$connect(url)
            }

            fn connect_options(
                url: &str,
            ) -> Result<<Self::Connection as sqlx::Connection>::Options, sqlx::Error> {
                $options(url)
            }
        }
    };
}
#[cfg(feature = "postgres")]
fn parse_options<O: std::str::FromStr<Err = sqlx::Error>>(url: &str) -> Result<O, sqlx::Error> {
    url.parse()
}
tenant_db!(
    "postgres",
    sqlx::Postgres,
    BackendKind::Postgres,
    connect_postgres,
    parse_options
);
tenant_db!(
    "mysql",
    sqlx::MySql,
    BackendKind::MySql,
    connect_mysql,
    crate::sql::mysql_connect_options
);
tenant_db!(
    "sqlite",
    sqlx::Sqlite,
    BackendKind::Sqlite,
    connect_sqlite,
    crate::sql::sqlite_connect_options
);

/// Where a Postgres tenant's rows live. A schema tenant's are in a schema
/// of the registry database, reached through its own `search_path` pools
/// (logged in as its own role when `schema_tenant_roles` is on); a database
/// tenant has a pool of its own.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone)]
pub(crate) enum TenantPool {
    Schema { schema: String, registry: PgPool },
    Database { pool: Arc<PgPool> },
}

/// A cached tenant pool plus its LRU stamp. The stamp is a counter,
/// not a clock — eviction needs only the ordering.
pub(super) struct CachedPool<DB: Database> {
    pub(super) pool: Arc<crate::sql::DbPool<DB>>,
    source: PoolSource,
    last_used: AtomicU64,
    /// A miss from then on: a pool on a rotated-out password is retried.
    expires: Option<std::time::Instant>,
}

/// What a cached pool was built from. An `Org` naming another source is
/// a miss, so an edit made by another process reaches this one.
/// No `Debug`: the URL can carry a password.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum PoolSource {
    /// `Org.database_url` as stored (the secret reference, unresolved).
    Database {
        url: Option<String>,
        login: LoginFingerprint,
    },
    /// The schema baked into the pool's `search_path`.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Schema {
        schema: String,
        login: LoginFingerprint,
    },
}

/// Whose pool it is and which derived login it logs in as, beside the name
/// its URL or schema gives: the org row, its `login_generation` (a bump on
/// any pod is a miss here) and the secrets it derives from. Compared per request.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct LoginFingerprint {
    /// The org row: a tenant re-created under the slug elsewhere never
    /// gets the old one's pool, which may still hold its dropped storage.
    org: Option<i64>,
    generation: i32,
    secrets: u64,
}

impl PoolSource {
    pub(super) fn database(org: &Org, secrets: &LoginSecrets) -> Self {
        Self::Database {
            url: org.database_url.clone(),
            login: LoginFingerprint::of(org, secrets),
        }
    }

    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(super) fn schema(org: &Org, schema: &str, secrets: &LoginSecrets) -> Self {
        Self::Schema {
            schema: schema.to_owned(),
            login: LoginFingerprint::of(org, secrets),
        }
    }
}

impl LoginFingerprint {
    fn of(org: &Org, secrets: &LoginSecrets) -> Self {
        Self {
            org: org.id.get().copied(),
            generation: org.login_generation,
            secrets: secrets.id,
        }
    }
}

/// The secrets tenant logins derive from, read on first use only: a fleet
/// of shared logins never reads them. `id` tells two sets apart without
/// reading either.
pub(super) struct LoginSecrets {
    id: u64,
    deriver: std::sync::OnceLock<Result<super::logins::LoginDeriver, super::logins::SecretError>>,
}

impl LoginSecrets {
    fn new(deriver: Option<super::logins::LoginDeriver>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let cell = std::sync::OnceLock::new();
        if let Some(d) = deriver {
            let _ = cell.set(Ok(d));
        }
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            deriver: cell,
        }
    }

    /// The deriver, its secrets read here on first use.
    fn deriver(&self) -> Result<&super::logins::LoginDeriver, super::logins::LoginError> {
        self.deriver
            .get_or_init(super::logins::LoginDeriver::from_env)
            .as_ref()
            .map_err(|e| super::logins::LoginError::Secret(e.clone()))
    }
}

/// How a fleet's tenant URLs resolve, without its pools: owned, so an app's
/// setup hook can ask too.
#[derive(Clone)]
pub(crate) struct TenantUrls {
    registry: crate::sql::Pool,
    template: Option<String>,
    secrets: TenantSecrets,
    logins: Arc<LoginSecrets>,
}

impl TenantUrls {
    pub(crate) fn registry(&self) -> &crate::sql::Pool {
        &self.registry
    }

    pub(crate) fn secrets(&self) -> &TenantSecrets {
        &self.secrets
    }

    /// `org`'s URL, its own or the template's, before any login goes in.
    pub(crate) async fn url(&self, org: &Org) -> Result<String, TenancyError> {
        let reference = self.database_url_ref(org)?;
        Ok(self.secrets.resolve(&reference).await?)
    }

    /// See [`TenantPools::pool_login`].
    pub(crate) async fn pool_login(
        &self,
        org: &Org,
    ) -> Result<super::logins::PoolLogin, TenancyError> {
        let url = self.url(org).await?;
        let generation = super::logins::LoginGeneration::of(org)?;
        let login = super::logins::PoolLogin::resolve(
            &org.slug,
            url,
            org.database_url.is_none(),
            generation,
            &|| self.logins.deriver(),
        )?;
        // Derived logins only: a cold build of any other reads no record.
        if login.is_derived() {
            let record = super::db_server::TenantDatabase::of_org(&self.registry, org).await?;
            let recorded = record.and_then(|r| r.login_name);
            login.check_record(&org.slug, recorded.as_deref())?;
        }
        Ok(login)
    }

    /// `org`'s `database_url` reference, else the template's.
    fn database_url_ref<'o>(
        &self,
        org: &'o Org,
    ) -> Result<std::borrow::Cow<'o, str>, TenancyError> {
        database_url_ref(org, self.template.as_deref()).ok_or_else(|| {
            TenancyError::MissingDatabaseUrl {
                slug: org.slug.clone(),
            }
        })
    }
}

/// `org`'s `database_url` reference, else `template`'s; `None` without both.
pub(super) fn database_url_ref<'o>(
    org: &'o Org,
    template: Option<&str>,
) -> Option<std::borrow::Cow<'o, str>> {
    match org.database_url.as_deref() {
        Some(url) => Some(url.into()),
        None => template.map(|t| t.replace("{slug}", &org.slug).into()),
    }
}

/// A schema role's refused connect, typed. The pool set the role up, so a
/// refused password is a changed secret; other errors pass through.
#[cfg(feature = "postgres")]
pub(crate) fn role_refused(role: &TenantLogin, err: sqlx::Error) -> TenancyError {
    let fault = crate::sql::connect_diagnosis::classify("", &err);
    let secret_changed = || super::logins::LoginError::SecretMismatch {
        login: role.login().name().clone(),
    };
    match super::logins::refused_login(role, fault, secret_changed) {
        Some(refused) => refused.into(),
        None => err.into(),
    }
}

/// How long a pool logging in with a derived password lives while a
/// previous secret is set: a rotation reaches every pod within it.
fn rotation_ttl() -> std::time::Duration {
    super::resolver::org_change_settles_within()
}

impl<DB: Database> CachedPool<DB> {
    pub(super) fn new(pool: Arc<crate::sql::DbPool<DB>>, source: PoolSource, tick: u64) -> Self {
        Self {
            pool,
            source,
            last_used: AtomicU64::new(tick),
            expires: None,
        }
    }

    /// Rebuilt once `ttl` has passed.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(super) fn expiring(mut self, ttl: std::time::Duration) -> Self {
        self.expires = Some(std::time::Instant::now() + ttl);
        self
    }

    /// The cached pool for `slug`, only if it was built from `source`.
    pub(super) fn lookup<'a>(
        cache: &'a HashMap<String, Self>,
        slug: &str,
        source: &PoolSource,
    ) -> Option<&'a Self> {
        cache.get(slug).filter(|entry| {
            entry.source == *source && entry.expires.is_none_or(|t| std::time::Instant::now() < t)
        })
    }

    /// Mark as just used. Takes `&self` so a hit records itself under
    /// the read lock.
    pub(super) fn touch(&self, tick: u64) {
        self.last_used.store(tick, Ordering::Relaxed);
    }
}

/// One build at a time per slug and source, so a cold tenant hit by many
/// requests resolves its secret and connects once. Requests that wait get
/// that build's outcome, its error included, so they fail together.
pub(super) struct SingleFlight<T>(std::sync::Mutex<HashMap<FlightKey, Weak<Flight<T>>>>);

/// A request for a moved tenant must not join a build for its old source.
#[derive(Clone, PartialEq, Eq, Hash)]
struct FlightKey {
    slug: String,
    source: PoolSource,
}

/// `None` until the build finishes; a cancelled build leaves it `None`.
type Flight<T> = tokio::sync::Mutex<Option<Result<T, TenancyError>>>;

impl<T> Default for SingleFlight<T> {
    fn default() -> Self {
        Self(std::sync::Mutex::default())
    }
}

impl<T: Clone> SingleFlight<T> {
    /// Run `build` unless a flight for `slug` from `source` is under way;
    /// then share its outcome.
    pub(super) async fn run(
        &self,
        slug: &str,
        source: &PoolSource,
        build: impl std::future::Future<Output = Result<T, TenancyError>>,
    ) -> Result<T, TenancyError> {
        let key = FlightKey {
            slug: slug.to_owned(),
            source: source.clone(),
        };
        let flight = {
            let mut map = self.map();
            map.retain(|_, f| f.strong_count() > 0);
            if let Some(f) = map.get(&key).and_then(Weak::upgrade) {
                f
            } else {
                let f = Arc::new(tokio::sync::Mutex::new(None));
                map.insert(key.clone(), Arc::downgrade(&f));
                f
            }
        };
        let mut done = flight.lock().await;
        let copy = |o: &Result<T, TenancyError>| match o {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(shared_error(e)),
        };
        if let Some(outcome) = done.as_ref() {
            return copy(outcome);
        }
        let out = build.await;
        *done = Some(copy(&out));
        // Later arrivals start a fresh flight: a failure is not cached.
        let mut map = self.map();
        if map
            .get(&key)
            .is_some_and(|f| f.as_ptr() == Arc::as_ptr(&flight))
        {
            map.remove(&key);
        }
        out
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<FlightKey, Weak<Flight<T>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map().len()
    }
}

/// A copy of a failed build's error for another waiter. Text-only
/// variants copy as they are; the rest keep their message and kind.
fn shared_error(e: &TenancyError) -> TenancyError {
    use super::secrets::SecretsError;
    match e {
        TenancyError::Resolution(s) => TenancyError::Resolution(s.clone()),
        TenancyError::Validation(s) => TenancyError::Validation(s.clone()),
        TenancyError::SchemaModeUnsupported { slug } => {
            TenancyError::SchemaModeUnsupported { slug: slug.clone() }
        }
        TenancyError::MissingDatabaseUrl { slug } => {
            TenancyError::MissingDatabaseUrl { slug: slug.clone() }
        }
        TenancyError::BackendMismatch { slug, org, serving } => TenancyError::BackendMismatch {
            slug: slug.clone(),
            org: *org,
            serving: *serving,
        },
        TenancyError::BadOrgRow(row) => TenancyError::BadOrgRow(row.clone()),
        TenancyError::Busy => TenancyError::Busy,
        TenancyError::PoolBusy => TenancyError::PoolBusy,
        TenancyError::Secrets(SecretsError::NotFound(s)) => {
            TenancyError::Secrets(SecretsError::NotFound(s.clone()))
        }
        TenancyError::Secrets(SecretsError::Invalid(s)) => {
            TenancyError::Secrets(SecretsError::Invalid(s.clone()))
        }
        TenancyError::Secrets(SecretsError::Backend(b)) => {
            TenancyError::Secrets(SecretsError::Backend(b.to_string().into()))
        }
        TenancyError::Driver(sqlx::Error::PoolTimedOut) => {
            TenancyError::Driver(sqlx::Error::PoolTimedOut)
        }
        other => TenancyError::Driver(sqlx::Error::Io(std::io::Error::other(other.to_string()))),
    }
}

/// The default of [`TenantPoolsConfig::max_pool_builds_per_minute`].
const POOL_BUILDS_PER_MINUTE: u32 = 600;

/// Whose minute budget a pool build is taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildFor {
    Requests,
    /// Job workers and sweeps.
    Background,
}

/// Bounds cold database-mode pool builds: how many run at once and how
/// many start per minute, from [`TenantPoolsConfig`].
pub(crate) struct BuildGate {
    slots: tokio::sync::Semaphore,
    per_minute: Option<crate::middleware::rate_limit::RateLimitLayer>,
    /// The background work's own budget, only beside the default one: a
    /// limit someone chose stays the total.
    background: Option<crate::middleware::rate_limit::RateLimitLayer>,
    wait: std::time::Duration,
}

impl BuildGate {
    pub(crate) fn new(config: &TenantPoolsConfig) -> Self {
        let slots = match config.max_concurrent_pool_builds {
            0 => tokio::sync::Semaphore::MAX_PERMITS,
            n => n.min(tokio::sync::Semaphore::MAX_PERMITS),
        };
        let limit = config.max_pool_builds_per_minute;
        let budget = || {
            let minute = std::time::Duration::from_secs(60);
            crate::middleware::rate_limit::RateLimitLayer::global(limit, minute)
        };
        Self {
            slots: tokio::sync::Semaphore::new(slots),
            per_minute: (limit > 0).then(budget),
            background: (limit == POOL_BUILDS_PER_MINUTE).then(budget),
            wait: config.database_pool_acquire_timeout,
        }
    }

    /// A build slot, held for the build; [`TenancyError::PoolBusy`] when
    /// the minute's budget is spent or no slot frees up in time.
    pub(crate) async fn admit(
        &self,
        who: BuildFor,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, TenancyError> {
        let own = self
            .background
            .as_ref()
            .filter(|_| who == BuildFor::Background);
        if let Some(limit) = own.or(self.per_minute.as_ref()) {
            limit.take("").await.map_err(|_| TenancyError::PoolBusy)?;
        }
        match tokio::time::timeout(self.wait, self.slots.acquire()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(TenancyError::PoolBusy),
        }
    }
}

/// Drop least-recently-used entries until one more fits under `cap`,
/// returning the evicted slugs to log. Evicting only drops this map's
/// handle; sqlx pools are ref-counted, so a live holder keeps theirs.
pub(super) fn evict_to_fit<DB: Database>(
    cache: &mut HashMap<String, CachedPool<DB>>,
    cap: usize,
) -> Vec<String> {
    let mut evicted = Vec::new();
    // `cap == 0` would loop forever looking for room that cannot
    // exist; callers treat 0 as "do not cache".
    while cap > 0 && cache.len() >= cap {
        let Some(victim) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
            .map(|(slug, _)| slug.clone())
        else {
            break;
        };
        cache.remove(&victim);
        evicted.push(victim);
    }
    evicted
}

/// Connections a never-cached pool (background work, DDL) may open.
const BACKGROUND_MAX_CONNECTIONS: u32 = 2;

/// A tenant pool for background work: the cached one, or one of its own
/// that [`Self::close`] closes. Never inserted into a cache.
pub(crate) struct BackgroundPool {
    pool: crate::sql::Pool,
    own: bool,
}

impl BackgroundPool {
    fn cached(pool: crate::sql::Pool) -> Self {
        Self { pool, own: false }
    }

    fn own(pool: crate::sql::Pool) -> Self {
        Self { pool, own: true }
    }

    pub(crate) fn pool(&self) -> &crate::sql::Pool {
        &self.pool
    }

    /// Whether it is the cache's pool (else this call's own).
    #[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
    pub(crate) fn is_cached(&self) -> bool {
        !self.own
    }

    /// Close it when it is this call's own; a dropped sqlx pool closes lazily.
    pub(crate) async fn close(self) {
        if self.own {
            self.pool.close().await;
        }
    }
}

/// Held by the maintenance watcher: clears the flag when the task ends.
struct Watching<DB: TenantDb>(Weak<TenantPools<DB>>);

impl<DB: TenantDb> Drop for Watching<DB> {
    fn drop(&mut self) {
        if let Some(pools) = self.0.upgrade() {
            pools.watching_maintenance.store(false, Ordering::Release);
        }
    }
}

/// What a schema pool build does with a tenant role that may not use its
/// schema: set it up (request paths), or refuse (background work, which
/// never writes to the registry).
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnUnready {
    Ensure,
    Refuse,
}

/// How long [`TenantPools::close_tenant`] waits for connections in use: a
/// long query must not stall a decommission.
pub const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Lazy connection registry for multi-tenant rustango, built once at boot
/// from the registry pool. `DB` is the tenants' backend; the registry may be
/// on another ([`Self::with_registry`]). Database-mode methods work on every
/// backend; schema mode needs Postgres for both and is refused elsewhere.
pub struct TenantPools<DB: TenantDb> {
    /// On any backend: a SQLite or MySQL fleet may keep a Postgres registry.
    registry: crate::sql::Pool,
    config: TenantPoolsConfig,
    /// URL for a database tenant with no `database_url`, `{slug}` replaced.
    url_template: Option<String>,
    secrets: TenantSecrets,
    /// Source of `CachedPool::last_used` stamps, shared by both caches
    /// so their orderings never collide.
    lru_tick: AtomicU64,
    /// Near-cap warning latches, one per capped cache, so one cache's
    /// level never re-arms or silences another's warning.
    database_near_cap: NearCapLatch,
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    schema_near_cap: NearCapLatch,
    cache: RwLock<HashMap<String, CachedPool<DB>>>,
    /// Schema-mode scoped pools, keyed by `slug`. Separate
    /// from `cache` so the two capacity budgets can't cannibalise
    /// each other. Generic over `DB` rather than `PgPool`-typed so
    /// this file still builds under `--no-default-features --features
    /// sqlite,tenancy`; only the Postgres impl ever populates it.
    scoped_cache: RwLock<HashMap<String, CachedPool<DB>>>,
    /// Schema-mode pools [`TenantPools::acquire`] takes held connections
    /// from: per tenant, so a busy one never takes the registry's.
    held_cache: RwLock<HashMap<String, CachedPool<DB>>>,
    /// Database-mode pools [`TenantPools::acquire`] takes held connections
    /// from, apart from `cache`'s: one shared pool deadlocked at its max.
    held_database_cache: RwLock<HashMap<String, CachedPool<DB>>>,
    /// Single-flight for `cache` and `scoped_cache` misses.
    building: SingleFlight<Arc<crate::sql::DbPool<DB>>>,
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    building_held_database: SingleFlight<Arc<crate::sql::DbPool<DB>>>,
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    building_scoped: SingleFlight<crate::sql::DbPool<DB>>,
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    building_held: SingleFlight<crate::sql::DbPool<DB>>,
    /// Built from `config` on first use, so `.config(…)` still applies.
    gate: std::sync::OnceLock<BuildGate>,
    /// Derives tenant login names and passwords; its secrets load on first use.
    secrets_for_logins: Arc<LoginSecrets>,
    /// The registry's `current_database()`, part of each tenant role's name.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    database_name: Arc<tokio::sync::OnceCell<String>>,
    /// Tenants whose migrations failed: they answer 503 until a run fixes
    /// them (8.3 `require_head`), with the registry cache run id they were
    /// parked at. Per pools, never process-global.
    maintenance: std::sync::RwLock<std::collections::BTreeMap<String, Parked>>,
    /// Ticks when the maintenance set changes, so tenant workers stop at once.
    maintenance_changed: tokio::sync::watch::Sender<()>,
    /// The registry cache table was there at the last read of it.
    maintenance_table_seen: std::sync::atomic::AtomicBool,
    /// The watcher runs; else [`Self::background_pool`] keeps the set fresh.
    watching_maintenance: std::sync::atomic::AtomicBool,
    /// When a background pool last read the set, with no watcher running.
    maintenance_read: std::sync::Mutex<Option<std::time::Instant>>,
    /// Run on each tenant after its migrations.
    migrated_hooks: super::MigratedHooks,
    /// The app's provisioning hooks and database-name rule.
    provision_hooks: super::provision_hooks::ProvisionHooks,
}

/// A tenant in maintenance: the cache run id it was parked at, and when its
/// cache row was last read (each tenant on its own timer).
#[derive(Debug, Default)]
struct Parked {
    run: Option<String>,
    checked: Option<std::time::Instant>,
}

/// How often a parked tenant's registry cache row is read again.
const MAINTENANCE_RECHECK: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(100)
} else {
    std::time::Duration::from_secs(5)
};

/// Warns once a cache passes 80% of its cap, so the operator hears
/// about it while it is still headroom and not an incident.
///
/// Warns **once per crossing**, not once per insert: a cache at its cap
/// inserts on every miss. Latches on the way up, resets below
/// the threshold. One per cache, so caches cannot reset each other.
struct NearCapLatch {
    mode: &'static str,
    warned: std::sync::atomic::AtomicBool,
}

impl NearCapLatch {
    const fn new(mode: &'static str) -> Self {
        Self {
            mode,
            warned: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn warn(&self, len: usize, cap: usize) {
        if self.claim(len, cap) {
            tracing::warn!(
                target: "rustango::tenancy::pools",
                mode = self.mode,
                cached = len,
                cap,
                "tenant pool cache is near its cap; past it, the least \
                 recently used tenant is evicted and reconnects on its \
                 next request",
            );
        }
    }

    /// `true` exactly once per crossing into the near-cap band.
    /// Separate from the logging so a test can count the decisions.
    fn claim(&self, len: usize, cap: usize) -> bool {
        if cap == 0 {
            return false;
        }
        if len * 5 >= cap * 4 {
            // `swap` is the whole point: only the transition claims it.
            !self.warned.swap(true, Ordering::Relaxed)
        } else {
            self.warned.store(false, Ordering::Relaxed);
            false
        }
    }
}

/// Which of a tenant's two pools. Two, so a request holding a
/// connection can still query through `t.pool()` at its max size.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolUse {
    /// [`TenantPools::scoped_pool`]'s.
    Queries,
    /// [`TenantPools::acquire`]'s.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Held,
}

impl<DB: TenantDb> TenantPools<DB> {
    /// Construct with [`ChainSecretsResolver::standard`]: `env://`, sealed
    /// `enc:` and literal URLs all resolve. Every built-in surface (builder,
    /// manage CLI, console) gets its pools here.
    #[must_use]
    pub fn new(registry: crate::sql::DbPool<DB>) -> Self {
        Self::with_secrets(registry, ChainSecretsResolver::standard())
    }

    /// Construct with a user-supplied [`SecretsResolver`]. Use
    /// [`super::EnvSecretsResolver`] / [`super::ChainSecretsResolver`]
    /// for env-var lookup, or implement the trait yourself for vault
    /// integration.
    #[must_use]
    pub fn with_secrets<R: SecretsResolver>(registry: crate::sql::DbPool<DB>, secrets: R) -> Self {
        Self::with_registry(DB::into_pool(registry)).secrets_resolver(secrets)
    }

    /// Tenants on `DB` with the registry on any backend, such as SQLite
    /// tenants listed in a Postgres registry. Secrets resolve as in [`Self::new`].
    #[must_use]
    pub fn with_registry(registry: impl Into<crate::sql::Pool>) -> Self {
        Self::from_registry(
            registry.into(),
            TenantSecrets::new(ChainSecretsResolver::standard()),
        )
    }

    /// Resolve `database_url` references with `secrets` instead.
    #[must_use]
    pub fn secrets_resolver<R: SecretsResolver>(mut self, secrets: R) -> Self {
        self.secrets = TenantSecrets::new(secrets);
        self
    }

    fn from_registry(registry: crate::sql::Pool, secrets: TenantSecrets) -> Self {
        registry.tag(crate::sql::PoolRole::Registry);
        crate::sql::schema_alias::note_registry(&registry);
        Self {
            registry,
            config: TenantPoolsConfig::default(),
            url_template: None,
            secrets,
            lru_tick: AtomicU64::new(0),
            database_near_cap: NearCapLatch::new("database"),
            schema_near_cap: NearCapLatch::new("schema"),
            cache: RwLock::new(HashMap::new()),
            scoped_cache: RwLock::new(HashMap::new()),
            held_cache: RwLock::new(HashMap::new()),
            held_database_cache: RwLock::new(HashMap::new()),
            building: SingleFlight::default(),
            building_held_database: SingleFlight::default(),
            building_scoped: SingleFlight::default(),
            building_held: SingleFlight::default(),
            gate: std::sync::OnceLock::new(),
            secrets_for_logins: Arc::new(LoginSecrets::new(None)),
            database_name: Arc::default(),
            maintenance: std::sync::RwLock::default(),
            maintenance_changed: tokio::sync::watch::Sender::new(()),
            maintenance_table_seen: std::sync::atomic::AtomicBool::new(false),
            watching_maintenance: std::sync::atomic::AtomicBool::new(false),
            maintenance_read: std::sync::Mutex::new(None),
            migrated_hooks: super::MigratedHooks::default(),
            provision_hooks: super::provision_hooks::ProvisionHooks::default(),
        }
    }

    /// Put exactly `slugs` in maintenance, each with the registry cache run
    /// id it was parked at: their requests answer 503 until a later run,
    /// from any process, records them applied.
    pub(crate) fn set_maintenance(
        &self,
        slugs: impl IntoIterator<Item = (String, Option<String>)>,
    ) {
        let mut set = self
            .maintenance
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *set = slugs
            .into_iter()
            .map(|(slug, run)| (slug, Parked { run, checked: None }))
            .collect();
        drop(set);
        self.maintenance_changed.send_replace(());
    }

    /// Ticks each time the maintenance set may have changed.
    #[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
    pub(crate) fn maintenance_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.maintenance_changed.subscribe()
    }

    /// Tenants in maintenance after a failed migration, for the console banner.
    #[must_use]
    pub fn tenants_in_maintenance(&self) -> Vec<String> {
        self.maintenance
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Next LRU stamp. Relaxed is enough: the value only has to be
    /// unique and increasing, and every reader of it already holds the
    /// cache lock.
    fn next_tick(&self) -> u64 {
        self.lru_tick.fetch_add(1, Ordering::Relaxed)
    }

    /// Replace the config. Returns `self` for builder ergonomics.
    #[must_use]
    pub fn config(mut self, config: TenantPoolsConfig) -> Self {
        self.config = config;
        self.gate = std::sync::OnceLock::new();
        self
    }

    /// The URL of a database tenant whose `database_url` is empty, with
    /// `{slug}` replaced by its slug, such as
    /// `"sqlite:./tenants/{slug}.db?mode=rwc"` for a file per tenant. Unset,
    /// such a tenant is refused.
    #[must_use]
    pub fn url_template(mut self, template: impl Into<String>) -> Self {
        self.url_template = Some(template.into());
        self
    }

    /// Read access to the current config. Used by `Server::Builder`
    /// to decide whether to call [`Self::prewarm_database_tenants`]
    /// on boot.
    #[must_use]
    pub fn pool_config(&self) -> &TenantPoolsConfig {
        &self.config
    }

    /// The registry pool, on whichever backend it is; [`Self::registry_pool`]
    /// is an owned clone.
    #[must_use]
    pub fn registry(&self) -> &crate::sql::Pool {
        &self.registry
    }

    /// How this fleet's tenant URLs resolve.
    pub(crate) fn tenant_urls(&self) -> TenantUrls {
        TenantUrls {
            registry: self.registry.clone(),
            template: self.url_template.clone(),
            secrets: self.secrets.clone(),
            logins: Arc::clone(&self.secrets_for_logins),
        }
    }

    /// Whether a tenant with no `database_url` gets one from a template.
    pub(crate) fn template(&self) -> Option<&str> {
        self.url_template.as_deref()
    }

    pub(crate) fn has_url_template(&self) -> bool {
        self.url_template.is_some()
    }

    /// How `database_url` references are opened and stored.
    pub(crate) fn secrets(&self) -> &TenantSecrets {
        &self.secrets
    }

    /// Derive tenant login passwords with `deriver` instead of reading
    /// `RUSTANGO_TENANT_ROLE_SECRET`, as from a secret manager.
    #[must_use]
    pub fn login_secrets(self, deriver: super::logins::LoginDeriver) -> Self {
        Self {
            secrets_for_logins: Arc::new(LoginSecrets::new(Some(deriver))),
            ..self
        }
    }

    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    fn deriver(&self) -> Result<&super::logins::LoginDeriver, TenancyError> {
        Ok(self.login_deriver()?)
    }

    /// The deriver, its secrets read here on first use.
    pub(crate) fn login_deriver(
        &self,
    ) -> Result<&super::logins::LoginDeriver, super::logins::LoginError> {
        self.secrets_for_logins.deriver()
    }

    /// Refuse to store a password URL that cannot be sealed.
    #[must_use]
    pub fn require_sealed_secrets(mut self) -> Self {
        self.secrets = self.secrets.require_sealed();
        self
    }

    /// Run `hook` on each tenant after its migrations succeed, as with
    /// starting rows: schema and database tenants, engine v1 and v2, a fleet
    /// run, a single tenant and a tenant being provisioned. Several hooks run
    /// in the order added.
    ///
    /// Write it so that running it again changes nothing. It runs once per
    /// tenant in every run that finishes, also when no migration was pending,
    /// and again after a failure. It does not run for a tenant whose
    /// migrations failed, after `--phase expand`, or after a rollback.
    ///
    /// A hook that returns an error or panics fails that tenant
    /// ([`TenancyError::MigratedHook`]) as a failed migration does; its
    /// migrations stay applied and the other tenants go on. Keep it short:
    /// the run waits for it, and starting a migration inside it would wait
    /// for itself.
    #[must_use]
    pub fn on_tenant_migrated<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(super::TenantMigrated) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>
            + Send
            + 'static,
    {
        self.migrated_hooks.push(hook);
        self
    }

    /// [`Self::on_tenant_migrated`] for hooks the caller collected.
    pub(crate) fn with_migrated_hooks(mut self, hooks: &super::MigratedHooks) -> Self {
        self.migrated_hooks.extend(hooks);
        self
    }

    pub(crate) fn migrated_hooks(&self) -> &super::MigratedHooks {
        &self.migrated_hooks
    }

    /// Run `hook` on each new tenant after its migrations and first admin,
    /// before it goes live: the app's own setup, such as another service's
    /// records, a queue, or a database of its own
    /// ([`ProvisionContext::create_database`](super::ProvisionContext::create_database)).
    /// Several hooks run in the order added.
    ///
    /// Each step it wraps in [`ProvisionContext::step`](super::ProvisionContext::step)
    /// shows in the run's log as it happens. A hook that fails or panics
    /// fails the run: what it registered with
    /// [`ProvisionContext::on_rollback`](super::ProvisionContext::on_rollback)
    /// is undone, then the run rolls back as for any failed step.
    ///
    /// Write it so that running it again changes nothing. It runs again
    /// when a failed run is resumed and when an operator chooses "Rerun
    /// setup"; [`ProvisionContext::is_rerun`](super::ProvisionContext::is_rerun)
    /// says which. Keep it short: the run waits for it. Long work is
    /// queued here and finished elsewhere.
    #[must_use]
    pub fn on_tenant_provisioned<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(super::ProvisionContext) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), super::provision_hooks::HookError>>
            + Send
            + 'static,
    {
        self.provision_hooks.push_provisioned(hook);
        self
    }

    /// Run `hook` when a tenant is purged, after it stops serving and
    /// before its storage is dropped: delete what
    /// [`Self::on_tenant_provisioned`] made outside rustango. Databases made
    /// with `create_database` are dropped by the purge itself. A failure
    /// stops the purge with the tenant inactive; a retry runs it again.
    #[must_use]
    pub fn on_tenant_purged<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(super::TenantPurged) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), super::provision_hooks::HookError>>
            + Send
            + 'static,
    {
        self.provision_hooks.push_purged(hook);
        self
    }

    /// Make a new tenant's first admin with `hook`, in the app's own user
    /// table, instead of a `rustango_users` superuser. The hook returns the
    /// set-password link to hand over, mailed or shown once as rustango's
    /// own is; with no link the app hands over itself. A second call
    /// replaces the first.
    #[must_use]
    pub fn on_first_admin<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(super::FirstAdminRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<super::AppAdmin, super::provision_hooks::HookError>>
            + Send
            + 'static,
    {
        self.provision_hooks.set_first_admin(hook);
        self
    }

    /// Lines for a tenant's status panel on the operator console and in
    /// the admin, such as the state of a service the setup started. Shown
    /// as text. A second call replaces the first.
    #[must_use]
    pub fn tenant_status<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(super::StatusRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<
                Output = Result<Vec<super::StatusLine>, super::provision_hooks::HookError>,
            > + Send
            + 'static,
    {
        self.provision_hooks.set_status(hook);
        self
    }

    /// Name the database a saved server creates for a new tenant with
    /// `name`, over `[tenancy.provision] database_name`. It is called again
    /// when the name is taken, up to five times.
    #[must_use]
    pub fn tenant_database_name<F>(mut self, name: F) -> Self
    where
        F: Fn(&super::provision::ProvisionRequest) -> String + Send + Sync + 'static,
    {
        self.provision_hooks
            .set_database_name(super::provision_hooks::NameRule::Code(Arc::new(name)));
        self
    }

    /// [`Self::tenant_database_name`] from a template such as `app_{random:12}_web`.
    #[must_use]
    pub fn tenant_database_name_template(mut self, template: super::DatabaseNameTemplate) -> Self {
        self.provision_hooks
            .set_database_name(super::provision_hooks::NameRule::Template(template));
        self
    }

    /// The provisioning hooks the caller collected.
    pub(crate) fn with_provision_hooks(
        mut self,
        hooks: &super::provision_hooks::ProvisionHooks,
    ) -> Self {
        self.provision_hooks.extend(hooks);
        self
    }

    pub(crate) fn provision_hooks(&self) -> &super::provision_hooks::ProvisionHooks {
        &self.provision_hooks
    }

    /// Same registry, config and secrets resolver; empty caches.
    pub(crate) fn fresh(&self) -> Self {
        self.on_registry(self.registry.clone())
    }

    /// [`Self::fresh`] on another registry pool: the migrator's
    /// (`[migrate] database_url`), so schema-mode tenants derive from it.
    pub(crate) fn on_registry(&self, registry: crate::sql::Pool) -> Self {
        let mut pools =
            Self::from_registry(registry, self.secrets.clone()).config(self.config.clone());
        pools.url_template = self.url_template.clone();
        pools.secrets_for_logins = Arc::clone(&self.secrets_for_logins);
        pools.database_name = Arc::clone(&self.database_name);
        pools.migrated_hooks = self.migrated_hooks.clone();
        pools.provision_hooks = self.provision_hooks.clone();
        pools
    }
}

/// A registry table that `search_path` resolves to the schema named after
/// the current role while a same-named table sits in a later schema: that
/// schema shadows the registry. Returns `(schema, table)`.
#[cfg(feature = "postgres")]
pub(crate) async fn registry_shadow(pg: &PgPool) -> Result<Option<(String, String)>, sqlx::Error> {
    let tables: Vec<String> = inventory::iter::<crate::core::ModelEntry>
        .into_iter()
        .map(|e| e.schema)
        .filter(|s| s.scope == crate::core::ModelScope::Registry && s.managed && !s.is_view)
        .map(|s| s.table.to_owned())
        .collect();
    sqlx::query_as(
        "SELECT n.nspname::text, c.relname::text \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_user AND c.relname = ANY($1) \
           AND array_position(current_schemas(false), n.nspname) IS NOT NULL \
           AND EXISTS (SELECT 1 FROM pg_catalog.pg_class c2 \
                       JOIN pg_catalog.pg_namespace n2 ON n2.oid = c2.relnamespace \
                       WHERE c2.relname = c.relname AND n2.nspname <> n.nspname \
                         AND array_position(current_schemas(false), n2.nspname) \
                             > array_position(current_schemas(false), n.nspname)) \
         LIMIT 1",
    )
    .bind(tables)
    .fetch_optional(pg)
    .await
}

/// Checks every boot path runs: the schema-alias rule does not match the
/// registry's name ([`check_registry`](crate::sql::schema_alias::check_registry)),
/// and on a Postgres registry no schema shadows it ([`registry_shadow`]), and
/// with schema tenants and [`TenantPoolsConfig::schema_tenant_roles`] on, the
/// registry login can create their roles, the role secret loads, scoped pools
/// are cached, and no role can create objects (PUBLIC's TEMP and schema
/// CREATE are revoked where it may).
pub(crate) async fn boot_checks<DB: TenantDb>(pools: &TenantPools<DB>) -> Result<(), TenancyError> {
    run_boot_checks(pools, Hardening::Apply).await
}

/// [`boot_checks`] without the REVOKEs: for `run-workers`, which never writes the registry.
#[cfg(feature = "manage")]
pub(crate) async fn boot_checks_read_only<DB: TenantDb>(
    pools: &TenantPools<DB>,
) -> Result<(), TenancyError> {
    run_boot_checks(pools, Hardening::Skip).await
}

/// Whether the boot checks may REVOKE on the registry.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(all(feature = "manage", feature = "postgres")), allow(dead_code))]
enum Hardening {
    Apply,
    Skip,
}

async fn run_boot_checks<DB: TenantDb>(
    pools: &TenantPools<DB>,
    hardening: Hardening,
) -> Result<(), TenancyError> {
    crate::sql::schema_alias::check_registry(&pools.registry_pool())?;
    #[cfg(feature = "postgres")]
    pg_boot_checks(pools, hardening).await?;
    #[cfg(not(feature = "postgres"))]
    let _ = hardening;
    Ok(())
}

#[cfg(feature = "postgres")]
async fn pg_boot_checks<DB: TenantDb>(
    pools: &TenantPools<DB>,
    hardening: Hardening,
) -> Result<(), TenancyError> {
    let Some(pg) = (pools as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
    else {
        return Ok(());
    };
    // Postgres tenants on another registry backend have no schema mode to check.
    let Some(registry) = pg.registry.as_postgres() else {
        return Ok(());
    };
    if let Some((schema, table)) = registry_shadow(registry).await? {
        return Err(TenancyError::Validation(format!(
            "schema `{schema}` is named after the database role and holds `{table}`, so \
             search_path reads it instead of the copy later in the path; rename or drop one \
             of them, or set search_path on the registry URL"
        )));
    }
    let schema_tenants = any_org(registry, Some(StorageMode::Schema)).await?;
    // A fresh registry may get schema tenants without a restart: warn there too.
    if schema_tenants || !any_org(registry, None).await? {
        warn_over_connection_budget(pg, registry).await;
    }
    if !schema_tenants {
        return Ok(());
    }
    if pg.config.schema_tenant_roles {
        check_can_create_roles(registry).await?;
        pg.deriver()?;
        if pg.config.max_cached_scoped_pools == 0 {
            return Err(TenancyError::Validation(
                "max_cached_scoped_pools = 0 with schema_tenant_roles opens a new login per \
                 request; set a cap, or turn off TenantPoolsConfig::schema_tenant_roles"
                    .into(),
            ));
        }
        if hardening == Hardening::Apply {
            let admin = LoginAdmin::over("registry", &pg.registry).await?;
            let hardened = admin.harden_public().await;
            admin.close().await;
            hardened?;
        }
    }
    Ok(())
}

/// Refuse a registry login that cannot create the tenant roles.
#[cfg(feature = "postgres")]
pub(crate) async fn check_can_create_roles(registry: &PgPool) -> Result<(), TenancyError> {
    use crate::sql::Dialect as _;
    let sql = crate::sql::Postgres
        .login_privileges_sql()
        .expect("Postgres reads login privileges");
    let (superuser, _createdb, createrole): (bool, bool, bool) =
        sqlx::query_as(sql).fetch_one(registry).await?;
    if superuser || createrole {
        return Ok(());
    }
    Err(TenancyError::Validation(
        "schema tenants log in as their own roles, and the registry login cannot create \
         them: run `ALTER ROLE <registry login> CREATEROLE`, or turn off \
         TenantPoolsConfig::schema_tenant_roles"
            .into(),
    ))
}

/// Warn when the schema pools and the registry pool can open more
/// connections than the registry server allows.
#[cfg(feature = "postgres")]
async fn warn_over_connection_budget(pg: &TenantPools<sqlx::Postgres>, registry: &PgPool) {
    // PG-only server settings; schema mode is Postgres-only. Reserved slots
    // are not for this login (`reserved_connections` is PG 16+, NULL before).
    let server: Result<i32, _> = sqlx::query_scalar(
        "SELECT current_setting('max_connections')::int \
         - current_setting('superuser_reserved_connections')::int \
         - COALESCE(current_setting('reserved_connections', true)::int, 0)",
    )
    .fetch_one(registry)
    .await;
    let Ok(server) = server else { return };
    let registry = registry.options().get_max_connections();
    if let Some(msg) = over_budget(&pg.config, registry, server) {
        tracing::warn!(target: "rustango::tenancy::pools", "{msg}");
    }
}

/// The boot warning when `config`'s schema pools plus the `registry` pool
/// can exceed the `server` connections left after reserved slots, else `None`.
#[cfg(feature = "postgres")]
fn over_budget(config: &TenantPoolsConfig, registry: u32, server: i32) -> Option<String> {
    let need = config.scoped_connection_budget() + u64::from(registry);
    if need <= u64::try_from(server).unwrap_or(0) {
        return None;
    }
    Some(format!(
        "schema-mode pools can open {need} connections (max_cached_scoped_pools {} x \
         (scoped_pool_max_connections {} + scoped_held_pool_max_connections {}) + registry \
         pool {registry}) but the server leaves {server} after reserved slots; lower \
         them under [tenancy] or on TenantPoolsConfig, raise max_connections, or put a \
         pooler in front; \
         tenant job workers and sweeps add up to 2 connections per tenant they visit",
        config.max_cached_scoped_pools,
        config.scoped_pool_max_connections,
        config.scoped_held_pool_max_connections,
    ))
}

/// Drop `schema`'s login role on a Postgres registry; elsewhere there is none.
#[cfg(feature = "postgres")]
pub(crate) async fn drop_schema_role<DB: TenantDb>(
    pools: &TenantPools<DB>,
    schema: &str,
) -> Result<(), TenancyError> {
    match (pools as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>() {
        Some(pg) => pg.drop_tenant_role(schema).await,
        None => Ok(()),
    }
}

/// Any org (stored in `mode`, when given); `false` before the registry is migrated.
#[cfg(feature = "postgres")]
async fn any_org(registry: &PgPool, mode: Option<StorageMode>) -> Result<bool, TenancyError> {
    use crate::core::Column as _;
    let mut orgs = Org::objects();
    if let Some(mode) = mode {
        orgs = orgs.where_(Org::storage_mode.eq(mode));
    }
    // Ids only: one unreadable row must not hide that orgs exist.
    let found = orgs
        .limit(1)
        .values_list_flat("id")
        .fetch_on::<i64>(registry)
        .await;
    match found {
        Ok(rows) => Ok(!rows.is_empty()),
        Err(crate::sql::ExecError::Driver(sqlx::Error::Database(d)))
            if d.code().as_deref() == Some("42P01") =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

impl<DB: TenantDb> TenantPools<DB> {
    /// The registry pool for the ORM, backend-erased. Cheap: a reference bump.
    #[must_use]
    pub fn registry_pool(&self) -> crate::sql::Pool {
        self.registry.clone()
    }

    /// Match maintenance to the registry cache, whichever process ran the
    /// fleet: a tenant a run left failed, stopped or rolled back is parked
    /// at its run id; one a later run applied is freed.
    ///
    /// # Errors
    /// Reading the registry cache.
    pub(crate) async fn sync_maintenance(&self) -> Result<(), crate::migrate::MigrateError> {
        let rows = crate::migrate::v2::ledger::cache_runs(
            &self.registry_pool(),
            &self.maintenance_table_seen,
        )
        .await?;
        let mut set = self
            .maintenance
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = false;
        for (slug, state, run) in rows {
            match state.as_str() {
                "applied" => {
                    if set.get(&slug).is_some_and(|p| p.run != run) {
                        set.remove(&slug);
                        changed = true;
                    }
                }
                // Mid-run: the run decides.
                "running" => {}
                _ => {
                    if !set.contains_key(&slug) {
                        set.insert(slug, Parked { run, checked: None });
                        changed = true;
                    }
                }
            }
        }
        drop(set);
        if changed {
            self.maintenance_changed.send_replace(());
        }
        Ok(())
    }

    /// [`Self::sync_maintenance`] every few seconds while the pools live,
    /// so a tenant a CLI run leaves behind answers 503 here too.
    /// Idempotent: one watcher per pools.
    pub(crate) fn watch_maintenance(self: &Arc<Self>)
    where
        DB: 'static,
    {
        if self.watching_maintenance.swap(true, Ordering::AcqRel) {
            return;
        }
        // Weak: the watcher never keeps the pools (and their connections) open.
        let pools = Arc::downgrade(self);
        crate::serve_core::spawn_on_main(async move {
            // A watcher that dies (a panic, its runtime gone) hands the gate back.
            let _watching = Watching(pools.clone());
            let mut tick = tokio::time::interval(MAINTENANCE_RECHECK);
            // After a registry outage, one read, not one per missed tick.
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(pools) = pools.upgrade() else { return };
                if let Err(e) = pools.sync_maintenance().await {
                    tracing::warn!(
                        target: "rustango::tenancy",
                        error = %e,
                        "reading tenant migration states failed; maintenance unchanged"
                    );
                }
            }
        });
    }

    /// Refuse a request pool for a tenant in maintenance. At most every few
    /// seconds the registry cache is read for it: a newer applied run frees it.
    pub(crate) async fn refuse_maintenance(&self, slug: &str) -> Result<(), TenancyError> {
        // Hot path: a tenant not parked takes only the read lock.
        if !self
            .maintenance
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(slug)
        {
            return Ok(());
        }
        // Its own timer: a busy parked tenant never takes another's recheck.
        let (parked, due) = {
            let mut set = self
                .maintenance
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(p) = set.get_mut(slug) else {
                return Ok(());
            };
            let due = p.checked.is_none_or(|t| t.elapsed() >= MAINTENANCE_RECHECK);
            if due {
                p.checked = Some(std::time::Instant::now());
            }
            (p.run.clone(), due)
        };
        if due {
            let row = crate::migrate::v2::ledger::cache_one(&self.registry_pool(), slug)
                .await
                .ok()
                .flatten();
            if let Some((state, run)) = row {
                if state == "applied" && run != parked {
                    self.maintenance
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(slug);
                    self.maintenance_changed.send_replace(());
                    return Ok(());
                }
            }
        }
        Err(TenancyError::Maintenance {
            slug: slug.to_owned(),
        })
    }
}

// ============================================================ generic methods (any backend)

impl<DB: TenantDb> TenantPools<DB> {
    /// Create `org`'s SQLite file when it is missing: for a migration run, as
    /// nothing else creates one. Any other tenant is left as it is.
    ///
    /// # Errors
    /// [`TenancyError::DatabaseMissing`] when the org was purged since it was read.
    pub(crate) async fn create_sqlite_file(&self, org: &Org) -> Result<(), TenancyError> {
        #[cfg(feature = "sqlite")]
        if org.backend_kind == BackendKind::Sqlite && org.storage_mode == StorageMode::Database {
            if let super::logins::PoolLogin::File(url) = self.pool_login(org).await? {
                use sqlx::{ConnectOptions as _, Connection as _};
                if !sqlite_file_missing(&url) {
                    return Ok(());
                }
                if !self.still_registered(org).await? {
                    return Err(TenancyError::DatabaseMissing {
                        slug: org.slug.clone(),
                    });
                }
                let options: sqlx::sqlite::SqliteConnectOptions =
                    ensure_sqlite_creates(&url).parse()?;
                options.connect().await?.close().await?;
            }
        }
        let _ = org;
        Ok(())
    }

    /// Whether the registry still holds `org` as it was read. A purge
    /// deactivates the row, deletes the file, then deletes the row. An org
    /// never saved has no row to lose.
    #[cfg(feature = "sqlite")]
    async fn still_registered(&self, org: &Org) -> Result<bool, TenancyError> {
        use crate::core::Column as _;
        use crate::sql::ExistsPool as _;
        let Some(id) = org.id.get().copied() else {
            return Ok(true);
        };
        Org::objects()
            .where_(Org::id.eq(id))
            .where_(Org::slug.eq(org.slug.clone()))
            .where_(Org::active.eq(org.active))
            .exists(&self.registry_pool())
            .await
            .map_err(|e| TenancyError::Migrate(crate::migrate::MigrateError::from(e)))
    }

    /// Database-mode pool for `org`, maintenance not checked: for operator
    /// paths. Errors on schema-mode orgs and on another backend's tenant.
    pub(crate) async fn database_pool_for_org(
        &self,
        org: &Org,
    ) -> Result<Arc<crate::sql::DbPool<DB>>, TenancyError> {
        let mode = org.storage_mode;
        match mode {
            StorageMode::Schema => Err(TenancyError::SchemaModeUnsupported {
                slug: org.slug.clone(),
            }),
            StorageMode::Database => self.pool_for_database_mode(org).await,
        }
    }

    /// A connection held for the caller. On Postgres it comes from the
    /// tenant's own held pool, apart from [`Self::scoped_pool`]'s, so one
    /// busy tenant blocks neither the others nor its own queries; a schema
    /// tenant's has its `search_path`, restored on release. Off Postgres
    /// it is the queries' pool, as the extractor's.
    ///
    /// # Errors
    /// [`TenancyError::Maintenance`] for a tenant whose migrations failed,
    /// else as [`Self::scoped_pool`].
    pub async fn acquire(&self, org: &Org) -> Result<TenantConn<DB>, TenancyError> {
        self.refuse_maintenance(&org.slug).await?;
        #[cfg(feature = "postgres")]
        if let Some(pg) = (self as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
        {
            let conn: Box<dyn std::any::Any> = Box::new(pg.pg_acquire(org).await?);
            return Ok(*conn
                .downcast::<TenantConn<DB>>()
                .expect("TenantPools<Postgres> holds TenantConn<Postgres>"));
        }
        let pool = self.database_pool_for_org(org).await?;
        let id = crate::sql::PoolId::of(&DB::into_pool((*pool).clone()));
        Ok(TenantConn::database(pool.acquire().await?, id))
    }

    /// Drop a tenant's cached pools. Useful when the operator updates
    /// `Org.database_url` (vault rotation, migration to new server)
    /// and wants the next acquire to rebuild from the new URL.
    ///
    /// Evicts both the database-mode pool and the schema-mode scoped
    /// pool. The scoped pool bakes `search_path` into its
    /// connect options, so a tenant whose `schema_name` changed would
    /// otherwise keep being served a pool pointing at the old schema —
    /// a cross-tenant read.
    pub async fn invalidate(&self, slug: &str) {
        drop(self.take_cached(slug).await);
    }

    /// [`Self::invalidate`], then close those pools, waiting up to
    /// 5 s for connections in use: before a tenant's database is
    /// removed, as Windows refuses to delete a file that is still open.
    /// `false` when one was still in use; it closes once returned.
    pub async fn close_tenant(&self, slug: &str) -> bool {
        let mut all = true;
        for pool in self.take_cached(slug).await {
            if tokio::time::timeout(CLOSE_WAIT, pool.close())
                .await
                .is_err()
            {
                all = false;
                tracing::warn!(
                    target: "rustango::tenancy::pools",
                    slug,
                    "a tenant connection was still in use after {}s; going on without it",
                    CLOSE_WAIT.as_secs()
                );
            }
        }
        all
    }

    /// Remove `slug`'s pools from every cache, handing them back.
    async fn take_cached(&self, slug: &str) -> Vec<Arc<crate::sql::DbPool<DB>>> {
        let caches = [
            &self.cache,
            &self.scoped_cache,
            &self.held_cache,
            &self.held_database_cache,
        ];
        let mut out = Vec::new();
        for cache in caches {
            if let Some(entry) = cache.write().await.remove(slug) {
                out.push(entry.pool);
            }
        }
        out
    }
}

/// Backend-erasing handle for tenant-pool invalidation.
/// Used by the operator console (and any other surface that needs
/// to evict a tenant pool after a configuration change) to avoid
/// being generic over `DB`. Implemented by every `TenantPools<DB>`.
///
/// Sealed: only `TenantPools` implements it, so it can grow without a break.
pub trait TenantPoolInvalidator: Send + Sync + super::__sealed::Sealed {
    /// Drop the cached pool for the given tenant slug. Idempotent.
    fn invalidate<'a>(
        &'a self,
        slug: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    /// The tenant's literal connection URL, secret references resolved and
    /// a derived login's password filled in.
    ///
    /// Resolved here rather than handed to a caller's form: the URL
    /// carries a password, and the console must be able to act on it
    /// without it ever reaching a browser.
    fn resolved_database_url<'a>(
        &'a self,
        org: &'a crate::core::tenant::Org,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<String, super::error::TenancyError>>
                + Send
                + 'a,
        >,
    >;

    /// Tenants whose migrations failed at boot, for the console banner.
    fn tenants_in_maintenance(&self) -> Vec<String> {
        Vec::new()
    }

    /// Probe `org`'s database as its own login, as the console's test
    /// button does: the outer error is the URL's, the inner the probe's.
    #[doc(hidden)]
    fn probe_tenant<'a>(
        &'a self,
        org: &'a crate::core::tenant::Org,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Result<super::preflight::Reachable, String>,
                        super::error::TenancyError,
                    >,
                > + Send
                + 'a,
        >,
    >;
    /// How tenant URLs are opened and stored, so an edit can check a new
    /// reference before it is written. No default: a fallback would drop
    /// the deployment's `require_sealed_secrets()`.
    ///
    /// ```compile_fail
    /// # use rustango::core::tenant::Org;
    /// # use rustango::tenancy::{PrewarmReport, TenancyError, TenantPoolInvalidator};
    /// # use rustango::tenancy::decommission::{Action, Report};
    /// # use std::{future::Future, pin::Pin};
    /// struct NoSecrets;
    /// impl rustango::tenancy::__sealed::Sealed for NoSecrets {}
    /// impl TenantPoolInvalidator for NoSecrets {
    ///     fn invalidate<'a>(&'a self, _: &'a str) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    ///         Box::pin(async {})
    ///     }
    ///     fn resolved_database_url<'a>(&'a self, _: &'a Org)
    ///         -> Pin<Box<dyn Future<Output = Result<String, TenancyError>> + Send + 'a>> {
    ///         unimplemented!()
    ///     }
    ///     fn decommission<'a>(&'a self, _: &'a str, _: Action)
    ///         -> Pin<Box<dyn Future<Output = Result<Report, TenancyError>> + Send + 'a>> {
    ///         unimplemented!()
    ///     }
    ///     fn prewarm<'a>(&'a self)
    ///         -> Pin<Box<dyn Future<Output = Result<PrewarmReport, TenancyError>> + Send + 'a>> {
    ///         unimplemented!()
    ///     }
    ///     fn probe_tenant<'a>(&'a self, _: &'a Org) -> Pin<Box<dyn Future<Output = Result<
    ///         Result<rustango::tenancy::preflight::Reachable, String>, TenancyError>> + Send + 'a>> {
    ///         unimplemented!()
    ///     }
    /// }
    /// ```
    fn tenant_secrets(&self) -> TenantSecrets;

    /// The template [`TenantPools::url_template`] set, if any.
    #[doc(hidden)]
    fn tenant_url_template(&self) -> Option<String>;

    /// The deriver tenant logins use, as [`TenantPools::login_secrets`] set it.
    #[doc(hidden)]
    fn tenant_login_deriver(
        &self,
    ) -> Result<super::logins::LoginDeriver, super::logins::LoginError>;

    /// Purge `slug`, its run naming who asked for it.
    fn purge_by<'a>(
        &'a self,
        slug: &'a str,
        purge_database: bool,
        requested_by: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<super::decommission::Report, super::error::TenancyError>,
                > + Send
                + 'a,
        >,
    >;

    /// Take a tenant out of service — see
    /// [`crate::tenancy::decommission`].
    ///
    /// Here because it is the same erasure and the same capability: a
    /// surface holding this handle is one allowed to change tenants,
    /// and decommissioning invalidates the pool anyway.
    fn decommission<'a>(
        &'a self,
        slug: &'a str,
        action: super::decommission::Action,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<super::decommission::Report, super::error::TenancyError>,
                > + Send
                + 'a,
        >,
    >;

    /// Open a pool for every active database-mode tenant, up front.
    ///
    /// Here for the same reason as `decommission`: it is the same
    /// erasure, and a surface that can invalidate pools is one that can
    /// warm them. Without it `prewarm-pools` would be command-line only,
    /// out of reach of a UI.
    fn prewarm<'a>(
        &'a self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<PrewarmReport, super::error::TenancyError>>
                + Send
                + 'a,
        >,
    >;
}

impl<DB: TenantDb> super::__sealed::Sealed for TenantPools<DB> {}

impl<DB: TenantDb> TenantPoolInvalidator for TenantPools<DB> {
    fn tenants_in_maintenance(&self) -> Vec<String> {
        TenantPools::<DB>::tenants_in_maintenance(self)
    }
    fn invalidate<'a>(
        &'a self,
        slug: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move { TenantPools::<DB>::invalidate(self, slug).await })
    }

    fn resolved_database_url<'a>(
        &'a self,
        org: &'a crate::core::tenant::Org,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<String, super::error::TenancyError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { TenantPools::<DB>::resolved_database_url(self, org).await })
    }

    fn tenant_secrets(&self) -> TenantSecrets {
        self.secrets.clone()
    }

    fn tenant_url_template(&self) -> Option<String> {
        self.url_template.clone()
    }

    fn tenant_login_deriver(
        &self,
    ) -> Result<super::logins::LoginDeriver, super::logins::LoginError> {
        self.login_deriver().cloned()
    }

    fn probe_tenant<'a>(
        &'a self,
        org: &'a crate::core::tenant::Org,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Result<super::preflight::Reachable, String>,
                        super::error::TenancyError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let login = self.pool_login(org).await?;
            let opts = super::preflight::Preflight::default();
            // Both texts name no password: a login refusal is typed, a diagnosis redacted.
            Ok(login
                .connect(&org.slug, |url| {
                    let opts = opts.clone();
                    // A probe never creates a purged tenant's file.
                    let url = sqlite_without_create(&url);
                    async move { super::preflight::check(&url, &opts).await }
                })
                .await
                .map_err(|e| e.to_string()))
        })
    }

    fn purge_by<'a>(
        &'a self,
        slug: &'a str,
        purge_database: bool,
        requested_by: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<super::decommission::Report, super::error::TenancyError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let by = Some(requested_by);
            let purged =
                super::decommission::purge_recorded(self, slug, purge_database, None, by).await;
            Ok(purged?.1)
        })
    }

    fn decommission<'a>(
        &'a self,
        slug: &'a str,
        action: super::decommission::Action,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<super::decommission::Report, super::error::TenancyError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { super::decommission::decommission(self, slug, action).await })
    }

    fn prewarm<'a>(
        &'a self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<PrewarmReport, super::error::TenancyError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { TenantPools::<DB>::prewarm_database_tenants(self).await })
    }
}

#[allow(dead_code)]
impl<DB: TenantDb> TenantPools<DB> {
    /// Type-erase this `TenantPools<DB>` into an
    /// `Arc<dyn TenantPoolInvalidator>` for surfaces that only need
    /// the invalidation hook (operator console, admin handlers that
    /// rotate config). Avoids cascading `<DB>` generics through
    /// non-query layers.
    #[must_use]
    pub fn into_invalidator(self: Arc<Self>) -> Arc<dyn TenantPoolInvalidator> {
        self
    }

    /// Resolve `org.database_url` (or [`Self::url_template`]'s) through the
    /// configured [`SecretsResolver`] and return the literal connection URL,
    /// logging in as the tenant's derived login where its URL names one or
    /// a template names no user.
    ///
    /// # Errors
    /// * [`TenancyError::MissingDatabaseUrl`] when `org.database_url` is `None`
    ///   and no template is set.
    /// * [`TenancyError::Secrets`] when the secret reference fails to
    ///   resolve.
    /// * [`TenancyError::Login`] for a URL a tenant may not log in with, or a
    ///   derived login with no secret to derive from.
    ///
    /// The string carries the tenant's password, a derived one included:
    /// never log or show it (`connect_diagnosis::redact` masks it).
    pub async fn resolved_database_url(&self, org: &Org) -> Result<String, TenancyError> {
        Ok(self.pool_login(org).await?.url().to_owned())
    }

    /// `org`'s URL resolved and parsed once, with its derived login filled
    /// in and held to the tenant's database record, when one names a login.
    pub(crate) async fn pool_login(
        &self,
        org: &Org,
    ) -> Result<super::logins::PoolLogin, TenancyError> {
        self.tenant_urls().pool_login(org).await
    }

    /// The backend `org`'s database URL is of; `None` when it does not say.
    pub(crate) async fn url_backend(&self, org: &Org) -> Option<BackendKind> {
        let urls = self.tenant_urls();
        let reference = urls.database_url_ref(org).ok()?;
        BackendKind::of_url(&self.secrets.resolve(&reference).await.ok()?)
    }

    /// Open a pool on `login`; when the server refuses its password, on the
    /// previous secret's.
    async fn open_database_pool(
        &self,
        org: &Org,
        login: &super::logins::PoolLogin,
        config: &TenantPoolsConfig,
        min: u32,
    ) -> Result<crate::sql::DbPool<DB>, TenancyError> {
        let open = |url: String| async move {
            let url = tag_org_url(org, &url);
            build_database_pool::<DB>(&org.slug, &url, config, min).await
        };
        Ok(login.connect(&org.slug, open).await?)
    }

    /// A `database_url` value (literal or secret reference) as a literal URL.
    pub(crate) async fn resolve_secret(&self, reference: &str) -> Result<String, TenancyError> {
        Ok(self.secrets.resolve(reference).await?)
    }

    /// Number of database-mode pools currently cached. Schema-mode
    /// tenants don't count.
    pub async fn cached_database_pool_count(&self) -> usize {
        self.cache.read().await.len()
    }

    /// Number of schema-mode scoped pools currently cached.
    pub async fn cached_scoped_pool_count(&self) -> usize {
        self.scoped_cache.read().await.len()
    }

    /// A cache hit. Recording it needs only `&`, so the LRU stamp costs
    /// no write lock.
    fn database_cache_for(&self, of: PoolUse) -> &RwLock<HashMap<String, CachedPool<DB>>> {
        match of {
            PoolUse::Queries => &self.cache,
            PoolUse::Held => &self.held_database_cache,
        }
    }

    async fn cached_database_pool(
        &self,
        slug: &str,
        source: &PoolSource,
        of: PoolUse,
    ) -> Option<Arc<crate::sql::DbPool<DB>>> {
        let cache = self.database_cache_for(of).read().await;
        let entry = CachedPool::lookup(&cache, slug, source)?;
        entry.touch(self.next_tick());
        Some(Arc::clone(&entry.pool))
    }

    async fn pool_for_database_mode(
        &self,
        org: &Org,
    ) -> Result<Arc<crate::sql::DbPool<DB>>, TenancyError> {
        self.database_mode_pool(org, PoolUse::Queries).await
    }

    /// The tenant's cached `of` pool, built on a miss.
    async fn database_mode_pool(
        &self,
        org: &Org,
        of: PoolUse,
    ) -> Result<Arc<crate::sql::DbPool<DB>>, TenancyError> {
        self.refuse_other_backend(org)?;
        let source = PoolSource::database(org, &self.secrets_for_logins);
        if let Some(pool) = self.cached_database_pool(&org.slug, &source, of).await {
            return Ok(pool);
        }
        // Boxed: the cold path's connect future is deep enough on sqlx 0.9 that
        // inlining it overflows the layout depth of a handler taking `Tenant<DB>`.
        let build = Box::pin(self.build_database_mode(org, source.clone(), of));
        if self.config.max_cached_database_pools == 0 {
            // Nothing is cached, so there is nothing to share.
            return build.await;
        }
        let flight = match of {
            PoolUse::Queries => &self.building,
            PoolUse::Held => &self.building_held_database,
        };
        flight.run(&org.slug, &source, build).await
    }

    async fn build_database_mode(
        &self,
        org: &Org,
        source: PoolSource,
        of: PoolUse,
    ) -> Result<Arc<crate::sql::DbPool<DB>>, TenancyError> {
        // A flight that started after another finished finds its pool here.
        if let Some(pool) = self.cached_database_pool(&org.slug, &source, of).await {
            return Ok(pool);
        }
        // Cache miss — instrument so the cold path is visible in
        // tracing output.
        let span = tracing::info_span!(target: "rustango::tenancy::pools", "tenant_pool_init", slug = %org.slug, mode = "database");
        // `.instrument`, not `enter()`: a guard held across `.await`
        // tags other tasks' events with this tenant.
        async {
            let _slot = self
                .gate
                .get_or_init(|| BuildGate::new(&self.config))
                .admit(BuildFor::Requests)
                .await?;
            let resolve_start = std::time::Instant::now();
            // Resolve + connect outside the write lock so vault calls
            // don't block other tenants' lookups.
            let login = self.pool_login(org).await?;
            tracing::debug!(
                target: "rustango::tenancy::pools",
                slug = %org.slug,
                elapsed_ms = resolve_start.elapsed().as_millis() as u64,
                "secrets resolver resolved tenant URL",
            );
            let connect_start = std::time::Instant::now();
            // Held connections keep no idle ones: `min` is the queries' pool's.
            let min = match of {
                PoolUse::Queries => self.config.database_pool_min_connections,
                PoolUse::Held => 0,
            };
            let pool = self
                .open_database_pool(org, &login, &self.config, min)
                .await?;
            tracing::info!(
                target: "rustango::tenancy::pools",
                slug = %org.slug,
                elapsed_ms = connect_start.elapsed().as_millis() as u64,
                min_conn = self.config.database_pool_min_connections,
                max_conn = self.config.database_pool_max_connections,
                "tenant pool connected (database mode)",
            );
            let pool = Arc::new(pool);

            // Insert under write lock; check for race, then make room.
            let mut cache = self.database_cache_for(of).write().await;
            if let Some(existing) = CachedPool::lookup(&cache, &org.slug, &source) {
                existing.touch(self.next_tick());
                return Ok(Arc::clone(&existing.pool));
            }
            // A pool built from an older source is replaced, not kept.
            cache.remove(&org.slug);
            // Evict rather than refuse: refusing left tenant 65 down until
            // restart.
            for slug in evict_to_fit(&mut cache, self.config.max_cached_database_pools) {
                tracing::info!(
                    target: "rustango::tenancy::pools",
                    evicted = %slug,
                    for_slug = %org.slug,
                    cap = self.config.max_cached_database_pools,
                    "evicted the least recently used tenant pool to make room",
                );
            }
            if self.config.max_cached_database_pools == 0 {
                // Caching disabled: hand back the pool without storing it.
                return Ok(pool);
            }
            let mut entry = CachedPool::new(Arc::clone(&pool), source, self.next_tick());
            if login.rotating() {
                entry = entry.expiring(rotation_ttl());
            }
            cache.insert(org.slug.clone(), entry);
            if of == PoolUse::Queries {
                self.database_near_cap
                    .warn(cache.len(), self.config.max_cached_database_pools);
            }
            Ok(pool)
        }
        .instrument(span)
        .await
    }
}

impl<DB: TenantDb> TenantPools<DB> {
    /// The tenant's pool, for the ORM. A schema tenant's has its
    /// `search_path` in its connect options (and logs in as its own role
    /// when `schema_tenant_roles` is on); a database tenant's is its own
    /// pool. Cached per tenant. Its connections are not reset on release:
    /// take [`Self::acquire`] for session state.
    ///
    /// # Errors
    /// [`TenancyError::Maintenance`] for a tenant whose migrations failed,
    /// [`TenancyError::SchemaModeUnsupported`] for a schema tenant off
    /// Postgres, [`TenancyError::BackendMismatch`] for another backend's
    /// tenant, else the URL resolve or pool build.
    pub async fn scoped_pool(&self, org: &Org) -> Result<crate::sql::Pool, TenancyError> {
        // Every request path comes here: a tenant behind its code answers 503.
        self.refuse_maintenance(&org.slug).await?;
        self.tenant_pool_dyn(org, OnUnready::Ensure).await
    }

    /// [`Self::scoped_pool`] for a job worker's slice: a schema tenant's
    /// role is never set up here ([`TenancyError::RoleNotReady`]).
    #[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
    pub(crate) async fn work_pool(&self, org: &Org) -> Result<crate::sql::Pool, TenancyError> {
        self.refuse_maintenance(&org.slug).await?;
        self.tenant_pool_dyn(org, OnUnready::Refuse).await
    }

    /// [`Self::scoped_pool`] without the maintenance gate, which is for
    /// requests: an operator still reaches a parked tenant.
    async fn tenant_pool_dyn(
        &self,
        org: &Org,
        setup: OnUnready,
    ) -> Result<crate::sql::Pool, TenancyError> {
        #[cfg(not(feature = "postgres"))]
        let _ = setup;
        let mode = org.storage_mode;
        match mode {
            StorageMode::Schema => {
                #[cfg(feature = "postgres")]
                {
                    // Only PG TenantPools<Postgres> can build a
                    // schema-mode scoped pool; on other backends
                    // schema mode is refused below.
                    // Erase to `Pool::Postgres` if our DB happens to be PG.
                    if let Some(pg_pools) =
                        (self as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
                    {
                        let scoped = pg_pools.pg_scoped_pool_with(org, setup).await?;
                        return Ok(crate::sql::Pool::Postgres(scoped));
                    }
                }
                Err(TenancyError::SchemaModeUnsupported {
                    slug: org.slug.clone(),
                })
            }
            StorageMode::Database => {
                let pool = self.pool_for_database_mode(org).await?;
                Ok(DB::into_pool((*pool).clone()))
            }
        }
    }

    /// The tenant's pool for manage verbs: [`Self::scoped_pool`], but a
    /// SQLite file is opened with `mode=rw`, which never creates it,
    /// a schema tenant logs in as the registry, not its role, so
    /// verbs can change its tables, and a tenant in maintenance is reached.
    /// `true` when the pool is this call's own, to close.
    pub(crate) async fn operator_pool_dyn(
        &self,
        org: &Org,
    ) -> Result<(crate::sql::Pool, bool), TenancyError> {
        #[cfg(feature = "postgres")]
        if self.config.schema_tenant_roles && org.storage_mode == StorageMode::Schema {
            if let Some(pg) =
                (self as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
            {
                return Ok((pg.registry_scoped_pool(org).await?.into(), true));
            }
        }
        if org.storage_mode == StorageMode::Database
            && (org.database_url.is_some() || self.url_template.is_some())
        {
            if let super::logins::PoolLogin::File(url) = self.pool_login(org).await? {
                let pool = crate::sql::Pool::connect(&sqlite_without_create(&url))
                    .await
                    .map_err(|e| TenancyError::Validation(e.to_string()))?;
                return Ok((pool, true));
            }
        }
        Ok((self.tenant_pool_dyn(org, OnUnready::Ensure).await?, false))
    }

    /// A pool on `org`'s tables for DDL at runtime, such as
    /// `DatabaseJobQueue::ensure_table`. A schema tenant's own role
    /// cannot change tables, so this one logs in as the registry on the
    /// tenant's schema. Always a small pool of its own, never cached: close
    /// or drop it when done, and keep row work on [`Self::scoped_pool`].
    ///
    /// # Errors
    /// As [`Self::scoped_pool`].
    pub async fn ddl_pool(&self, org: &Org) -> Result<crate::sql::Pool, TenancyError> {
        // Runtime app code: a parked tenant stays refused.
        self.refuse_maintenance(&org.slug).await?;
        if org.storage_mode == StorageMode::Database {
            return self.own_database_pool(org, BuildFor::Requests).await;
        }
        Ok(self.operator_pool_dyn(org).await?.0)
    }

    /// `org`'s pool for background work (sweeps, job probes): the cached one
    /// if cached, else a small pool of its own that is never cached, so a
    /// fleet pass evicts no request pool. A SQLite file is never created.
    ///
    /// # Errors
    /// [`TenancyError::Maintenance`] for a tenant whose migrations failed,
    /// [`TenancyError::RoleNotReady`] for a schema tenant whose role is
    /// not set up, else as [`Self::scoped_pool`].
    pub(crate) async fn background_pool(&self, org: &Org) -> Result<BackgroundPool, TenancyError> {
        self.read_maintenance_unwatched().await;
        self.refuse_maintenance(&org.slug).await?;
        match org.storage_mode {
            StorageMode::Database => {
                self.refuse_other_backend(org)?;
                let source = PoolSource::database(org, &self.secrets_for_logins);
                if let Some(pool) = self.peek_database_pool(&org.slug, &source).await {
                    return Ok(BackgroundPool::cached(DB::into_pool((*pool).clone())));
                }
                let own = self.own_database_pool(org, BuildFor::Background).await?;
                Ok(BackgroundPool::own(own))
            }
            StorageMode::Schema => {
                #[cfg(feature = "postgres")]
                if let Some(pg) =
                    (self as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
                {
                    return pg.pg_background_pool(org).await;
                }
                Err(TenancyError::SchemaModeUnsupported {
                    slug: org.slug.clone(),
                })
            }
        }
    }

    /// Another backend's URL must not open here: SQLite would take it as a
    /// file name.
    fn refuse_other_backend(&self, org: &Org) -> Result<(), TenancyError> {
        if org.backend_kind == DB::BACKEND {
            return Ok(());
        }
        Err(TenancyError::BackendMismatch {
            slug: org.slug.clone(),
            org: org.backend_kind,
            serving: DB::BACKEND,
        })
    }

    /// A small pool on database tenant `org`, the caller's own to close.
    async fn own_database_pool(
        &self,
        org: &Org,
        who: BuildFor,
    ) -> Result<crate::sql::Pool, TenancyError> {
        self.refuse_other_backend(org)?;
        let _slot = self
            .gate
            .get_or_init(|| BuildGate::new(&self.config))
            .admit(who)
            .await?;
        let login = self.pool_login(org).await?;
        let mut config = self.config.clone();
        config.database_pool_max_connections = BACKGROUND_MAX_CONNECTIONS;
        let pool = self.open_database_pool(org, &login, &config, 0).await?;
        Ok(DB::into_pool(pool))
    }

    /// With no watcher running (a worker or CLI binary), read the
    /// maintenance set at most every few seconds, so the gate holds there too.
    async fn read_maintenance_unwatched(&self) {
        if self.watching_maintenance.load(Ordering::Acquire) {
            return;
        }
        {
            let mut read = self
                .maintenance_read
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if read.is_some_and(|t| t.elapsed() < MAINTENANCE_RECHECK) {
                return;
            }
            *read = Some(std::time::Instant::now());
        }
        if let Err(e) = self.sync_maintenance().await {
            tracing::warn!(
                target: "rustango::tenancy",
                error = %e,
                "reading tenant migration states failed; maintenance unchanged"
            );
        }
    }

    /// The cached queries pool for `slug` from `source`, LRU stamp untouched.
    async fn peek_database_pool(
        &self,
        slug: &str,
        source: &PoolSource,
    ) -> Option<Arc<crate::sql::DbPool<DB>>> {
        let cache = self.cache.read().await;
        CachedPool::lookup(&cache, slug, source).map(|e| Arc::clone(&e.pool))
    }

    /// Pre-warm pools for every active database-mode tenant. Useful
    /// at boot so the *first* request per tenant doesn't pay TCP +
    /// TLS + auth + sqlx-ramp-up on the hot path. Bounded by
    /// `config.max_cached_database_pools` — extras beyond the cap
    /// are skipped with a `tracing::warn!`. Schema-mode tenants
    /// are not pre-warmed.
    ///
    /// Failures on individual tenants don't abort the rest — the
    /// returned report counts successes / failures.
    ///
    /// # Errors
    /// Returns [`TenancyError`] only for the registry-side `Org`
    /// query that lists active tenants. Per-tenant connect failures
    /// are surfaced in [`PrewarmReport`] without aborting the loop.
    pub async fn prewarm_database_tenants(&self) -> Result<PrewarmReport, TenancyError> {
        use crate::core::Column as _;
        let span = tracing::info_span!(target: "rustango::tenancy::pools", "tenant_pools_prewarm");
        async {
            let started = std::time::Instant::now();
            let registry_pool = self.registry_pool();
            let active = Org::objects()
                .where_(Org::storage_mode.eq(StorageMode::Database))
                .where_(Org::active.eq(true));
            // An unreadable row counts as a failure; `fetch_reporting` logs it.
            let (orgs, unreadable) = Org::fetch_reporting(active, &registry_pool).await?;
            let mut report = PrewarmReport {
                total_active: orgs.len() + unreadable.len(),
                warmed: 0,
                failed: unreadable.len(),
                skipped_cap: 0,
            };
            for org in orgs {
                if self.cache.read().await.len() >= self.config.max_cached_database_pools {
                    tracing::warn!(
                        target: "rustango::tenancy::pools",
                        slug = %org.slug,
                        cap = self.config.max_cached_database_pools,
                        "skipping pre-warm: cache cap reached",
                    );
                    report.skipped_cap += 1;
                    continue;
                }
                match self.pool_for_database_mode(&org).await {
                    Ok(_) => report.warmed += 1,
                    Err(e) => {
                        tracing::warn!(
                            target: "rustango::tenancy::pools",
                            slug = %org.slug,
                            error = %e,
                            "pre-warm failed for tenant",
                        );
                        report.failed += 1;
                    }
                }
            }
            tracing::info!(
                target: "rustango::tenancy::pools",
                elapsed_ms = started.elapsed().as_millis() as u64,
                total = report.total_active,
                warmed = report.warmed,
                failed = report.failed,
                skipped_cap = report.skipped_cap,
                "prewarm complete",
            );
            Ok(report)
        }
        .instrument(span)
        .await
    }
}

// ============================================================ PG-only schema-mode methods

#[cfg(feature = "postgres")]
impl TenantPools<sqlx::Postgres> {
    /// The registry as Postgres, which schema mode needs; `slug` names the refused tenant.
    pub(crate) fn pg_registry(&self, slug: &str) -> Result<&PgPool, TenancyError> {
        self.registry
            .as_postgres()
            .ok_or_else(|| TenancyError::SchemaModeUnsupported {
                slug: slug.to_owned(),
            })
    }

    /// Where `org`'s rows live, maintenance not checked.
    pub(crate) async fn pool_for_org(&self, org: &Org) -> Result<TenantPool, TenancyError> {
        let mode = org.storage_mode;
        match mode {
            StorageMode::Schema => {
                let schema = org.effective_schema().to_owned();
                Ok(TenantPool::Schema {
                    schema,
                    registry: self.pg_registry(&org.slug)?.clone(),
                })
            }
            StorageMode::Database => {
                let pool = self.pool_for_database_mode(org).await?;
                Ok(TenantPool::Database { pool })
            }
        }
    }

    /// [`Self::acquire`] on Postgres. For schema mode the connection
    /// comes from a per-tenant pool with `search_path` in its connect
    /// options, separate from [`Self::scoped_pool`]'s, so one busy
    /// tenant can block neither the others nor its own `t.pool()`.
    /// With `max_cached_scoped_pools = 0` and tenant roles off it is a
    /// registry connection with `SET search_path`, reset with `DISCARD ALL`
    /// on release (session `SET`s made after connect go too); with roles
    /// on, boot refuses that cap (a login per request).
    /// For database mode it comes from the tenant's second pool, apart
    /// from the one `t.pool()` uses, for the same reason.
    ///
    /// Maintenance not checked: [`Self::acquire`] does.
    async fn pg_acquire(&self, org: &Org) -> Result<TenantConn<sqlx::Postgres>, TenancyError> {
        match self.pool_for_org(org).await? {
            // No cache: a pool per call would connect per request.
            // A tenant role logs in on its own, so it cannot borrow a registry connection.
            TenantPool::Schema { schema, registry }
                if self.config.max_cached_scoped_pools == 0 && !self.config.schema_tenant_roles =>
            {
                // Two registry round trips per acquire; caching scoped pools avoids them.
                let timeout = self.config.database_pool_acquire_timeout;
                let path = TenantSearchPath::open(&registry, &schema, FallThrough::Refuse, timeout)
                    .await?;
                let conn = registry.acquire().await?;
                // Reset installed before the `SET`, so a cancel cannot
                // return it to the shared pool still scoped.
                let mut tc = TenantConn {
                    inner: Some(conn),
                    schema: Some(schema.clone()),
                    reset: Some(reset_pg_registry_conn),
                    pool: crate::sql::PoolId::of(&registry.clone().into()),
                };
                // Statements prepared under another `search_path` keep its
                // result type: reused here they fail with 0A000.
                tc.tracked(|c| Box::pin(sqlx::Connection::clear_cached_statements(c)))
                    .await?;
                path.scope(&mut tc).await?;
                Ok(tc)
            }
            TenantPool::Schema { schema, registry } => {
                let pool = self
                    .schema_mode_pool(
                        org,
                        schema.clone(),
                        registry,
                        PoolUse::Held,
                        OnUnready::Ensure,
                    )
                    .await?;
                // A wait past the acquire timeout names the held pool, not a bare timeout.
                let conn = pool.acquire().await.map_err(|e| match e {
                    sqlx::Error::PoolTimedOut => TenancyError::TenantConnBusy {
                        slug: org.slug.clone(),
                        max: self.config.scoped_held_pool_max_connections,
                    },
                    e => e.into(),
                })?;
                // The reset restores the connect-time `search_path`,
                // undoing a handler's own `SET` before the next borrower.
                Ok(TenantConn {
                    inner: Some(conn),
                    schema: Some(schema),
                    reset: Some(reset_pg_search_path),
                    pool: crate::sql::PoolId::of(&pool.into()),
                })
            }
            // Uncached, each call builds its own pool, so none is shared.
            TenantPool::Database { pool } if self.config.max_cached_database_pools == 0 => {
                let id = crate::sql::PoolId::of(&(*pool).clone().into());
                Ok(TenantConn::database(pool.acquire().await?, id))
            }
            TenantPool::Database { .. } => {
                let held = self.database_mode_pool(org, PoolUse::Held).await?;
                let id = crate::sql::PoolId::of(&(*held).clone().into());
                Ok(TenantConn::database(held.acquire().await?, id))
            }
        }
    }

    /// [`Self::scoped_pool`] as a [`PgPool`], maintenance not checked. Past
    /// `max_cached_scoped_pools` the least recently used scoped pool is evicted.
    async fn pg_scoped_pool_with(
        &self,
        org: &Org,
        setup: OnUnready,
    ) -> Result<PgPool, TenancyError> {
        match self.pool_for_org(org).await? {
            TenantPool::Schema { schema, registry } => {
                self.schema_mode_pool(org, schema, registry, PoolUse::Queries, setup)
                    .await
            }
            TenantPool::Database { pool } => Ok((*pool).clone()),
        }
    }

    fn scoped_cache_for(
        &self,
        of: PoolUse,
    ) -> &RwLock<HashMap<String, CachedPool<sqlx::Postgres>>> {
        match of {
            PoolUse::Queries => &self.scoped_cache,
            PoolUse::Held => &self.held_cache,
        }
    }

    /// The tenant's cached `of` pool, built on a miss.
    async fn schema_mode_pool(
        &self,
        org: &Org,
        schema: String,
        registry: PgPool,
        of: PoolUse,
        setup: OnUnready,
    ) -> Result<PgPool, TenancyError> {
        // Fast path and single-flight, as in `pool_for_database_mode`.
        let source = PoolSource::schema(org, &schema, &self.secrets_for_logins);
        if let Some(pool) = self.cached_scoped_pool(&org.slug, &source, of).await {
            return Ok(pool);
        }
        // Boxed: inlined, the connect path made every tenant request, cached pool
        // or not and on any backend, carry a 50 KB future.
        let build =
            Box::pin(self.build_schema_mode(org, schema, registry, source.clone(), of, setup));
        // A refusing build never shares its outcome with a request that would set the role up.
        if self.config.max_cached_scoped_pools == 0 || setup == OnUnready::Refuse {
            return build.await;
        }
        let flight = match of {
            PoolUse::Queries => &self.building_scoped,
            PoolUse::Held => &self.building_held,
        };
        flight.run(&org.slug, &source, build).await
    }

    async fn build_schema_mode(
        &self,
        org: &Org,
        schema: String,
        registry: PgPool,
        source: PoolSource,
        of: PoolUse,
        setup: OnUnready,
    ) -> Result<PgPool, TenancyError> {
        if let Some(pool) = self.cached_scoped_pool(&org.slug, &source, of).await {
            return Ok(pool);
        }
        let span = tracing::info_span!(target: "rustango::tenancy::pools", "tenant_pool_init", slug = %org.slug, mode = "schema");
        async {
            let connect_start = std::time::Instant::now();
            // Bounded like the tenant pool's own acquire: the registry may not answer.
            let timeout = self.config.database_pool_acquire_timeout;
            let path =
                TenantSearchPath::open(&registry, &schema, FallThrough::OpenPool, timeout).await?;
            let max = match of {
                PoolUse::Queries => self.config.scoped_pool_max_connections,
                PoolUse::Held => self.config.scoped_held_pool_max_connections,
            };
            let role = self.ready_role(org, &path, &schema, setup).await?;
            let (scoped, rotating) = self.build_scoped_pool(&path, &registry, max, role).await?;
            tracing::info!(
                target: "rustango::tenancy::pools",
                slug = %org.slug,
                schema = %schema,
                elapsed_ms = connect_start.elapsed().as_millis() as u64,
                max_conn = self.config.scoped_pool_max_connections,
                "tenant pool connected (schema mode)",
            );

            // Insert under write lock; check for race, then make room.
            let mut cache = self.scoped_cache_for(of).write().await;
            if let Some(existing) = CachedPool::lookup(&cache, &org.slug, &source) {
                existing.touch(self.next_tick());
                return Ok((*existing.pool).clone());
            }
            cache.remove(&org.slug);
            // Evict rather than skip the cache: skipping built a
            // fresh pool per request, uncapped. Safe here
            // because a scoped pool is cheap to rebuild.
            for slug in evict_to_fit(&mut cache, self.config.max_cached_scoped_pools) {
                tracing::info!(
                    target: "rustango::tenancy::pools",
                    evicted = %slug,
                    for_slug = %org.slug,
                    cap = self.config.max_cached_scoped_pools,
                    "evicted the least recently used scoped pool to make room",
                );
            }
            if self.config.max_cached_scoped_pools == 0 {
                return Ok(scoped);
            }
            let mut entry = CachedPool::new(Arc::new(scoped.clone()), source, self.next_tick());
            if rotating {
                entry = entry.expiring(rotation_ttl());
            }
            cache.insert(org.slug.clone(), entry);
            // Held pools mirror the queries cache; warn for one of them only.
            if of == PoolUse::Queries {
                self.schema_near_cap
                    .warn(cache.len(), self.config.max_cached_scoped_pools);
            }
            Ok(scoped)
        }
        .instrument(span)
        .await
    }

    async fn cached_scoped_pool(
        &self,
        slug: &str,
        source: &PoolSource,
        of: PoolUse,
    ) -> Option<PgPool> {
        let cache = self.scoped_cache_for(of).read().await;
        let entry = CachedPool::lookup(&cache, slug, source)?;
        entry.touch(self.next_tick());
        Some((*entry.pool).clone())
    }

    /// Build one `search_path`-scoped pool against the registry
    /// server. Split out of [`Self::scoped_pool`] so the cache-miss
    /// path stays readable. `true` when it logs in as a tenant role while
    /// a previous secret is set: the pool expires so a rotation reaches it.
    async fn build_scoped_pool(
        &self,
        path: &TenantSearchPath,
        registry: &PgPool,
        max: u32,
        role: Option<TenantLogin>,
    ) -> Result<(PgPool, bool), TenancyError> {
        let base = (*registry.connect_options()).clone();
        let options = || scoped_pool_options(&self.config, max);
        let Some(role) = role else {
            return Ok((
                path.connect(base, options(), None, Apply::Startup).await?,
                false,
            ));
        };
        let rotating = role.previous().is_some();
        // Never reset the password here: two secrets would flip it back and forth.
        let err = match path
            .connect(base.clone(), options(), Some(&role), Apply::Startup)
            .await
        {
            Ok(pool) => return Ok((pool, rotating)),
            Err(TenancyError::Driver(e)) => e,
            Err(e) => return Err(e),
        };
        if super::logins::wrong_password(&err) {
            if let Some(previous) = role.on_previous() {
                if let Ok(pool) = path
                    .connect(base, options(), Some(&previous), Apply::Startup)
                    .await
                {
                    return Ok((pool, true));
                }
            }
        }
        Err(role_refused(&role, err))
    }

    /// [`TenantPools::background_pool`] for a schema tenant: its cached
    /// scoped pool, else one built the same way and never cached.
    async fn pg_background_pool(&self, org: &Org) -> Result<BackgroundPool, TenancyError> {
        let schema = org.effective_schema().to_owned();
        let source = PoolSource::schema(org, &schema, &self.secrets_for_logins);
        {
            let cache = self.scoped_cache.read().await;
            if let Some(e) = CachedPool::lookup(&cache, &org.slug, &source) {
                return Ok(BackgroundPool::cached((*e.pool).clone().into()));
            }
        }
        let registry = self.pg_registry(&org.slug)?.clone();
        let timeout = self.config.database_pool_acquire_timeout;
        let path =
            TenantSearchPath::open(&registry, &schema, FallThrough::OpenPool, timeout).await?;
        let role = self
            .ready_role(org, &path, &schema, OnUnready::Refuse)
            .await?;
        let (pool, _) = self
            .build_scoped_pool(&path, &registry, BACKGROUND_MAX_CONNECTIONS, role)
            .await?;
        Ok(BackgroundPool::own(pool.into()))
    }

    /// `schema`'s tenant role, able to use it: a missing role, or a schema
    /// recreated since its grants, is set up or refused as `setup` says.
    async fn ready_role(
        &self,
        org: &Org,
        path: &TenantSearchPath,
        schema: &str,
        setup: OnUnready,
    ) -> Result<Option<TenantLogin>, TenancyError> {
        let generation = super::logins::LoginGeneration::of(org)?;
        let Some(role) = self.tenant_role(generation, schema).await? else {
            return Ok(None);
        };
        let scope = self.schema_scope(schema).await?;
        // A worker never creates tables, so only a role that cannot use the
        // schema at all stops it.
        match (
            readiness(&self.registry, role.login(), &scope).await?,
            setup,
        ) {
            (Readiness::Ready, _) | (Readiness::Cover, OnUnready::Refuse) => {}
            (Readiness::Ensure, OnUnready::Refuse) => {
                return Err(TenancyError::RoleNotReady {
                    slug: org.slug.clone(),
                    role: role.name().to_owned(),
                });
            }
            (Readiness::Ensure, OnUnready::Ensure) => {
                let fleet = self.schema_tenant_schemas().await?;
                self.ensure_role(&org.slug, &role, schema, &path.schemas[1..], &fleet)
                    .await?;
            }
            (Readiness::Cover, OnUnready::Ensure) => {
                self.cover_role(&org.slug, &role, schema).await?;
            }
        }
        Ok(Some(role))
    }

    /// The grants a schema tenant's role gets: its schema, the siblings
    /// it has, and `USAGE` on the `extensions` on its path.
    async fn schema_plan(
        &self,
        scope: LoginScope,
        schema: &str,
        extensions: &[String],
    ) -> Result<GrantPlan, TenancyError> {
        let (own, shared) = super::siblings::schema_tenant_siblings(&self.registry, schema).await?;
        let plan = GrantPlan::for_tenant(
            &TenantAuth::Schema(scope),
            &own,
            &shared,
            Migrates::Registry,
        )
        .expect("a schema tenant's login has a plan");
        Ok(plan.with_extension_schemas(extensions))
    }

    /// Every schema tenant's schema, read from the registry: what a tenant
    /// role's grants are taken back on, its own aside. Empty before the
    /// registry is migrated.
    pub(crate) async fn schema_tenant_schemas(&self) -> Result<Vec<String>, TenancyError> {
        use crate::core::Column as _;
        use crate::core::SqlValue;
        // Two columns only: one unreadable row must not stop every pool build.
        // Boxed: it sits deep in pool builds, past the type depth limit.
        let rows = Box::pin(
            Org::objects()
                .where_(Org::storage_mode.eq(StorageMode::Schema))
                .values_list(&["slug", "schema_name"])
                .fetch(&self.registry),
        )
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(crate::sql::ExecError::Driver(sqlx::Error::Database(d)))
                if d.code().as_deref() == Some("42P01") =>
            {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| match row.as_slice() {
                [SqlValue::String(slug), named] => {
                    let named = match named {
                        SqlValue::String(s) => Some(s.as_str()),
                        _ => None,
                    };
                    Some(effective_schema(named, slug).to_owned())
                }
                _ => None,
            })
            .collect())
    }

    /// Create `role` or bring it to its plan, over the registry's pool:
    /// grants on the `fleet` schemas (other tenants') are revoked.
    async fn ensure_role(
        &self,
        slug: &str,
        role: &TenantLogin,
        schema: &str,
        extensions: &[String],
        fleet: &[String],
    ) -> Result<(), TenancyError> {
        let scope = self.schema_scope(schema).await?;
        let plan = self.schema_plan(scope, schema, extensions).await?;
        let mut targets = Vec::with_capacity(fleet.len());
        for other in fleet {
            // A name no role could be scoped to holds no grant to take back;
            // one bad row never stops another tenant's set-up.
            if let Ok(scope) = self.schema_scope(other).await {
                targets.push(crate::sql::logins::GrantTarget::Own(scope));
            }
        }
        let fleet = Fleet::new(&plan, targets);
        let admin = LoginAdmin::over(slug, &self.registry).await?;
        let probe = ProbeAt::Beside(&self.registry);
        let done = admin
            .ensure(role, &plan, Grantor::Admin, probe, &fleet)
            .await;
        admin.close().await;
        done?;
        Ok(())
    }

    /// What the registry login made in `schema`, and makes later, reaching
    /// `role`, beside the login that set it up. Needs no CREATEROLE.
    async fn cover_role(
        &self,
        slug: &str,
        role: &TenantLogin,
        schema: &str,
    ) -> Result<(), TenancyError> {
        let scope = self.schema_scope(schema).await?;
        let plan = self.schema_plan(scope, schema, &[]).await?;
        let admin = LoginAdmin::over(slug, &self.registry).await?;
        let done = admin.cover(role.login(), &plan).await;
        admin.close().await;
        Ok(done?)
    }

    /// A small uncached pool on the tenant's schema logging in as the
    /// registry. Tables it makes reach the tenant role once that exists.
    async fn registry_scoped_pool(&self, org: &Org) -> Result<PgPool, TenancyError> {
        let timeout = self.config.database_pool_acquire_timeout;
        let schema = org.effective_schema();
        let registry = self.pg_registry(&org.slug)?;
        let generation = super::logins::LoginGeneration::of(org)?;
        if let Some(role) = self.tenant_role(generation, schema).await? {
            // No role yet: this login's next pool after `ensure` covers it.
            let scope = self.schema_scope(schema).await?;
            if readiness(&self.registry, role.login(), &scope).await? == Readiness::Cover {
                self.cover_role(&org.slug, &role, schema).await?;
            }
        }
        let path = TenantSearchPath::open(registry, schema, FallThrough::OpenPool, timeout).await?;
        let options = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(timeout);
        path.connect(
            (*registry.connect_options()).clone(),
            options,
            None,
            Apply::Startup,
        )
        .await
    }

    async fn database_name(&self) -> Result<&str, TenancyError> {
        let name = self
            .database_name
            .get_or_try_init(|| async {
                let registry = self.pg_registry("registry")?;
                sqlx::query_scalar::<_, String>("SELECT current_database()::text")
                    .fetch_one(registry)
                    .await
                    .map_err(TenancyError::from)
            })
            .await?;
        Ok(name.as_str())
    }

    /// The login role of schema tenant `schema` at `generation` (its org's
    /// `login_generation`); `None` with
    /// [`TenantPoolsConfig::schema_tenant_roles`] off.
    pub(crate) async fn tenant_role(
        &self,
        generation: super::logins::LoginGeneration,
        schema: &str,
    ) -> Result<Option<TenantLogin>, TenancyError> {
        if !self.config.schema_tenant_roles {
            return Ok(None);
        }
        let deriver = self.deriver()?;
        let scope = self.schema_scope(schema).await?;
        Ok(Some(deriver.login_for(&scope, generation)))
    }

    /// The login scope of schema tenant `schema` in the registry's database.
    async fn schema_scope(&self, schema: &str) -> Result<LoginScope, TenancyError> {
        LoginScope::schema(self.database_name().await?, schema)
            .map_err(|e| super::logins::LoginError::from(e).into())
    }

    /// Create or refresh `schema`'s role and its grants. Its name, or `None` when off.
    pub(crate) async fn ensure_tenant_role(
        &self,
        generation: super::logins::LoginGeneration,
        schema: &str,
    ) -> Result<Option<String>, TenancyError> {
        if !self.config.schema_tenant_roles {
            return Ok(None);
        }
        let fleet = self.schema_tenant_schemas().await?;
        self.ensure_tenant_role_beside(generation, schema, &fleet)
            .await
    }

    /// [`Self::ensure_tenant_role`] with the `fleet` already read
    /// ([`Self::schema_tenant_schemas`]).
    pub(crate) async fn ensure_tenant_role_beside(
        &self,
        generation: super::logins::LoginGeneration,
        schema: &str,
        fleet: &[String],
    ) -> Result<Option<String>, TenancyError> {
        let Some(role) = self.tenant_role(generation, schema).await? else {
            return Ok(None);
        };
        let registry = self.pg_registry(schema)?;
        let unchecked = TenantSearchPath::resolve(registry, schema).await?;
        let extensions = &unchecked.path.schemas[1..];
        self.ensure_role(schema, &role, schema, extensions, fleet)
            .await?;
        Ok(Some(role.name().to_owned()))
    }

    /// `org`'s role held to its plan, read-only; `None` with roles off.
    /// (`ensure-tenant-roles --check`.)
    pub(crate) async fn check_tenant_role(
        &self,
        org: &Org,
    ) -> Result<Option<(String, super::logins::LoginReport)>, TenancyError> {
        let generation = super::logins::LoginGeneration::of(org)?;
        let schema = org.effective_schema();
        let Some(role) = self.tenant_role(generation, schema).await? else {
            return Ok(None);
        };
        let unchecked = TenantSearchPath::resolve(self.pg_registry(schema)?, schema).await?;
        let scope = self.schema_scope(schema).await?;
        let plan = self
            .schema_plan(scope, schema, &unchecked.path.schemas[1..])
            .await?;
        let admin = LoginAdmin::over(&org.slug, &self.registry).await?;
        let done = admin
            .check(&role, &plan, ProbeAt::Beside(&self.registry))
            .await;
        admin.close().await;
        Ok(Some((role.name().to_owned(), done?)))
    }

    /// Drop `schema`'s role, if one exists; for a schema that is gone or
    /// has no tenant any more. A role that must stay is turned off.
    pub(crate) async fn drop_tenant_role(&self, schema: &str) -> Result<(), TenancyError> {
        let scope = self.schema_scope(schema).await?;
        let Some(own) = OwnLogin::of(&TenantAuth::Schema(scope), |s| {
            crate::sql::server::Login::new(s.login_name())
        }) else {
            return Ok(());
        };
        let admin = LoginAdmin::over(schema, &self.registry).await?;
        let dropped = admin.retire(&own).await;
        admin.close().await;
        Ok(dropped?)
    }
}

/// A schema tenant's `search_path`: its schema, then each schema holding an
/// extension, so extension types and operators resolve without `public`'s tables.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone)]
pub(crate) struct TenantSearchPath {
    schemas: Vec<String>,
}

/// A resolved path, not yet checked for tenant tables its extra schemas would serve.
#[cfg(feature = "postgres")]
#[must_use]
struct UncheckedPath {
    path: TenantSearchPath,
    /// `schema.table` for tenant tables an extra schema has and the tenant's lacks.
    shadowed: Vec<String>,
    /// Extensions left off the path: their schema is an org's or holds its own objects.
    skipped: Vec<String>,
    /// The schema is a role's name, so the default `"$user"` path leads with it.
    role_named: bool,
    /// The schema exists; a path naming a missing one silently skips it.
    exists: bool,
}

/// The tenant-scoped model tables, walked once per process.
#[cfg(feature = "postgres")]
fn tenant_tables() -> &'static [String] {
    static TABLES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        inventory::iter::<crate::core::ModelEntry>
            .into_iter()
            .map(|e| e.schema)
            .filter(|s| s.scope == crate::core::ModelScope::Tenant && s.managed && !s.is_view)
            .map(|s| s.table.to_owned())
            .collect()
    })
}

/// `base` (the registry's options) logging in as `role`.
#[cfg(feature = "postgres")]
pub(crate) fn pg_login(
    role: &TenantLogin,
    base: sqlx::postgres::PgConnectOptions,
) -> sqlx::postgres::PgConnectOptions {
    base.username(role.name()).password(role.current().expose())
}

#[cfg(feature = "postgres")]
impl TenantSearchPath {
    /// The one entry for a schema tenant's path: every caller's checks run here,
    /// bounded by `timeout` as the registry may not answer.
    pub(crate) async fn open(
        registry: &PgPool,
        schema: &str,
        check: FallThrough,
        timeout: std::time::Duration,
    ) -> Result<Self, TenancyError> {
        let unchecked = tokio::time::timeout(
            timeout,
            Self::resolve_ruled(registry, schema, check.public_rule()),
        )
        .await
        .map_err(|_| sqlx::Error::PoolTimedOut)??;
        match check {
            FallThrough::Refuse | FallThrough::V2Unit => unchecked.strict(),
            FallThrough::OpenPool => unchecked.warn_skipped().strict(),
            FallThrough::CheckAfterMigrate => unchecked.before_migrate(),
            FallThrough::BeforeCreate => {
                unchecked.refuse_role_name()?;
                Ok(unchecked.path)
            }
        }
    }

    /// Read the extension schemas and what they would serve the tenant. Only
    /// `public` and schemas holding nothing but extension-owned objects qualify,
    /// and never one an org names, so another tenant's schema never joins the path.
    async fn resolve(registry: &PgPool, schema: &str) -> Result<UncheckedPath, TenancyError> {
        Self::resolve_ruled(registry, schema, PublicRule::Admit).await
    }

    async fn resolve_ruled(
        registry: &PgPool,
        schema: &str,
        rule: PublicRule,
    ) -> Result<UncheckedPath, TenancyError> {
        use crate::core::Model as _;
        use crate::sql::Dialect as _;
        let orgs = crate::sql::Postgres.quote_ident(Org::SCHEMA.table);
        // An org's slug or schema_name, whichever names the schema.
        let named_by_org = format!(
            "AND n.nspname NOT IN (SELECT slug FROM {orgs} \
             UNION ALL SELECT schema_name FROM {orgs} WHERE schema_name IS NOT NULL)"
        );
        match Self::resolve_with(registry, schema, &named_by_org, rule).await {
            // No orgs table (orgs came from elsewhere): the objects check alone guards the path.
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => {
                Ok(Self::resolve_with(registry, schema, "", rule).await?)
            }
            other => Ok(other?),
        }
    }

    async fn resolve_with(
        registry: &PgPool,
        schema: &str,
        org_filter: &str,
        rule: PublicRule,
    ) -> Result<UncheckedPath, sqlx::Error> {
        // An engine v2 tenant (its v2 ledger, as the v1 runner's switch check reads)
        // keeps `public` off like its migrate path does.
        let public = match rule {
            PublicRule::Admit => {
                "(n.nspname = 'public' AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class v \
                 JOIN pg_catalog.pg_namespace vn ON vn.oid = v.relnamespace \
                 WHERE vn.nspname = $1 AND v.relname = $3)) OR"
            }
            PublicRule::LikeAnyOther => "",
        };
        // A class row is the extension's when it or its row type is a member.
        let sql = format!(
            "WITH ext AS (SELECT DISTINCT n.oid, n.nspname::text AS name, \
                   ({public} (TRUE {org_filter} \
                   AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
                     WHERE c.relnamespace = n.oid \
                     AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S', 'c') \
                     AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.deptype = 'e' AND ( \
                         (d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass \
                          AND d.objid = c.oid) \
                         OR (d.classid = 'pg_catalog.pg_type'::pg_catalog.regclass \
                          AND d.objid = c.reltype)))) \
                   AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_proc f WHERE f.pronamespace = n.oid \
                     AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.classid = 'pg_catalog.pg_proc'::pg_catalog.regclass \
                       AND d.objid = f.oid AND d.deptype = 'e')) \
                   AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_type t \
                     WHERE t.typnamespace = n.oid AND t.typrelid = 0 \
                     AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.classid = 'pg_catalog.pg_type'::pg_catalog.regclass \
                       AND d.objid = t.oid AND d.deptype IN ('e', 'i'))))) AS ok \
                   FROM pg_catalog.pg_extension e \
                   JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
                   WHERE n.nspname NOT IN ('pg_catalog', $1)) \
                 SELECT ARRAY(SELECT name FROM ext WHERE ok ORDER BY name), \
                 ARRAY(SELECT e.extname || ' (in ' || ext.name || ')' \
                   FROM pg_catalog.pg_extension e JOIN ext ON ext.oid = e.extnamespace \
                   WHERE NOT ext.ok ORDER BY 1), \
                 ARRAY(SELECT ext.name || '.' || c.relname FROM pg_catalog.pg_class c \
                   JOIN ext ON ext.oid = c.relnamespace AND ext.ok \
                   WHERE c.relname = ANY($2) AND c.relkind IN ('r', 'p') \
                   AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class t \
                     JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
                     WHERE tn.nspname = $1 AND t.relname = c.relname) \
                   ORDER BY 1), \
                 EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1), \
                 EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)"
        );
        let (extension_schemas, skipped, shadowed, role_named, exists): (
            Vec<String>,
            Vec<String>,
            Vec<String>,
            bool,
            bool,
        ) = crate::sql::audited::query_as(sql)
            .bind(schema)
            .bind(tenant_tables())
            .bind(crate::migrate::v2_ledger(crate::migrate::LEDGER_TABLE))
            .fetch_one(registry)
            .await?;
        let mut schemas = vec![schema.to_owned()];
        schemas.extend(extension_schemas);
        Ok(UncheckedPath {
            path: Self { schemas },
            shadowed,
            skipped,
            role_named,
            exists,
        })
    }

    /// The quoted, comma-joined schema list: unquoted, `Acme` folds into `acme`.
    fn list(&self) -> String {
        self.schemas
            .iter()
            .map(|s| crate::sql::quote_with(s, '"'))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn set_sql(&self) -> String {
        format!("SET search_path TO {}", self.list())
    }

    /// The tenant's schema: what its pools are tagged with.
    fn place(&self) -> crate::sql::PoolRole {
        crate::sql::PoolRole::Tenant(crate::sql::TenantPlace::Schema(self.schemas[0].clone()))
    }

    /// The one way to open a pool on this path, tagged as the tenant's:
    /// `base` options (as `login` when given), set up as `apply` says.
    pub(crate) async fn connect(
        &self,
        base: sqlx::postgres::PgConnectOptions,
        options: PgPoolOptions,
        login: Option<&super::logins::TenantLogin>,
        apply: Apply,
    ) -> Result<PgPool, TenancyError> {
        let base = match login {
            Some(role) => pg_login(role, base),
            None => base,
        };
        let pool = match apply {
            Apply::Startup => {
                options
                    .connect_with(base.options([("search_path", self.startup_option()?)]))
                    .await?
            }
            Apply::OnConnect => {
                let stmt: Arc<str> = Arc::from(self.set_sql());
                options
                    .after_connect(move |conn| {
                        let stmt = Arc::clone(&stmt);
                        Box::pin(async move {
                            use sqlx::Executor as _;
                            conn.execute(crate::sql::audited::raw_sql(stmt.to_string()))
                                .await
                                .map(drop)
                        })
                    })
                    .connect_with(base)
                    .await?
            }
        };
        crate::sql::tag_role(&pool, self.place());
        Ok(pool)
    }

    /// Put a held registry connection on this path, for the uncached
    /// acquire: `conn` then names this tenant itself.
    pub(crate) async fn scope(
        &self,
        conn: &mut crate::sql::tenant_conn::TenantConn<sqlx::Postgres>,
    ) -> Result<(), TenancyError> {
        crate::sql::audited::query(self.set_sql())
            .execute(&mut ***conn)
            .await?;
        conn.schema = Some(self.schemas[0].clone());
        Ok(())
    }

    /// The list as a startup option. sqlx escapes spaces and backslashes;
    /// PG also splits on the other `isspace` bytes, which sqlx leaves bare.
    fn startup_option(&self) -> Result<String, TenancyError> {
        let list = self.list();
        if list.contains(['\t', '\n', '\x0B', '\x0C', '\r']) {
            return Err(TenancyError::Validation(format!(
                "search_path {list} holds a tab or line break, which a connection's startup \
                 options cannot carry; rename the schema"
            )));
        }
        Ok(list)
    }
}

#[cfg(feature = "postgres")]
impl UncheckedPath {
    /// Refuse a schema named after a role: that role's sessions would see its tables first.
    fn refuse_role_name(&self) -> Result<(), TenancyError> {
        if !self.role_named {
            return Ok(());
        }
        Err(TenancyError::Validation(format!(
            "tenant schema `{}` is the name of a database role, whose sessions would see \
             its tables first; rename the role, or move the tenant to another schema",
            self.path.schemas[0]
        )))
    }

    /// Every check a tenant pool must pass: [`Self::refuse_role_name`], the schema
    /// exists, and no extra schema serves tenant tables the schema lacks.
    fn strict(self) -> Result<TenantSearchPath, TenancyError> {
        self.refuse_role_name()?;
        if !self.exists {
            return Err(TenancyError::Validation(format!(
                "schema `{}` is missing; run `migrate-tenants` for the tenant",
                self.path.schemas[0]
            )));
        }
        if self.shadowed.is_empty() {
            return Ok(self.path);
        }
        Err(TenancyError::Validation(format!(
            "tenant schema `{}` lacks tables that its search_path would read from an extension \
             schema instead: {}. Run `migrate-tenants` for it, or move the extensions to a \
             schema of their own",
            self.path.schemas[0],
            self.shadowed.join(", ")
        )))
    }

    /// Migrate also gets `public`, where registry FK targets and the citext a
    /// migration installs live; it creates the tenant's tables, then checks.
    fn before_migrate(self) -> Result<TenantSearchPath, TenancyError> {
        self.refuse_role_name()?;
        let mut unchecked = self.warn_skipped();
        if !unchecked.path.schemas.iter().any(|s| s == "public") {
            unchecked.path.schemas.push("public".to_owned());
        }
        Ok(unchecked.path)
    }

    /// Warn about [`Self::skipped`]; not per request, only where a pool is built.
    fn warn_skipped(self) -> Self {
        if self.skipped.is_empty() {
            return self;
        }
        tracing::warn!(
            target: "rustango::tenancy::pools",
            schema = %self.path.schemas[0],
            extensions = %self.skipped.join(", "),
            "extensions in another tenant's schema, or in a schema with objects of its own, \
             stay off this tenant's search_path; \
             move them with `ALTER EXTENSION <name> SET SCHEMA public`",
        );
        self
    }
}

/// Which checks [`TenantSearchPath::open`] runs.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FallThrough {
    /// Every check, quietly: the uncached acquire and the deploy audit.
    Refuse,
    /// Every check, and a warning about skipped extensions: a pool being built.
    OpenPool,
    /// Migrate creates the tenant's tables first, then opens with `Refuse`.
    CheckAfterMigrate,
    /// Before `CREATE SCHEMA`: only the name.
    BeforeCreate,
    /// Engine v2's unit connection (8.2): every check, and `public` joins
    /// only when it holds nothing but extension objects.
    V2Unit,
}

/// Whether `public` joins a tenant path as an extension schema.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicRule {
    /// Engine v1 tenants and the app's pools for them; an engine v2 tenant
    /// is judged as [`Self::LikeAnyOther`].
    Admit,
    /// Judged like any other schema: only with no objects of its own (8.2).
    LikeAnyOther,
}

#[cfg(feature = "postgres")]
impl FallThrough {
    fn public_rule(self) -> PublicRule {
        if self == Self::V2Unit {
            PublicRule::LikeAnyOther
        } else {
            PublicRule::Admit
        }
    }
}

/// [`TenantSearchPath::open`] through a one-connection registry pool.
#[cfg(feature = "postgres")]
pub(crate) async fn probe_path(
    registry_url: &str,
    schema: &str,
    check: FallThrough,
    acquire_timeout: std::time::Duration,
) -> Result<TenantSearchPath, TenancyError> {
    let probe = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(acquire_timeout)
        .connect(registry_url)
        .await?;
    let opened = TenantSearchPath::open(&probe, schema, check, acquire_timeout).await;
    probe.close().await;
    opened
}

/// `CREATE SCHEMA` for a tenant once its name passes the checks; `false` if it existed.
#[cfg(feature = "postgres")]
pub(crate) async fn create_tenant_schema(
    pg: &PgPool,
    schema: &super::SchemaName,
    timeout: std::time::Duration,
) -> Result<bool, TenancyError> {
    TenantSearchPath::open(pg, schema.as_str(), FallThrough::BeforeCreate, timeout).await?;
    let sql = schema.create_sql();
    match crate::sql::audited::query(sql).execute(pg).await {
        Ok(_) => Ok(true),
        // duplicate_schema, or a concurrent create's unique_violation.
        Err(sqlx::Error::Database(e))
            if e.code().as_deref() == Some("42P06")
                || (e.code().as_deref() == Some("23505")
                    && e.constraint() == Some("pg_namespace_nspname_index")) =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// A short-lived pool of at most `max` connections to the registry
/// server, scoped to `schema`. For migrations and manage commands.
///
/// `search_path` is a `SET` on connect, not a startup option, which
/// PgBouncer's transaction mode refuses; the pool is tagged so
/// [`crate::sql::Pool::scope_key`] still tells schemas apart.
#[cfg(feature = "postgres")]
pub(crate) async fn connect_schema_scoped(
    registry_url: &str,
    schema: &str,
    max: u32,
    check: FallThrough,
    acquire_timeout: std::time::Duration,
) -> Result<PgPool, TenancyError> {
    let path = probe_path(registry_url, schema, check, acquire_timeout).await?;
    let options = PgPoolOptions::new().max_connections(max);
    path.connect(registry_url.parse()?, options, None, Apply::OnConnect)
        .await
}

/// How [`TenantSearchPath::connect`] puts a connection on its path.
#[cfg(feature = "postgres")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Apply {
    /// A `search_path` startup option: no round trip per connection.
    Startup,
    /// A `SET` after connect, which PgBouncer's transaction mode accepts.
    OnConnect,
}

/// Options of a schema-mode tenant pool.
#[cfg(feature = "postgres")]
pub(crate) fn scoped_pool_options(config: &TenantPoolsConfig, max: u32) -> PgPoolOptions {
    // Min 0: these are cached and all point at the registry server, so
    // warm connections per tenant would make caching them expensive.
    tenant_pool_options(config, max, 0)
}

/// The one place a tenant pool's options are made, so none skips
/// `checkout_check`.
pub(crate) fn tenant_pool_options<DB: Database>(
    config: &TenantPoolsConfig,
    max: u32,
    min: u32,
) -> crate::sql::DbPoolOptions<DB> {
    let mut opts = crate::sql::DbPoolOptions::<DB>::new()
        .max_connections(max)
        .min_connections(min)
        .acquire_timeout(config.database_pool_acquire_timeout);
    if let Some(idle) = config.database_pool_idle_timeout {
        opts = opts.idle_timeout(idle);
    }
    if let Some(lifetime) = config.database_pool_max_lifetime {
        opts = opts.max_lifetime(lifetime);
    }
    crate::sql::checkout_check(opts, &crate::sql::pool_tuning())
}

/// Build a single database-mode tenant pool with the timeout /
/// keepalive / lifetime settings from `config`, for every backend.
/// A SQLite file is opened, never created: only provisioning makes one.
///
/// # Errors
/// [`TenancyError::DatabaseMissing`] for a SQLite file that is not there.
pub(crate) async fn build_database_pool<DB: TenantDb>(
    slug: &str,
    url: &str,
    config: &TenantPoolsConfig,
    min: u32,
) -> Result<crate::sql::DbPool<DB>, TenancyError> {
    let opts = tenant_pool_options::<DB>(config, config.database_pool_max_connections, min);
    let url = sqlite_without_create(url);
    let pool = match opts.connect_with(DB::connect_options(&url)?).await {
        Ok(pool) => pool,
        Err(e) => return Err(missing_sqlite_file(slug, &url, e)),
    };
    crate::sql::tag_tenant_database(&DB::into_pool(pool.clone()));
    Ok(pool)
}

/// `e`, from opening `url`, as [`TenancyError::DatabaseMissing`] when it is
/// SQLite's "cannot open" (code 14) and the file is not there.
pub(super) fn missing_sqlite_file(slug: &str, url: &str, e: sqlx::Error) -> TenancyError {
    let cannot_open = matches!(&e, sqlx::Error::Database(d)
        if d.code().and_then(|c| c.parse::<i32>().ok()).is_some_and(|c| c & 0xff == 14));
    if cannot_open && sqlite_file_missing(url) {
        return TenancyError::DatabaseMissing {
            slug: slug.to_owned(),
        };
    }
    TenancyError::from(e)
}

/// Whether `url` names a SQLite file that is not there; never for an
/// in-memory database or another backend.
pub(super) fn sqlite_file_missing(url: &str) -> bool {
    #[cfg(feature = "sqlite")]
    if names_sqlite_file(url) {
        return url
            .parse::<sqlx::sqlite::SqliteConnectOptions>()
            .is_ok_and(|o| !super::provision::sqlite_file(o.get_filename()).exists());
    }
    let _ = url;
    false
}

/// Whether `url` is a SQLite URL of a file, not of an in-memory database.
fn names_sqlite_file(url: &str) -> bool {
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    base.starts_with("sqlite:")
        && !base.contains(":memory:")
        && !query.split('&').any(|p| p == "mode=memory")
}

/// A SQLite `url` with its `mode=` replaced by `rw`: open an existing file,
/// never make one. An in-memory database, or another backend's URL, is left
/// as it is.
pub(super) fn sqlite_without_create(url: &str) -> String {
    if !names_sqlite_file(url) {
        return url.to_owned();
    }
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let mut params: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("mode="))
        .collect();
    params.push("mode=rw");
    format!("{base}?{}", params.join("&"))
}

#[cfg(test)]
mod sqlite_without_create_tests {
    use super::sqlite_without_create;

    #[test]
    fn any_mode_becomes_rw() {
        assert_eq!(
            sqlite_without_create("sqlite://a.db"),
            "sqlite://a.db?mode=rw"
        );
        assert_eq!(
            sqlite_without_create("sqlite://a.db?mode=rwc&journal_mode=wal"),
            "sqlite://a.db?journal_mode=wal&mode=rw"
        );
    }

    #[test]
    fn memory_databases_and_other_backends_keep_their_url() {
        for url in [
            "sqlite::memory:",
            "sqlite:file:t?mode=memory&cache=shared",
            "postgres://u@h/db?sslmode=require",
            "mysql://u@h/db",
        ] {
            assert_eq!(sqlite_without_create(url), url);
        }
    }
}

/// The `application_name` a tenant's PG pool connects with. A purge ends
/// only sessions carrying it. The id keeps it under PG's 63 bytes.
pub(crate) fn tenant_session_tag(org_id: i64) -> String {
    format!("rustango-tenant:{org_id}")
}

/// `url` with `org`'s session tag, as every tenant connection carries it.
pub(crate) fn tag_org_url<'a>(org: &Org, url: &'a str) -> std::borrow::Cow<'a, str> {
    let tag = org.id.get().map(|id| tenant_session_tag(*id));
    tag_postgres_url(url, tag.as_deref())
}

/// Add `application_name=<tag>` to a Postgres URL: a startup parameter, not
/// a session `SET`, so it never leaks. Last in the query, so it wins.
fn tag_postgres_url<'a>(url: &'a str, tag: Option<&str>) -> std::borrow::Cow<'a, str> {
    let pg = BackendKind::of_url(url) == Some(BackendKind::Postgres);
    match tag {
        Some(tag) if pg => {
            let sep = if url.contains('?') { '&' } else { '?' };
            std::borrow::Cow::Owned(format!("{url}{sep}application_name={tag}"))
        }
        _ => std::borrow::Cow::Borrowed(url),
    }
}

/// Provisioning a database-mode SQLite tenant against a URL
/// like `sqlite:///var/data/<slug>.db` failed because the generic
/// `PoolOptions<DB>::connect` path has no hook to set
/// `SqliteConnectOptions::create_if_missing(true)`. Operators had to
/// append `?mode=rwc` manually to every tenant URL.
///
/// Fix in URL space: append `?mode=rwc` (or `&mode=rwc` if other
/// params already present) when the URL is a SQLite file path and
/// has no explicit `mode=` setting. sqlx-sqlite honors this exactly
/// like `create_if_missing(true)`. `:memory:`, URIs that already
/// pin `mode=`, and non-SQLite URLs pass through unchanged.
#[cfg(feature = "sqlite")]
pub(crate) fn ensure_sqlite_creates(url: &str) -> std::borrow::Cow<'_, str> {
    // SQLite scheme is `sqlite:` or `sqlite://`; PG is `postgres:`/
    // `postgresql:`; MySQL is `mysql:`/`mariadb:`. Match strictly so
    // we don't accidentally rewrite a non-SQLite URL that happens to
    // contain "sqlite" in a password.
    if !(url.starts_with("sqlite:") || url.starts_with("sqlite://")) {
        return std::borrow::Cow::Borrowed(url);
    }
    // In-memory DB has no file to create; sqlx accepts it directly.
    if url.contains(":memory:") {
        return std::borrow::Cow::Borrowed(url);
    }
    // Honor an operator-supplied `mode=` query param verbatim.
    // Match against `?mode=` or `&mode=` so we don't trigger on
    // adjacent params like `journal_mode=wal`.
    if url.contains("?mode=") || url.contains("&mode=") {
        return std::borrow::Cow::Borrowed(url);
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    std::borrow::Cow::Owned(format!("{url}{sep}mode=rwc"))
}

#[cfg(test)]
mod tag_postgres_url_tests {
    use super::tag_postgres_url;

    #[test]
    fn tags_only_postgres_urls() {
        assert_eq!(
            tag_postgres_url("postgres://h/db?sslmode=require", Some("t")),
            "postgres://h/db?sslmode=require&application_name=t"
        );
        assert_eq!(
            tag_postgres_url("postgresql://h/db", Some("t")),
            "postgresql://h/db?application_name=t"
        );
        assert_eq!(
            tag_postgres_url("PostgreSQL://h/db", Some("t")),
            "PostgreSQL://h/db?application_name=t"
        );
        assert_eq!(tag_postgres_url("mysql://h/db", Some("t")), "mysql://h/db");
        assert_eq!(tag_postgres_url("postgres://h/db", None), "postgres://h/db");
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod ensure_sqlite_creates_tests {
    use super::ensure_sqlite_creates;

    #[test]
    fn appends_mode_rwc_to_bare_sqlite_path() {
        let out = ensure_sqlite_creates("sqlite:///var/data/x.db");
        assert_eq!(&*out, "sqlite:///var/data/x.db?mode=rwc");
    }

    #[test]
    fn appends_with_ampersand_when_other_params_present() {
        let out = ensure_sqlite_creates("sqlite:///x.db?journal_mode=wal");
        assert_eq!(&*out, "sqlite:///x.db?journal_mode=wal&mode=rwc");
    }

    #[test]
    fn passes_explicit_mode_unchanged() {
        let out = ensure_sqlite_creates("sqlite:///x.db?mode=ro");
        assert_eq!(&*out, "sqlite:///x.db?mode=ro");
    }

    #[test]
    fn passes_memory_url_unchanged() {
        let out = ensure_sqlite_creates("sqlite::memory:");
        assert_eq!(&*out, "sqlite::memory:");
    }

    #[test]
    fn passes_non_sqlite_url_unchanged() {
        let out = ensure_sqlite_creates("postgres://u@h/db");
        assert_eq!(&*out, "postgres://u@h/db");
        let out = ensure_sqlite_creates("mysql://u@h/db");
        assert_eq!(&*out, "mysql://u@h/db");
    }
}

/// The [`ResetFn`] for schema-mode Postgres connections. On failure the
/// connection is closed rather than returned, so a dirty one can never
/// be reused.
#[cfg(feature = "postgres")]
fn reset_pg_search_path(
    conn: &mut crate::sql::DbConn<sqlx::Postgres>,
) -> futures_util::future::BoxFuture<'_, bool> {
    Box::pin(run_reset(conn, "RESET search_path"))
}

/// Run `reset` on a released connection; `false` when that fails.
#[cfg(feature = "postgres")]
async fn run_reset(conn: &mut crate::sql::DbConn<sqlx::Postgres>, reset: &'static str) -> bool {
    match sqlx::query(reset).execute(conn).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(
                target: "rustango::tenancy::pools",
                %error,
                reset,
                "could not reset a connection on release; closing it rather than \
                 returning it to its pool",
            );
            false
        }
    }
}

/// The reset of a registry connection a tenant borrowed: it goes back to the
/// shared pool, so nothing of the tenant's session may stay. `DISCARD ALL`
/// drops temp tables, `SET`s and `SET ROLE`, advisory locks and prepared
/// statements in the one round trip `RESET search_path` took.
#[cfg(feature = "postgres")]
fn reset_pg_registry_conn(
    conn: &mut crate::sql::DbConn<sqlx::Postgres>,
) -> futures_util::future::BoxFuture<'_, bool> {
    Box::pin(async move {
        // sqlx's own cache must forget the statements `DISCARD ALL` drops.
        match conn
            .tracked(|c| Box::pin(sqlx::Connection::clear_cached_statements(c)))
            .await
        {
            Ok(()) => run_reset(conn, "DISCARD ALL").await,
            Err(error) => {
                tracing::warn!(
                    target: "rustango::tenancy::pools",
                    %error,
                    "could not drop a tenant's prepared statements on release; closing the \
                     connection rather than returning it to its pool",
                );
                false
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tenant pools connect with the registry's MySQL options (collation included).
    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_tenant_pools_get_the_connection_collation() {
        let o = <sqlx::MySql as TenantDb>::connect_options("mysql://u@h/d").unwrap();
        assert_eq!(o.get_collation(), Some("utf8mb4_unicode_ci"));
    }

    /// A SQLite registry opens through the framework: a missing file is
    /// created, the journal is WAL and the pool takes `[database]` tuning.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_sqlite_registry_gets_the_framework_setup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("registry.db");
        let url = format!("sqlite:{}", file.display());
        // First call wins, and under `cargo test` another test may win
        // without a size; either way the tuning is sealed from here on.
        let mut tuning = crate::sql::PoolTuning::default();
        tuning.max_connections = Some(3);
        crate::sql::configure_pools(tuning);
        let want = crate::sql::pool_tuning()
            .max_connections
            .unwrap_or_else(|| crate::sql::SqlitePoolOptions::new().get_max_connections());
        let pool = <sqlx::Sqlite as TenantDb>::connect_registry(&url)
            .await
            .expect("a missing registry file is created");
        assert!(file.exists());
        let (mode,): (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(
            pool.options().get_max_connections(),
            want,
            "[database] pool size"
        );
    }

    /// Cold pool builds past the per-minute budget fail with `PoolBusy`;
    /// cached tenants and builds under the budget are untouched.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn cold_builds_past_the_budget_are_refused() {
        for (budget, built) in [(2, 2), (0, 3)] {
            let registry = crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy");
            let pools = TenantPools::new(registry).config(TenantPoolsConfig {
                max_cached_database_pools: 1,
                max_pool_builds_per_minute: budget,
                ..TenantPoolsConfig::default()
            });
            let org = |slug: &str| {
                crate::testkit::org_with(|o| {
                    o.slug = slug.into();
                    o.backend_kind = BackendKind::Sqlite;
                    o.database_url = Some("sqlite::memory:".into());
                })
            };
            let mut ok = 0;
            for slug in ["a", "b", "c"] {
                match pools.database_pool_for_org(&org(slug)).await {
                    Ok(_) => ok += 1,
                    Err(e) => assert!(matches!(e, TenancyError::PoolBusy), "{e}"),
                }
            }
            assert_eq!(ok, built, "budget {budget}");
            // A cached tenant needs no build.
            if budget > 0 {
                assert!(pools.database_pool_for_org(&org("b")).await.is_ok());
            }
        }
    }

    /// Requests that spend the default budget leave the job workers theirs;
    /// a limit someone set stays one total.
    #[tokio::test]
    async fn requests_do_not_spend_the_workers_builds() {
        for (config, workers_go_on) in [
            (TenantPoolsConfig::default(), true),
            (
                TenantPoolsConfig::default().with_max_pool_builds_per_minute(5),
                false,
            ),
        ] {
            let gate = BuildGate::new(&config);
            let mut n = 0;
            while gate.admit(BuildFor::Requests).await.is_ok() {
                n += 1;
                assert!(n < 2000, "the requests' limit still holds");
            }
            assert!(n >= config.max_pool_builds_per_minute);
            assert_eq!(
                gate.admit(BuildFor::Background).await.is_ok(),
                workers_go_on
            );
        }
    }

    /// Only `max_concurrent_pool_builds` builds run at once.
    #[tokio::test]
    async fn concurrent_builds_wait_for_a_slot() {
        let gate = BuildGate::new(&TenantPoolsConfig {
            max_concurrent_pool_builds: 1,
            database_pool_acquire_timeout: std::time::Duration::from_millis(50),
            ..TenantPoolsConfig::default()
        });
        let held = gate.admit(BuildFor::Requests).await.expect("first slot");
        assert!(matches!(
            gate.admit(BuildFor::Requests).await,
            Err(TenancyError::PoolBusy)
        ));
        drop(held);
        assert!(
            gate.admit(BuildFor::Requests).await.is_ok(),
            "slot back after the build"
        );
    }

    /// A watcher whose runtime ends hands the maintenance read back to
    /// `background_pool`, so the gate never goes stale.
    #[cfg(feature = "sqlite")]
    #[test]
    fn a_dead_watcher_clears_its_flag() {
        let rt = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let pools = rt().block_on(async {
            let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
                .await
                .unwrap();
            let pools = Arc::new(TenantPools::new(registry));
            pools.watch_maintenance();
            tokio::task::yield_now().await;
            assert!(pools.watching_maintenance.load(Ordering::Acquire));
            pools
        });
        assert!(
            !pools.watching_maintenance.load(Ordering::Acquire),
            "the watcher's runtime ended but the flag says it runs"
        );
    }

    /// Every public tenant accessor refuses a tenant parked in maintenance.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn every_tenant_accessor_refuses_a_parked_tenant() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pools = TenantPools::new(registry);
        std::fs::File::create(dir.path().join("t.db")).unwrap();
        let org = crate::testkit::org_with(|o| {
            o.slug = "parked".into();
            o.backend_kind = BackendKind::Sqlite;
            o.database_url = Some(format!(
                "sqlite:{}?mode=rwc",
                dir.path().join("t.db").display()
            ));
        });
        pools
            .scoped_pool(&org)
            .await
            .expect("served before it is parked");
        pools.set_maintenance([("parked".to_owned(), None)]);
        let parked = |r: Result<(), TenancyError>, what: &str| {
            assert!(
                matches!(r, Err(TenancyError::Maintenance { .. })),
                "{what}: {r:?}"
            );
        };
        parked(pools.scoped_pool(&org).await.map(drop), "scoped_pool");
        parked(pools.acquire(&org).await.map(drop), "acquire");
        parked(pools.ddl_pool(&org).await.map(drop), "ddl_pool");
    }

    /// A tenant with no `database_url` opens `url_template`'s, and one on
    /// another backend is refused before any URL is opened.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn url_template_and_backend_check() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let template = format!("sqlite:{}/{{slug}}.db?mode=rwc", dir.path().display());
        let pools = TenantPools::new(registry.clone()).url_template(template);
        let org = crate::testkit::org_with(|o| {
            o.slug = "tpl".into();
            o.backend_kind = BackendKind::Sqlite;
        });
        std::fs::File::create(dir.path().join("tpl.db")).unwrap();
        pools.scoped_pool(&org).await.expect("templated pool");
        assert!(matches!(
            TenantPools::new(registry).scoped_pool(&org).await,
            Err(TenancyError::MissingDatabaseUrl { .. })
        ));
        let pg = crate::testkit::org_with(|o| {
            o.slug = "pg".into();
            o.database_url = Some("postgres://u@h/d".into());
        });
        assert!(matches!(
            pools.scoped_pool(&pg).await,
            Err(TenancyError::BackendMismatch { .. })
        ));
    }

    /// A tenant pool never creates a missing SQLite file, a `mode=rwc` URL's
    /// or template's included: a purged tenant gets no new empty database.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_tenant_pool_never_creates_a_missing_sqlite_file() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let template = format!("sqlite:{}/{{slug}}.db?mode=rwc", dir.path().display());
        let pools = TenantPools::new(registry).url_template(template);
        let gone = |slug: &str, url: Option<String>| {
            crate::testkit::org_with(|o| {
                o.slug = slug.into();
                o.backend_kind = BackendKind::Sqlite;
                o.database_url = url;
            })
        };
        let own = gone(
            "own",
            Some(format!(
                "sqlite:{}?mode=rwc",
                dir.path().join("own.db").display()
            )),
        );
        let tpl = gone("tpl", None);
        for org in [&own, &tpl] {
            let missing = |r: Result<(), TenancyError>, what: &str| {
                assert!(
                    matches!(&r, Err(TenancyError::DatabaseMissing { slug }) if *slug == org.slug),
                    "{what} of `{}`: {r:?}",
                    org.slug
                );
            };
            missing(pools.scoped_pool(org).await.map(drop), "scoped_pool");
            missing(
                pools.background_pool(org).await.map(drop),
                "background_pool",
            );
            assert!(pools.operator_pool_dyn(org).await.is_err(), "operator pool");
            use super::TenantPoolInvalidator as _;
            assert!(pools.probe_tenant(org).await.unwrap().is_err(), "probe");
            let file = dir.path().join(format!("{}.db", org.slug));
            assert!(!file.exists(), "a tenant pool created {}", file.display());
        }
    }

    /// A tenant purged and re-created under its slug by another process gets
    /// a new pool: the old one still holds the deleted file open.
    // Unix only: Windows cannot delete an open file, so the case never arises there.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn a_re_created_tenant_never_gets_the_old_tenants_pool() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let template = format!("sqlite:{}/{{slug}}.db", dir.path().display());
        let pools = TenantPools::new(registry).url_template(template);
        let org = |id: i64| {
            crate::testkit::org_with(|o| {
                o.id = crate::sql::Auto::Set(id);
                o.slug = "reused".into();
                o.backend_kind = BackendKind::Sqlite;
            })
        };
        let file = dir.path().join("reused.db");
        std::fs::File::create(&file).unwrap();
        let old = pools.scoped_pool(&org(1)).await.unwrap();
        crate::sql::raw_execute_pool("CREATE TABLE secret (v TEXT)", Vec::new(), &old)
            .await
            .unwrap();
        // `purge-tenant` and `create-tenant` in another process.
        std::fs::remove_file(&file).unwrap();
        std::fs::File::create(&file).unwrap();
        let new = pools.scoped_pool(&org(2)).await.unwrap();
        let tables: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
            .fetch_one(new.as_sqlite().unwrap())
            .await
            .unwrap();
        assert_eq!(tables, 0, "the new tenant reads the purged tenant's file");
    }

    /// Counts lookups and parks each one briefly, so concurrent misses overlap.
    #[cfg(feature = "sqlite")]
    struct CountingSecrets(Arc<std::sync::atomic::AtomicUsize>);

    #[cfg(feature = "sqlite")]
    #[async_trait::async_trait]
    impl SecretsResolver for CountingSecrets {
        async fn resolve(&self, r: &str) -> Result<String, super::super::secrets::SecretsError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if r == "fail" {
                return Err(super::super::secrets::SecretsError::NotFound(r.to_owned()));
            }
            Ok(r.to_owned())
        }
    }

    /// Lets a lookup through only once `n` of them run at the same time.
    #[cfg(feature = "sqlite")]
    struct BarrierSecrets(Arc<tokio::sync::Barrier>);

    #[cfg(feature = "sqlite")]
    #[async_trait::async_trait]
    impl SecretsResolver for BarrierSecrets {
        async fn resolve(&self, r: &str) -> Result<String, super::super::secrets::SecretsError> {
            self.0.wait().await;
            Ok(r.to_owned())
        }
    }

    /// A tenant whose secret lookup fails.
    #[cfg(feature = "sqlite")]
    fn failing_sqlite_org() -> Org {
        let mut o = cold_sqlite_org();
        o.database_url = Some("fail".into());
        o
    }

    /// Waiters get the first build's error instead of each retrying in turn.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_failed_cold_build_fails_every_waiter_once() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::with_secrets(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
            CountingSecrets(n.clone()),
        );
        let org = failing_sqlite_org();
        let got =
            futures_util::future::join_all((0..32).map(|_| pools.pool_for_database_mode(&org)))
                .await;
        assert!(got.iter().all(Result::is_err));
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "one build for 32 failing requests"
        );
        // The failure is not cached: the next request tries again.
        assert!(pools.pool_for_database_mode(&org).await.is_err());
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    /// With caching off there is nothing to share, so builds run side by side.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn with_caching_off_cold_builds_run_in_parallel() {
        let config = TenantPoolsConfig {
            max_cached_database_pools: 0,
            ..TenantPoolsConfig::default()
        };
        let org = cold_sqlite_org();
        let tenant = TenantPools::<sqlx::Sqlite>::with_secrets(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
            BarrierSecrets(Arc::new(tokio::sync::Barrier::new(4))),
        )
        .config(config);
        let all =
            futures_util::future::join_all((0..4).map(|_| tenant.pool_for_database_mode(&org)));
        tokio::time::timeout(std::time::Duration::from_secs(5), all)
            .await
            .expect("cap 0 builds must not wait for each other");
    }

    /// Every backend's pools take the login secrets, not only Postgres'.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn login_secrets_reach_pools_on_every_backend() {
        use super::super::logins::{LoginDeriver, LoginGeneration, LoginScope};
        let d = LoginDeriver::new(
            crate::auth::signed_cookie::SessionSecret::from_bytes(vec![9; 32]),
            None,
        );
        let pools = TenantPools::<sqlx::Sqlite>::new(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        )
        .login_secrets(d.clone());
        let scope = LoginScope::schema("app", "acme").unwrap();
        assert_eq!(
            pools
                .deriver()
                .unwrap()
                .login_for(&scope, LoginGeneration::ZERO),
            d.login_for(&scope, LoginGeneration::ZERO)
        );
    }

    /// A fleet of shared logins never reads the login secret; a derived
    /// login without one is refused, typed, and gets its password with one.
    #[cfg(all(feature = "sqlite", feature = "postgres"))]
    #[tokio::test]
    async fn only_derived_logins_read_the_secret() {
        use super::super::logins::{LoginDeriver, LoginError, SecretError};
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::sql::SqlitePool::connect(&format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("r.db").display()
        ))
        .await
        .unwrap();
        let mut pools =
            TenantPools::<sqlx::Sqlite>::new(registry).url_template("postgres://h/{slug}");
        // A derived login is held to its record, so the registry has the table.
        crate::testkit::migrate_framework(&pools.registry_pool())
            .await
            .unwrap();
        pools.secrets_for_logins = Arc::new(LoginSecrets {
            id: u64::MAX,
            deriver: std::sync::OnceLock::from(Err(SecretError::Missing)),
        });
        let mut shared = crate::core::tenant::Org::new("acme");
        shared.database_url = Some("postgres://app:pw@h/acme".into());
        assert_eq!(
            pools.resolved_database_url(&shared).await.unwrap(),
            "postgres://app:pw@h/acme"
        );
        let templated = crate::core::tenant::Org::new("beta");
        assert!(matches!(
            pools.resolved_database_url(&templated).await,
            Err(TenancyError::Login(LoginError::Secret(
                SecretError::Missing
            )))
        ));
        let pools = pools.login_secrets(LoginDeriver::new(
            crate::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]),
            None,
        ));
        let url = pools.resolved_database_url(&templated).await.unwrap();
        assert!(
            url.starts_with("postgres://rgo_t_"),
            "derived login filled in"
        );
        assert!(url.ends_with("@h/beta"), "only the login is filled in");
    }

    /// A derived login other than the one its record names is refused.
    #[cfg(all(feature = "sqlite", feature = "postgres"))]
    #[tokio::test]
    async fn a_derived_login_is_held_to_its_record() {
        use super::super::logins::LoginError;
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::sql::SqlitePool::connect(&format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("r.db").display()
        ))
        .await
        .unwrap();
        let pools = TenantPools::<sqlx::Sqlite>::new(registry)
            .url_template("postgres://h/{slug}")
            .login_secrets(super::super::logins::LoginDeriver::new(
                crate::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]),
                None,
            ));
        let reg = pools.registry_pool();
        crate::testkit::migrate_framework(&reg).await.unwrap();
        let record = |slug: &str, login: String| super::super::db_server::TenantDatabase {
            id: crate::sql::Auto::Unset,
            org_slug: slug.into(),
            org_id: None,
            server_name: "main".into(),
            database_name: slug.into(),
            login_name: Some(login),
            created: true,
            made_by_app: false,
            created_at: crate::sql::Auto::Unset,
        };
        let (beta, gamma) = (
            crate::core::tenant::Org::new("beta"),
            crate::core::tenant::Org::new("gamma"),
        );
        let super::super::logins::PoolLogin::Derived { login, .. } =
            pools.pool_login(&beta).await.unwrap()
        else {
            panic!("a template with no user is derived")
        };
        record("beta", login.name().to_owned())
            .insert(&reg)
            .await
            .unwrap();
        record("gamma", "rgo_t_adopted".into())
            .insert(&reg)
            .await
            .unwrap();
        assert!(pools.pool_login(&beta).await.is_ok(), "its own login");
        assert!(matches!(
            pools.pool_login(&gamma).await,
            Err(TenancyError::Login(LoginError::RecordMismatch { .. }))
        ));
    }

    /// A login rotation on another pod reaches this one as a source change.
    #[test]
    fn a_login_generation_bump_is_a_cache_miss() {
        let old = crate::core::tenant::Org::new("acme");
        let mut new = old.clone();
        new.login_generation = 1;
        let s = LoginSecrets::new(None);
        assert!(PoolSource::database(&old, &s) != PoolSource::database(&new, &s));
        assert!(PoolSource::schema(&old, "acme", &s) != PoolSource::schema(&new, "acme", &s));
        assert!(PoolSource::database(&old, &s) == PoolSource::database(&old.clone(), &s));
    }

    /// Another org row under the same slug is a miss, in either mode.
    #[test]
    fn another_org_under_the_slug_is_a_cache_miss() {
        let old = crate::testkit::org_with(|o| o.id = crate::sql::Auto::Set(1));
        let mut new = old.clone();
        new.id = crate::sql::Auto::Set(2);
        let s = LoginSecrets::new(None);
        assert!(PoolSource::database(&old, &s) != PoolSource::database(&new, &s));
        assert!(PoolSource::schema(&old, "acme", &s) != PoolSource::schema(&new, "acme", &s));
    }

    /// Pools built on other login secrets are a miss, read or not.
    #[test]
    fn other_login_secrets_are_a_cache_miss() {
        let org = crate::core::tenant::Org::new("acme");
        let (a, b) = (LoginSecrets::new(None), LoginSecrets::new(None));
        assert!(PoolSource::database(&org, &a) != PoolSource::database(&org, &b));
        assert!(PoolSource::schema(&org, "acme", &a) != PoolSource::schema(&org, "acme", &b));
    }

    /// A flight dropped mid-build leaves no entry behind.
    #[tokio::test]
    async fn abandoned_flights_are_pruned() {
        let flights = SingleFlight::<u32>::default();
        let source = PoolSource::Database {
            url: None,
            login: LoginFingerprint {
                org: None,
                generation: 0,
                secrets: 0,
            },
        };
        for slug in ["a", "b", "c", "d"] {
            let pending = flights.run(slug, &source, std::future::pending());
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(5), pending)
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            flights.run("e", &source, async { Ok(1) }).await.ok(),
            Some(1)
        );
        assert_eq!(flights.len(), 0, "dead and finished flights are dropped");
    }

    #[cfg(feature = "sqlite")]
    fn cold_sqlite_org() -> Org {
        crate::testkit::org_with(|o| {
            o.slug = "cold".into();
            o.storage_mode = crate::core::tenant::StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some("sqlite::memory:".into());
        })
    }

    /// A cold tenant hit by many requests at once resolves and connects once.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_cold_tenant_builds_its_pool_once() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::with_secrets(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
            CountingSecrets(n.clone()),
        );
        let org = cold_sqlite_org();
        let got =
            futures_util::future::join_all((0..32).map(|_| pools.pool_for_database_mode(&org)))
                .await;
        assert!(got.iter().all(Result::is_ok));
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "one build for 32 cold requests"
        );
    }

    /// An expired entry is a miss: mid-rotation the pool is rebuilt.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_expired_pool_is_rebuilt() {
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::new(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        );
        let org = cold_sqlite_org();
        let first = pools.pool_for_database_mode(&org).await.unwrap();
        let again = pools.pool_for_database_mode(&org).await.unwrap();
        assert!(Arc::ptr_eq(&first, &again), "a live entry is a hit");
        if let Some(entry) = pools.cache.write().await.get_mut("cold") {
            entry.expires = Some(std::time::Instant::now());
        }
        let rebuilt = pools.pool_for_database_mode(&org).await.unwrap();
        assert!(
            !Arc::ptr_eq(&first, &rebuilt),
            "an expired entry is rebuilt"
        );
    }

    /// Holds the lookup of a URL naming `old`, so a second build overlaps it.
    #[cfg(feature = "sqlite")]
    struct SlowOldSecrets;

    #[cfg(feature = "sqlite")]
    #[async_trait::async_trait]
    impl SecretsResolver for SlowOldSecrets {
        async fn resolve(&self, r: &str) -> Result<String, super::super::secrets::SecretsError> {
            if r.contains("old") {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(r.to_owned())
        }
    }

    /// The same slug before and after a move to another database file.
    #[cfg(feature = "sqlite")]
    fn moved_sqlite_orgs(dir: &std::path::Path) -> (Org, Org, String, String) {
        let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (old, new) = (file("old.db"), file("new.db"));
        // Provisioned: a tenant pool never creates its file.
        for path in [&old, &new] {
            std::fs::File::create(path).unwrap();
        }
        let org = |path: &str| {
            let mut o = cold_sqlite_org();
            o.slug = "moved".into();
            o.database_url = Some(format!("sqlite:{path}?mode=rwc"));
            o
        };
        (org(&old), org(&new), old, new)
    }

    #[cfg(feature = "sqlite")]
    fn sqlite_file(pool: &crate::sql::SqlitePool) -> String {
        pool.connect_options()
            .get_filename()
            .to_string_lossy()
            .into_owned()
    }

    /// A request for a moved tenant never joins a build for its old database.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_build_for_another_source_is_not_shared() {
        let dir = tempfile::tempdir().unwrap();
        let (old_org, new_org, old, new) = moved_sqlite_orgs(dir.path());
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::with_secrets(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
            SlowOldSecrets,
        );
        let late_new = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            pools.pool_for_database_mode(&new_org).await
        };
        let (a, b) = tokio::join!(pools.pool_for_database_mode(&old_org), late_new);
        assert_eq!(sqlite_file(&a.unwrap()), old);
        assert_eq!(sqlite_file(&b.unwrap()), new, "new org got the old pool");
    }

    /// Schema mode: a tenant moved to another schema builds its own
    /// pool instead of waiting on the old schema's connect.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_schema_build_for_another_schema_is_not_shared() {
        let (addr, accepted, server) = silent_pg_server().await;
        let pools = Arc::new(TenantPools::new(lazy_pg(addr)));
        let calls: Vec<_> = ["cold", "cold_v2"]
            .into_iter()
            .map(|schema| {
                let mut org = cold_schema_org();
                org.schema_name = Some(schema.into());
                let p = pools.clone();
                tokio::spawn(async move { p.scoped_pool(&org).await })
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while accepted.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let seen = accepted.load(Ordering::SeqCst);
        for c in calls {
            c.abort();
        }
        server.abort();
        assert_eq!(seen, 2, "two schemas opened {seen} connections");
    }

    /// Schema mode too: a server that never answers sees one connect,
    /// not one per waiting request.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_cold_schema_tenant_connects_once() {
        let (addr, accepted, server) = silent_pg_server().await;
        let pools = Arc::new(TenantPools::new(lazy_pg(addr)));
        let org = cold_schema_org();
        let calls: Vec<_> = (0..16)
            .map(|_| {
                let (p, o) = (pools.clone(), org.clone());
                tokio::spawn(async move { p.scoped_pool(&o).await })
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while accepted.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Grace for any extra connect a waiter would open.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let seen = accepted.load(Ordering::SeqCst);
        for c in calls {
            c.abort();
        }
        server.abort();
        assert_eq!(seen, 1, "16 cold requests opened {seen} connections");
    }

    /// Waiters behind a connect that times out fail with it, not one
    /// timeout after another.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_timed_out_schema_build_fails_every_waiter_together() {
        let (addr, _accepted, server) = silent_pg_server().await;
        let timeout = std::time::Duration::from_millis(300);
        let pools = Arc::new(TenantPools::new(lazy_pg(addr)).config(TenantPoolsConfig {
            database_pool_acquire_timeout: timeout,
            ..TenantPoolsConfig::default()
        }));
        let org = cold_schema_org();
        let start = std::time::Instant::now();
        let calls = (0..8).map(|_| {
            let (p, o) = (pools.clone(), org.clone());
            tokio::spawn(async move { p.scoped_pool(&o).await })
        });
        let got = futures_util::future::join_all(calls).await;
        let took = start.elapsed();
        server.abort();
        assert!(got.into_iter().all(|r| r.expect("task").is_err()));
        assert!(took < timeout * 3, "8 waiters took {took:?}");
    }

    /// A Postgres address that accepts connections and never answers.
    #[cfg(feature = "postgres")]
    async fn silent_pg_server() -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = accepted.clone();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                n.fetch_add(1, Ordering::SeqCst);
                held.push(sock);
            }
        });
        (addr, accepted, server)
    }

    #[cfg(feature = "postgres")]
    fn lazy_pg(addr: std::net::SocketAddr) -> PgPool {
        PgPoolOptions::new()
            .connect_lazy(&format!("postgres://u:p@{addr}/db"))
            .unwrap()
    }

    #[cfg(feature = "postgres")]
    fn cold_schema_org() -> Org {
        crate::testkit::org_with(|o| {
            o.slug = "cold".into();
            o.storage_mode = crate::core::tenant::StorageMode::Schema;
            o.schema_name = Some("cold".into());
        })
    }

    /// `new` is what the builder, CLI and console use, so it must resolve
    /// `env://` references, not hand them to the driver.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn new_resolves_env_references() {
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::new(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        );
        let path = std::env::var("PATH").expect("PATH");
        assert_eq!(pools.resolve_secret("env://PATH").await.unwrap(), path);
    }

    /// The near-cap warning fires on the crossing, not on every
    /// insert. A cache sitting at its cap inserts on every miss, so an
    /// unbounded warn there floods the log with the very message meant
    /// to be noticed.
    ///
    /// Asserts the latch rather than the log line: the state machine
    /// is what decides whether the warn repeats, and a test that
    /// captured one `warn!` would pass either way.
    #[test]
    fn the_near_cap_warning_latches_and_resets() {
        let latch = NearCapLatch::new("database");
        // Below the threshold: no warning.
        assert!(!latch.claim(7, 10), "70% is not near");

        // The crossing warns exactly once. Every insert after it, while
        // the cache stays full, must stay silent — this is the assertion
        // that fails against an unbounded warn.
        assert!(latch.claim(8, 10), "80% warns");
        assert!(!latch.claim(9, 10), "no repeat at 90%");
        assert!(!latch.claim(10, 10), "no repeat at cap");
        assert!(!latch.claim(10, 10), "still no repeat");

        // Falling back below re-arms it for the next genuine crossing.
        assert!(!latch.claim(3, 10), "back under: silent");
        assert!(latch.claim(9, 10), "second crossing warns");

        // `cap == 0` means caching is off; it must never warn.
        assert!(
            !NearCapLatch::new("database").claim(0, 0),
            "cap 0 must not warn"
        );
    }

    /// A near-empty schema cache must not re-arm the database cache's
    /// warning, or a full database cache warns on every miss.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn each_cache_has_its_own_near_cap_latch() {
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::new(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        );
        assert!(pools.database_near_cap.claim(60, 64), "database crosses");
        assert!(!pools.schema_near_cap.claim(5, 64), "schema is low");
        assert!(
            !pools.database_near_cap.claim(61, 64),
            "no repeat for database"
        );
        // And a full schema cache still gets its own warning.
        assert!(pools.schema_near_cap.claim(60, 64), "schema crosses");
    }

    /// The cold-path span must not stay entered across `.await`, or
    /// other work on the thread logs under this tenant.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_pool_init_span_does_not_leak_onto_other_tasks() {
        struct Parked(Arc<tokio::sync::Notify>);
        #[async_trait::async_trait]
        impl SecretsResolver for Parked {
            async fn resolve(
                &self,
                r: &str,
            ) -> Result<String, super::super::secrets::SecretsError> {
                self.0.notified().await;
                Err(super::super::secrets::SecretsError::NotFound(r.to_owned()))
            }
        }
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let gate = Arc::new(tokio::sync::Notify::new());
        let pools: TenantPools<sqlx::Sqlite> = TenantPools::with_secrets(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
            Parked(gate.clone()),
        );
        let org = crate::testkit::org_with(|o| {
            o.slug = "leaky".into();
            o.storage_mode = crate::core::tenant::StorageMode::Database;
            o.database_url = Some("ref".into());
        });
        let (res, ()) = tokio::join!(pools.pool_for_database_mode(&org), async {
            tokio::task::yield_now().await;
            tracing::info!(target: "rustango::tenancy::pools::tests", "other-task-event");
            gate.notify_one();
        });
        assert!(res.is_err());
        let out = buf.contents();
        let line = out
            .lines()
            .find(|l| l.contains("other-task-event"))
            .expect("logged");
        assert!(!line.contains("tenant_pool_init"), "span leaked: {line}");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn set_search_path_quotes_odd_schema_names() {
        let path = TenantSearchPath {
            schemas: vec!["a\"b c\\d\x0Be".into(), "ext".into()],
        };
        assert_eq!(
            path.set_sql(),
            "SET search_path TO \"a\"\"b c\\d\x0Be\", \"ext\""
        );
        assert!(path.startup_option().is_err(), "a vertical tab passed");
        let path = TenantSearchPath {
            schemas: vec!["a\"b c\\d".into(), "ext".into()],
        };
        // Left to sqlx to escape: escaped here too, PG would read a backslash.
        assert_eq!(path.startup_option().unwrap(), "\"a\"\"b c\\d\", \"ext\"");
    }

    /// The default schema-mode budget is 64; with a 10-connection registry
    /// pool it fits a stock Postgres (100, less 3 superuser slots).
    #[cfg(feature = "postgres")]
    #[test]
    fn default_scoped_budget_fits_a_stock_postgres() {
        let c = TenantPoolsConfig::default();
        assert_eq!(c.scoped_connection_budget(), 64);
        assert_eq!(over_budget(&c, 10, 97), None);
        let big = TenantPoolsConfig {
            schema_tenant_roles: false,
            ..TenantPoolsConfig::default()
        };
        let msg = over_budget(&big, 10, 40).expect("over");
        assert!(
            msg.contains("74 connections") && !msg.contains("= 0"),
            "{msg}"
        );
    }

    /// A setting fills in a cap left at its default; app code wins otherwise.
    #[cfg(all(feature = "config", feature = "manage"))]
    #[test]
    fn settings_fill_the_caps_code_left_alone() {
        use std::num::{NonZeroU32, NonZeroUsize};
        let s = crate::config::TenancySettings::default()
            .with_max_cached_database_pools(NonZeroUsize::new(200))
            .with_database_pool_max_connections(NonZeroU32::new(4))
            .with_max_cached_scoped_pools(NonZeroUsize::new(30))
            .with_scoped_pool_max_connections(NonZeroU32::new(5));
        let caps = |c: &TenantPoolsConfig| {
            (
                c.max_cached_database_pools,
                c.database_pool_max_connections,
                c.max_cached_scoped_pools,
                c.scoped_pool_max_connections,
            )
        };
        let c = TenantPoolsConfig::default().with_settings(&s);
        assert_eq!(caps(&c), (200, 4, 30, 5));
        let code = TenantPoolsConfig {
            max_cached_database_pools: 9,
            ..TenantPoolsConfig::default()
        };
        assert_eq!(caps(&code.with_settings(&s)), (9, 4, 30, 5));
        let unset = TenantPoolsConfig::default().with_settings(&Default::default());
        assert_eq!(caps(&unset), caps(&TenantPoolsConfig::default()));
    }

    #[test]
    fn config_defaults_are_sane() {
        let c = TenantPoolsConfig::default();
        assert!(c.max_cached_database_pools >= 16);
        assert!(c.database_pool_max_connections >= 1);
    }

    // Guard the pool-timeout fields'
    // backward-compatible defaults. Pre-warm must default off so
    // upgrading apps don't add boot-time latency surprise; min
    // connections must default 0 so existing pools don't get
    // chatty against tiny PG instances; acquire timeout must be
    // a non-trivial duration so apps don't see PoolTimedOut on
    // a slow first connect.
    #[test]
    fn config_pool_timeout_defaults_preserve_pre_0_27_7_behavior() {
        let c = TenantPoolsConfig::default();
        assert!(!c.prewarm_active_tenants);
        assert_eq!(c.database_pool_min_connections, 0);
        assert!(c.database_pool_acquire_timeout >= std::time::Duration::from_secs(5));
        assert!(c.database_pool_idle_timeout.is_some());
        assert!(c.database_pool_max_lifetime.is_some());
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn prewarm_report_zeroed_default() {
        let r = PrewarmReport::default();
        assert_eq!(r.total_active, 0);
        assert_eq!(r.warmed, 0);
        assert_eq!(r.failed, 0);
        assert_eq!(r.skipped_cap, 0);
    }
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
#[path = "pools_login_live_tests.rs"]
mod login_live_tests;
