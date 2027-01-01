//! rustango's connection pool: sqlx's drivers, one generic pool for every
//! backend.
//!
//! sqlx's own pool pings each connection when it goes back, which doubles
//! the round trips of every query. This one returns a connection as it is,
//! and keeps it safe another way: a connection whose query was dropped while
//! the driver was mid-exchange is closed, never reused; one left between
//! rows of a result is pinged (which drains it) before it goes back.
//!
//! In the per-core serve mode a large enough pool works in slices, one per
//! core and one for the main runtime. A connection is used only by the slice
//! that opened it; the right to have one (a slot) moves between slices.
//!
//! ```no_run
//! # #[cfg(feature = "postgres")]
//! # async fn f(url: &str) -> Result<(), Box<dyn std::error::Error>> {
//! use rustango::sql::sqlx;
//! use rustango::sql::{PgPool, PgPoolOptions};
//!
//! let pool: PgPool = PgPoolOptions::new().max_connections(20).connect(url).await?;
//! let row: (i64,) = sqlx::query_as("SELECT 1").fetch_one(&pool).await?;
//! let mut conn = pool.acquire().await?; // derefs to `&mut sqlx::PgConnection`
//! # let _ = (row, &mut conn);
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "sqlite")]
use std::any::Any;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};
use std::{fmt, mem};

use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use futures_util::TryStreamExt as _;
use sqlx::{ConnectOptions as _, Connection as _, Database, Either, Error, Execute, Executor};
use sqlx_core::ext::async_stream::{TryAsyncStream, Yielder};
use sqlx_core::sql_str::{SqlSafeStr, SqlStr};
use sqlx_core::transaction::TransactionManager;
use tokio::sync::{Notify, Semaphore};

#[cfg(feature = "sqlite")]
use super::sqlite_checkpoint::{CheckpointPlan, CheckpointStats, PoolLife};
use crate::serve_core;

type ConnOptions<DB> = <<DB as Database>::Connection as sqlx::Connection>::Options;

/// A hook run on each new connection before the pool hands it out.
type AfterConnect<DB> = Arc<
    dyn for<'c> Fn(&'c mut <DB as Database>::Connection) -> BoxFuture<'c, Result<(), Error>>
        + Send
        + Sync,
>;

/// How long a graceful close may take before the socket is just dropped.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a checkout waits in its own slice before it looks in the others.
/// Doubled each time, up to the max, so thousands of waiters stay cheap.
const LOOK_ELSEWHERE: Duration = Duration::from_millis(2);
const LOOK_ELSEWHERE_MAX: Duration = Duration::from_millis(250);

/// Another slice may take a slot whose connection was not needed this long.
const SPARE_AFTER: Duration = Duration::from_millis(100);

/// How a [`DbPool`] is sized and timed. Built like sqlx's `PoolOptions`.
#[non_exhaustive]
pub struct DbPoolOptions<DB: Database> {
    max_connections: u32,
    min_connections: u32,
    acquire_timeout: Duration,
    idle_timeout: Option<Duration>,
    max_lifetime: Option<Duration>,
    test_before_acquire: bool,
    idle_ping_after: Duration,
    after_connect: Option<AfterConnect<DB>>,
    /// Overrides the tuning's WAL checkpoint plan (tests).
    #[cfg(feature = "sqlite")]
    checkpoint: Option<CheckpointPlan>,
}

impl<DB: Database> Clone for DbPoolOptions<DB> {
    fn clone(&self) -> Self {
        Self {
            after_connect: self.after_connect.clone(),
            ..*self
        }
    }
}

impl<DB: Database> fmt::Debug for DbPoolOptions<DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbPoolOptions")
            .field("max_connections", &self.max_connections)
            .field("min_connections", &self.min_connections)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_lifetime", &self.max_lifetime)
            .field("test_before_acquire", &self.test_before_acquire)
            .field("idle_ping_after", &self.idle_ping_after)
            .field("after_connect", &self.after_connect.is_some())
            .finish_non_exhaustive()
    }
}

impl<DB: Database> Default for DbPoolOptions<DB> {
    fn default() -> Self {
        Self::new()
    }
}

impl<DB: Database> DbPoolOptions<DB> {
    /// sqlx's defaults, except that a checkout pings only a connection idle
    /// for 30 s or more.
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_connections: 10,
            min_connections: 0,
            acquire_timeout: Duration::from_secs(30),
            idle_timeout: Some(Duration::from_secs(10 * 60)),
            max_lifetime: Some(Duration::from_secs(30 * 60)),
            test_before_acquire: false,
            idle_ping_after: Duration::from_secs(30),
            after_connect: None,
            #[cfg(feature = "sqlite")]
            checkpoint: None,
        }
    }

    #[cfg(all(test, feature = "sqlite"))]
    pub(crate) fn checkpoint_plan(mut self, plan: CheckpointPlan) -> Self {
        self.checkpoint = Some(plan);
        self
    }

    /// Most connections open at once. A zero is read as one.
    #[must_use]
    pub fn max_connections(mut self, n: u32) -> Self {
        self.max_connections = n.max(1);
        self
    }

    /// Connections kept open while idle; capped at `max_connections`.
    #[must_use]
    pub fn min_connections(mut self, n: u32) -> Self {
        self.min_connections = n;
        self
    }

    /// How long a checkout waits, queueing and connecting included.
    #[must_use]
    pub fn acquire_timeout(mut self, t: Duration) -> Self {
        self.acquire_timeout = t;
        self
    }

    /// Close a connection idle this long; `None` keeps it.
    #[must_use]
    pub fn idle_timeout(mut self, t: impl Into<Option<Duration>>) -> Self {
        self.idle_timeout = t.into();
        self
    }

    /// Close a connection this old; `None` keeps it.
    #[must_use]
    pub fn max_lifetime(mut self, t: impl Into<Option<Duration>>) -> Self {
        self.max_lifetime = t.into();
        self
    }

    /// Ping every connection before a checkout, not only idle ones.
    #[must_use]
    pub fn test_before_acquire(mut self, on: bool) -> Self {
        self.test_before_acquire = on;
        self
    }

    /// Ping a connection idle at least this long before handing it out.
    #[must_use]
    pub fn idle_ping_after(mut self, t: Duration) -> Self {
        self.idle_ping_after = t;
        self
    }

    /// Run `f` on each new connection; an error drops it and retries.
    #[must_use]
    pub fn after_connect<F>(mut self, f: F) -> Self
    where
        F: for<'c> Fn(&'c mut DB::Connection) -> BoxFuture<'c, Result<(), Error>>
            + Send
            + Sync
            + 'static,
    {
        self.after_connect = Some(Arc::new(f));
        self
    }

    /// The `max_connections` set.
    #[must_use]
    pub fn get_max_connections(&self) -> u32 {
        self.max_connections
    }

    /// The `min_connections` set.
    #[must_use]
    pub fn get_min_connections(&self) -> u32 {
        self.min_connections
    }

    /// The `acquire_timeout` set.
    #[must_use]
    pub fn get_acquire_timeout(&self) -> Duration {
        self.acquire_timeout
    }

    /// The `idle_timeout` set; `None` keeps idle connections.
    #[must_use]
    pub fn get_idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout
    }

    /// The `max_lifetime` set; `None` keeps old connections.
    #[must_use]
    pub fn get_max_lifetime(&self) -> Option<Duration> {
        self.max_lifetime
    }

    /// Whether every checkout pings.
    #[must_use]
    pub fn get_test_before_acquire(&self) -> bool {
        self.test_before_acquire
    }

    /// The idle time after which a checkout pings.
    #[must_use]
    pub fn get_idle_ping_after(&self) -> Duration {
        self.idle_ping_after
    }

    /// Parse `url` and connect; see [`Self::connect_with`].
    ///
    /// # Errors
    /// A parse error, or as [`Self::connect_with`].
    pub async fn connect(self, url: &str) -> Result<DbPool<DB>, Error> {
        self.connect_with(url.parse()?).await
    }

    /// Build the pool and open `min_connections` (at least one), so a
    /// bad address fails here, not on the first query.
    ///
    /// # Errors
    /// The driver's connect error, or `PoolTimedOut`.
    pub async fn connect_with(self, options: ConnOptions<DB>) -> Result<DbPool<DB>, Error> {
        let pool = self.connect_lazy_with(options);
        let mut held = Vec::new();
        for _ in 0..pool.shared.options.min_connections.max(1) {
            held.push(pool.acquire().await?);
        }
        drop(held);
        Ok(pool)
    }

    /// Parse `url`; connect on first use.
    ///
    /// # Errors
    /// The URL's parse error.
    pub fn connect_lazy(self, url: &str) -> Result<DbPool<DB>, Error> {
        Ok(self.connect_lazy_with(url.parse()?))
    }

    /// Build the pool without connecting.
    #[must_use]
    pub fn connect_lazy_with(self, options: ConnOptions<DB>) -> DbPool<DB> {
        DbPool::build(self, options)
    }
}

/// `true` for SQLite options whose database lives only in memory: it is
/// gone once its last connection closes.
fn in_memory<O: 'static>(options: &O) -> bool {
    #[cfg(feature = "sqlite")]
    if let Some(o) = (options as &dyn Any).downcast_ref::<sqlx::sqlite::SqliteConnectOptions>() {
        // sqlx has no getter, and `to_url_lossy` panics on in-memory options.
        return format!("{o:?}").contains("in_memory: true");
    }
    let _ = options;
    false
}

/// `true` for SQLite options naming a file, which can have a WAL.
#[cfg(feature = "sqlite")]
fn sqlite_file<O: 'static>(options: &O) -> bool {
    (options as &dyn Any).is::<sqlx::sqlite::SqliteConnectOptions>() && !in_memory(options)
}

/// A file-backed SQLite pool's WAL checkpointer, started on first use.
#[cfg(feature = "sqlite")]
struct WalCheckpointer {
    plan: CheckpointPlan,
    shutdown: Arc<Notify>,
    started: AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stats: Arc<CheckpointStats>,
}

#[cfg(feature = "sqlite")]
impl<DB: Database> PoolLife for Shared<DB> {
    fn is_closed(&self) -> bool {
        Shared::<DB>::is_closed(self)
    }

    fn sqlite_options(&self) -> Option<sqlx::sqlite::SqliteConnectOptions> {
        let options = self.connect_options();
        (&*options as &dyn Any)
            .downcast_ref::<sqlx::sqlite::SqliteConnectOptions>()
            .cloned()
    }
}

/// Open connections, counted from the start of their connect to their drop.
struct Counts {
    size: AtomicU32,
    changed: Notify,
}

struct Counted(Arc<Counts>);

impl Counted {
    fn new(counts: &Arc<Counts>) -> Self {
        counts.size.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counts))
    }

    /// A slot only while fewer than `limit` are open or opening: one atomic
    /// step, so no checkout's connect slips in between the check and the count.
    fn reserve(counts: &Arc<Counts>, limit: u32) -> Option<Self> {
        // A CAS loop: `fetch_update` is deprecated on newer toolchains, `try_update` is past the MSRV.
        let mut n = counts.size.load(Ordering::Acquire);
        loop {
            if n >= limit {
                return None;
            }
            match counts
                .size
                .compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(Self(Arc::clone(counts))),
                Err(now) => n = now,
            }
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.size.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_waiters();
    }
}

struct Live<DB: Database> {
    raw: DB::Connection,
    created: Instant,
    _counted: Counted,
}

struct Idle<DB: Database> {
    live: Live<DB>,
    since: Instant,
}

/// The part of a pool one core uses; an unsliced pool is one slice. Aligned
/// so that two cores never write to the same cache line.
///
/// Checked-out slots plus idle connections never pass `slots`: whoever holds
/// a permit reuses an idle connection before it opens one.
#[repr(align(128))]
struct Slice<DB: Database> {
    /// One per connection a caller may hold or be opening.
    permits: Semaphore,
    /// A stack: the most recently used connection goes out first.
    idle: Mutex<Vec<Idle<DB>>>,
    /// The permits this slice has, free or not.
    slots: AtomicUsize,
}

impl<DB: Database> Slice<DB> {
    fn new(slots: usize, room: usize) -> Self {
        Self {
            permits: Semaphore::new(slots),
            idle: Mutex::new(Vec::with_capacity(room)),
            slots: AtomicUsize::new(slots),
        }
    }

    fn lock_idle(&self) -> std::sync::MutexGuard<'_, Vec<Idle<DB>>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For a caller holding a permit: `true` when it may open a connection
    /// with these `idle` ones left alone.
    fn has_room(&self, idle: &[Idle<DB>]) -> bool {
        idle.len() <= self.permits.available_permits()
    }
}

/// The least connections a pool needs to be cut into slices: two for each
/// core and for the main runtime.
pub(crate) const fn smallest_split_pool(cores: usize) -> usize {
    2 * (cores + 1)
}

/// The slices of the serve cores. They start without slots and take them
/// from the main slice as they need them, so no slot is ever made or lost.
struct Cores<DB: Database> {
    slices: Box<[Slice<DB>]>,
    /// The slots a core's slice should have, and the main one.
    share: usize,
    main_share: usize,
    /// Per slice, the main one first: checkouts waiting while it has less
    /// than its share. Rarely written, so apart from the slices.
    wanting: Box<[AtomicU32]>,
}

/// The slice off the serve cores: the main runtime, jobs, or all of an
/// unsliced pool. The slice of core `n` is `n + 1`.
const MAIN: usize = 0;

struct Shared<DB: Database> {
    connect_options: RwLock<Arc<ConnOptions<DB>>>,
    options: DbPoolOptions<DB>,
    main: Slice<DB>,
    /// Set by the first checkout on a serve core, if the pool is large enough.
    cores: OnceLock<Cores<DB>>,
    counts: Arc<Counts>,
    closed: AtomicBool,
    reaper: AtomicBool,
    /// Wakes background tasks on [`DbPool::close`].
    #[cfg(feature = "sqlite")]
    wal: Option<WalCheckpointer>,
    /// Holds one connection open for the pool's life (in-memory SQLite).
    keep_one_open: bool,
    anchor: Mutex<Option<DB::Connection>>,
}

/// A pool of connections to one database.
///
/// Cloning is cheap and shares the pool. `&DbPool` is a `sqlx::Executor`;
/// [`Self::acquire`] hands out a [`DbConn`] for several queries.
pub struct DbPool<DB: Database> {
    shared: Arc<Shared<DB>>,
}

impl<DB: Database> Clone for DbPool<DB> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// A handle that does not keep the pool open; its address stays reserved.
#[cfg(any(feature = "_dynmodels", feature = "cache"))]
pub(crate) struct WeakDbPool<DB: Database>(Weak<Shared<DB>>);

#[cfg(any(feature = "_dynmodels", feature = "cache"))]
impl<DB: Database> Clone for WeakDbPool<DB> {
    fn clone(&self) -> Self {
        Self(Weak::clone(&self.0))
    }
}

#[cfg(any(feature = "_dynmodels", feature = "cache"))]
impl<DB: Database> WeakDbPool<DB> {
    #[cfg_attr(
        not(any(feature = "admin", feature = "tenancy", feature = "cache")),
        allow(dead_code)
    )]
    pub(crate) fn upgrade(&self) -> Option<DbPool<DB>> {
        self.0.upgrade().map(|shared| DbPool { shared })
    }

    /// The same address as [`DbPool::addr`] of the pool it came from.
    pub(crate) fn addr(&self) -> usize {
        Weak::as_ptr(&self.0).addr()
    }
}

impl<DB: Database> fmt::Debug for DbPool<DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbPool")
            .field("size", &self.size())
            .field("num_idle", &self.num_idle())
            .field("is_closed", &self.is_closed())
            .field("options", &self.shared.options)
            .finish()
    }
}

/// The state while a stream waits on its consumer: a ping can drain it.
fn drainable(before: State) -> State {
    match before {
        State::Busy => State::Busy,
        State::Clean | State::Unchecked => State::Unchecked,
    }
}

/// Whether the server closed the connection with this error.
pub(super) fn ends_session(e: &Error) -> bool {
    let Error::Database(db) = e else {
        return false;
    };
    #[cfg(feature = "postgres")]
    if let Some(pg) = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
        use sqlx::postgres::PgSeverity;
        return matches!(pg.severity(), PgSeverity::Fatal | PgSeverity::Panic);
    }
    // Shutdown, killed (MariaDB, MySQL), idle for too long.
    #[cfg(feature = "mysql")]
    if let Some(my) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return matches!(my.number(), 1053 | 1927 | 3169 | 4031);
    }
    let _ = db;
    false
}

/// What a checked-out connection is known to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Every operation on it finished.
    Clean,
    /// An operation is in flight: dropped now, it is discarded.
    Busy,
    /// Handed out as a bare `&mut` connection; checked with a ping on release.
    Unchecked,
}

impl<DB: Database> DbPool<DB> {
    fn build(mut options: DbPoolOptions<DB>, connect_options: ConnOptions<DB>) -> Self {
        options.min_connections = options.min_connections.min(options.max_connections);
        let max = options.max_connections as usize;
        let keep_one_open = in_memory(&connect_options);
        // Before the first connect, so every SQLite connection from here on is covered.
        #[cfg(feature = "sqlite")]
        if (&connect_options as &dyn Any).is::<sqlx::sqlite::SqliteConnectOptions>() {
            crate::sql::sqlite_dqs::forbid_on_new_connections();
        }
        #[cfg(feature = "sqlite")]
        let wal = sqlite_file(&connect_options)
            .then(|| {
                options.checkpoint.or_else(|| {
                    crate::sql::SqliteCheckpoint::period(
                        crate::sql::pool::current_tuning().sqlite_checkpoint,
                    )
                    .map(CheckpointPlan::every)
                })
            })
            .flatten()
            .map(|plan| WalCheckpointer {
                plan,
                shutdown: Arc::new(Notify::new()),
                started: AtomicBool::new(false),
                task: Mutex::new(None),
                stats: Arc::default(),
            });
        Self {
            shared: Arc::new(Shared {
                connect_options: RwLock::new(Arc::new(connect_options)),
                options,
                main: Slice::new(max, max),
                cores: OnceLock::new(),
                counts: Arc::new(Counts {
                    size: AtomicU32::new(0),
                    changed: Notify::new(),
                }),
                closed: AtomicBool::new(false),
                reaper: AtomicBool::new(false),
                #[cfg(feature = "sqlite")]
                wal,
                keep_one_open,
                anchor: Mutex::new(None),
            }),
        }
    }

    /// A pool with default options; see [`DbPoolOptions::connect`].
    ///
    /// # Errors
    /// As [`DbPoolOptions::connect`].
    pub async fn connect(url: &str) -> Result<Self, Error> {
        DbPoolOptions::new().connect(url).await
    }

    /// See [`DbPoolOptions::connect_with`].
    ///
    /// # Errors
    /// As [`DbPoolOptions::connect_with`].
    pub async fn connect_with(options: ConnOptions<DB>) -> Result<Self, Error> {
        DbPoolOptions::new().connect_with(options).await
    }

    /// See [`DbPoolOptions::connect_lazy`].
    ///
    /// # Errors
    /// The URL's parse error.
    pub fn connect_lazy(url: &str) -> Result<Self, Error> {
        DbPoolOptions::new().connect_lazy(url)
    }

    /// See [`DbPoolOptions::connect_lazy_with`].
    #[must_use]
    pub fn connect_lazy_with(options: ConnOptions<DB>) -> Self {
        DbPoolOptions::new().connect_lazy_with(options)
    }

    /// The options new connections are opened with.
    #[must_use]
    pub fn connect_options(&self) -> Arc<ConnOptions<DB>> {
        self.shared.connect_options()
    }

    /// Open new connections with `options` (e.g. rotated credentials);
    /// open ones keep theirs.
    pub fn set_connect_options(&self, options: ConnOptions<DB>) {
        *self
            .shared
            .connect_options
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(options);
    }

    /// The `after_connect` hook, for a side pool on the same options.
    #[cfg(all(feature = "sse", feature = "postgres"))]
    pub(crate) fn after_connect_hook(&self) -> Option<AfterConnect<DB>> {
        self.shared.options.after_connect.clone()
    }

    /// This pool's size and [`smallest_split_pool`] when it is below that;
    /// `None` for an in-memory SQLite database, which no size splits.
    #[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
    pub(crate) fn too_small_for(&self, cores: usize) -> Option<(usize, usize)> {
        let max = self.shared.options.max_connections as usize;
        let split = self.shared.keep_one_open || self.shared.sliceable(cores);
        (!split).then(|| (max, smallest_split_pool(cores)))
    }

    /// The pool's sizing and timing.
    #[must_use]
    pub fn options(&self) -> &DbPoolOptions<DB> {
        &self.shared.options
    }

    /// Open connections, idle or checked out, ones still connecting, and
    /// discarded ones still closing; those hold no slot, so this can briefly
    /// pass the max (never in the per-core serve mode, where they hold one).
    #[must_use]
    pub fn size(&self) -> u32 {
        self.shared.counts.size.load(Ordering::Acquire)
    }

    /// Idle connections.
    #[must_use]
    pub fn num_idle(&self) -> usize {
        self.shared.slices().map(|s| s.lock_idle().len()).sum()
    }

    /// `true` once [`Self::close`] was called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// The address of the state every clone shares: the pool's identity.
    pub(crate) fn addr(&self) -> usize {
        Arc::as_ptr(&self.shared).addr()
    }

    #[cfg(any(feature = "_dynmodels", feature = "cache"))]
    pub(crate) fn downgrade(&self) -> WeakDbPool<DB> {
        WeakDbPool(Arc::downgrade(&self.shared))
    }

    /// Check out a connection: an idle one if any, else a new one.
    ///
    /// # Errors
    /// `PoolTimedOut` past the acquire timeout, `PoolClosed`, or the
    /// driver's connect error.
    pub async fn acquire(&self) -> Result<DbConn<DB>, Error> {
        let shared = &self.shared;
        shared.start_reaper();
        let deadline = tokio::time::Instant::now() + shared.options.acquire_timeout;
        // From here `conn` holds the permit and gives it back on drop.
        let mut conn = match shared.here() {
            None => match tokio::time::timeout_at(deadline, shared.main.permits.acquire()).await {
                Ok(Ok(permit)) => shared.hold(permit, MAIN),
                Ok(Err(_)) => return Err(Error::PoolClosed),
                Err(_) => return Err(Error::PoolTimedOut),
            },
            Some(at) => match shared.slice(at).permits.try_acquire() {
                Ok(permit) => shared.hold(permit, at),
                // Boxed: it must not make every checkout's future larger.
                Err(_) => Box::pin(shared.wait(at, deadline)).await?,
            },
        };
        if self.is_closed() {
            return Err(Error::PoolClosed);
        }
        let slice = shared.slice(conn.slice);
        loop {
            let idle = slice.lock_idle().pop();
            let Some(idle) = idle else {
                // Counted while it connects, so the top-up sees it.
                let counted = Counted::new(&shared.counts);
                // A core's slice ends with its core; the main one must not.
                let raw = if conn.slice == MAIN && serve_core::place().is_some() {
                    serve_core::on_main(shared.open(deadline)).await?
                } else {
                    shared.open(deadline).await?
                };
                conn.live = Some(Live {
                    raw,
                    created: Instant::now(),
                    _counted: counted,
                });
                conn.state = State::Clean;
                // Only now: the first connection must switch the file to WAL alone.
                #[cfg(feature = "sqlite")]
                shared.start_checkpointer();
                return Ok(conn);
            };
            if shared.expired(&idle) {
                if shared.is_sliced() {
                    let _ = tokio::time::timeout_at(deadline, idle.live.close()).await;
                } else {
                    shared.retire(idle.live);
                }
                continue;
            }
            let ping = shared.options.test_before_acquire
                || idle.since.elapsed() >= shared.options.idle_ping_after;
            conn.live = Some(idle.live);
            if ping {
                match tokio::time::timeout_at(deadline, conn.raw_mut().ping()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(target: "rustango::sql::pool", %error, "an idle connection failed its ping; opening another");
                        conn.live = None;
                        continue;
                    }
                    Err(_) => return Err(Error::PoolTimedOut),
                }
            }
            conn.state = State::Clean;
            #[cfg(feature = "sqlite")]
            shared.start_checkpointer();
            return Ok(conn);
        }
    }

    /// An idle connection that needs no ping, or `None` at once.
    #[must_use]
    pub fn try_acquire(&self) -> Option<DbConn<DB>> {
        let shared = &self.shared;
        if self.is_closed() {
            return None;
        }
        let at = shared.here().unwrap_or(MAIN);
        let slice = shared.slice(at);
        let mut conn = shared.hold(slice.permits.try_acquire().ok()?, at);
        let mut idle = slice.lock_idle();
        let fresh = idle.last().is_some_and(|i| {
            !shared.expired(i)
                && !shared.options.test_before_acquire
                && i.since.elapsed() < shared.options.idle_ping_after
        });
        if fresh {
            conn.live = idle.pop().map(|i| i.live);
            conn.state = State::Clean;
            return Some(conn);
        }
        None
    }

    /// Begin a transaction on a checked-out connection.
    ///
    /// # Errors
    /// As [`Self::acquire`], or the `BEGIN`'s error.
    pub async fn begin(&self) -> Result<DbTx<'static, DB>, Error> {
        DbTx::start(Hold::Owned(self.acquire().await?), None).await
    }

    /// [`Self::begin`] with its own statement, e.g. SQLite's `BEGIN IMMEDIATE`.
    ///
    /// # Errors
    /// As [`Self::begin`].
    pub async fn begin_with(&self, statement: impl SqlSafeStr) -> Result<DbTx<'static, DB>, Error> {
        DbTx::start(
            Hold::Owned(self.acquire().await?),
            Some(statement.into_sql_str()),
        )
        .await
    }

    /// Refuse new checkouts, close idle connections, and wait until every
    /// checked-out one is back (and closed).
    pub async fn close(&self) {
        let shared = &self.shared;
        shared.closed.store(true, Ordering::Release);
        for slice in shared.slices() {
            slice.permits.close();
        }
        #[cfg(feature = "sqlite")]
        if let Some(wal) = &shared.wal {
            wal.shutdown.notify_waiters();
            let task = wal
                .task
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(task) = task {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, task).await;
            }
        }
        let anchor = shared
            .anchor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(raw) = anchor {
            close_gracefully::<DB>(raw).await;
        }
        loop {
            let changed = shared.counts.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // A release racing the flag may still have pushed one.
            for slice in shared.slices() {
                let idle = mem::take(&mut *slice.lock_idle());
                for i in idle {
                    i.live.close().await;
                }
            }
            if shared.counts.size.load(Ordering::Acquire) == 0 {
                return;
            }
            changed.await;
        }
    }
}

impl<DB: Database> Live<DB> {
    /// Close it; it counts in `size` until then.
    async fn close(self) {
        let Self { raw, _counted, .. } = self;
        close_gracefully::<DB>(raw).await;
        drop(_counted);
    }
}

async fn close_gracefully<DB: Database>(raw: DB::Connection) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, raw.close()).await;
}

impl<DB: Database> Shared<DB> {
    fn connect_options(&self) -> Arc<ConnOptions<DB>> {
        Arc::clone(
            &self
                .connect_options
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Every slice, the main one first.
    fn slices(&self) -> impl Iterator<Item = &Slice<DB>> {
        let cores = self.cores.get().into_iter().flat_map(|c| &c.slices);
        std::iter::once(&self.main).chain(cores)
    }

    fn slice(&self, at: usize) -> &Slice<DB> {
        match self.cores.get() {
            Some(cores) if at != MAIN => &cores.slices[at - 1],
            _ => &self.main,
        }
    }

    /// The running thread's slice; `None` while the pool is not sliced.
    fn here(&self) -> Option<usize> {
        match serve_core::place() {
            None => self.cores.get().map(|_| MAIN),
            Some((core, count)) => {
                let cores = match self.cores.get() {
                    Some(cores) => cores,
                    None if self.sliceable(count) => self.cores.get_or_init(|| self.cut(count)),
                    None => return None,
                };
                Some(1 + core % cores.slices.len())
            }
        }
    }

    fn is_sliced(&self) -> bool {
        self.cores.get().is_some()
    }

    /// An in-memory SQLite database stays on one slice: its connections are
    /// the database.
    fn sliceable(&self, cores: usize) -> bool {
        cores > 0
            && !self.keep_one_open
            && self.options.max_connections as usize >= smallest_split_pool(cores)
    }

    fn cut(&self, count: usize) -> Cores<DB> {
        let max = self.options.max_connections as usize;
        let share = max / (count + 1);
        Cores {
            slices: (0..count).map(|_| Slice::new(0, share)).collect(),
            share,
            main_share: max - share * count,
            wanting: (0..=count).map(|_| AtomicU32::new(0)).collect(),
        }
    }

    /// A checked-out slot of slice `at`, still without a connection.
    fn hold(self: &Arc<Self>, permit: tokio::sync::SemaphorePermit<'_>, at: usize) -> DbConn<DB> {
        permit.forget();
        DbConn {
            live: None,
            state: State::Busy,
            pool: Arc::clone(self),
            slice: at,
        }
    }

    /// How the slots of slice `at` compare with its share.
    fn against_share(&self, cores: &Cores<DB>, at: usize) -> std::cmp::Ordering {
        let share = if at == MAIN {
            cores.main_share
        } else {
            cores.share
        };
        self.slice(at).slots.load(Ordering::Relaxed).cmp(&share)
    }

    /// Wait for a slot of slice `at`, or take one another slice can spare.
    async fn wait(
        self: &Arc<Self>,
        at: usize,
        deadline: tokio::time::Instant,
    ) -> Result<DbConn<DB>, Error> {
        let cores = self.cores.get().expect("only a sliced pool waits here");
        let short = || self.against_share(cores, at).is_lt();
        if short() {
            if let Some(conn) = self.take(cores, at, SPARE_AFTER, deadline).await {
                return Ok(conn);
            }
        }
        let started = Instant::now();
        let slice = self.slice(at);
        // Kept across the looks elsewhere: it is this caller's place in the queue.
        let mut turn = std::pin::pin!(slice.permits.acquire());
        let mut wanting = None;
        let mut look = LOOK_ELSEWHERE;
        loop {
            if wanting.is_none() && short() {
                wanting = Some(Wanting::new(&cores.wanting[at]));
            }
            let until = (tokio::time::Instant::now() + look).min(deadline);
            match tokio::time::timeout_at(until, turn.as_mut()).await {
                Ok(Ok(permit)) => return Ok(self.hold(permit, at)),
                Ok(Err(_)) => return Err(Error::PoolClosed),
                Err(_) => {}
            }
            // The cores may have been cut after `close` went over the slices.
            if self.is_closed() {
                return Err(Error::PoolClosed);
            }
            if until >= deadline {
                return Err(Error::PoolTimedOut);
            }
            // The longer the wait, the less idle a slot must be to be taken.
            let spare_after = SPARE_AFTER.saturating_sub(started.elapsed());
            if let Some(conn) = self.take(cores, at, spare_after, deadline).await {
                return Ok(conn);
            }
            look = (look * 2).min(LOOK_ELSEWHERE_MAX);
        }
    }

    /// Move a free slot of another slice to slice `to`: one it did not need
    /// for `spare_after`, or any while it is over its share and `to` is under. The
    /// connection behind the slot is closed first; it belongs to the other core.
    async fn take(
        self: &Arc<Self>,
        cores: &Cores<DB>,
        to: usize,
        spare_after: Duration,
        deadline: tokio::time::Instant,
    ) -> Option<DbConn<DB>> {
        let count = cores.wanting.len();
        for from in (1..count).map(|i| (to + i) % count) {
            let slice = self.slice(from);
            let Ok(permit) = slice.permits.try_acquire() else {
                continue;
            };
            let mut conn = self.hold(permit, from);
            let owed =
                self.against_share(cores, from).is_gt() && self.against_share(cores, to).is_lt();
            let behind = {
                let mut idle = slice.lock_idle();
                if slice.has_room(&idle) {
                    None
                } else if owed || idle[0].since.elapsed() >= spare_after {
                    Some(idle.remove(0).live)
                } else {
                    continue;
                }
            };
            conn.move_to(to);
            if let Some(live) = behind {
                let _ = tokio::time::timeout_at(deadline, live.close()).await;
            }
            return Some(conn);
        }
        None
    }

    /// The slice a slot coming back to `from` should go to instead: one
    /// under its share with a checkout waiting, while `from` is over its own.
    fn wanted(&self, from: usize) -> Option<usize> {
        let cores = self.cores.get()?;
        if !self.against_share(cores, from).is_gt() {
            return None;
        }
        (0..cores.wanting.len()).find(|&to| {
            cores.wanting[to].load(Ordering::Relaxed) > 0 && self.against_share(cores, to).is_lt()
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn too_old(&self, live: &Live<DB>) -> bool {
        self.options
            .max_lifetime
            .is_some_and(|max| live.created.elapsed() >= max)
    }

    fn expired(&self, idle: &Idle<DB>) -> bool {
        self.too_old(&idle.live)
            || self
                .options
                .idle_timeout
                .is_some_and(|max| idle.since.elapsed() >= max)
    }

    /// Close `live` off the caller's path; it counts in `size` until closed.
    fn retire(&self, live: Live<DB>) {
        if let Some(rt) = serve_core::main_handle() {
            rt.spawn(live.close());
        }
    }

    /// A finished connection goes back on its slice's stack; `Err` hands
    /// back one to close. Its permit follows.
    fn release(&self, live: Live<DB>, slice: &Slice<DB>) -> Result<(), Live<DB>> {
        // Only a transaction begun through the pool shows here, not a raw `BEGIN`.
        let in_tx =
            <DB::TransactionManager as TransactionManager>::get_transaction_depth(&live.raw) > 0;
        if self.too_old(&live) || in_tx {
            return Err(live);
        }
        let mut idle = slice.lock_idle();
        // Under the lock: `close` drains after setting the flag, so none is stranded.
        if self.is_closed() {
            return Err(live);
        }
        idle.push(Idle {
            live,
            since: Instant::now(),
        });
        Ok(())
    }

    /// A new connection, retried like sqlx's until `deadline` while the
    /// server refuses or is starting up.
    async fn open(&self, deadline: tokio::time::Instant) -> Result<DB::Connection, Error> {
        if self.keep_one_open {
            self.open_anchor(deadline).await?;
        }
        let mut backoff = Duration::from_millis(10);
        let max_backoff = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_millis(50))
            / 5;
        loop {
            let options = self.connect_options();
            match tokio::time::timeout_at(deadline, options.connect()).await {
                Ok(Ok(mut raw)) => match &self.options.after_connect {
                    None => return Ok(raw),
                    Some(hook) => {
                        match tokio::time::timeout_at(deadline, serve_core::on_main(hook(&mut raw)))
                            .await
                        {
                            Ok(Ok(())) => return Ok(raw),
                            Ok(Err(error)) => {
                                tracing::error!(target: "rustango::sql::pool", %error, "error returned from after_connect");
                                let _ = raw.close_hard().await;
                            }
                            Err(_) => return Err(Error::PoolTimedOut),
                        }
                    }
                },
                Ok(Err(Error::Io(e))) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Ok(Err(Error::Database(e))) if e.is_transient_in_connect_phase() => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(Error::PoolTimedOut),
            }
            tokio::time::sleep_until((tokio::time::Instant::now() + backoff).min(deadline)).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::PoolTimedOut);
            }
            backoff = (backoff * 2).min(max_backoff);
        }
    }

    /// The extra connection a `keep_one_open` pool holds, opened once.
    async fn open_anchor(&self, deadline: tokio::time::Instant) -> Result<(), Error> {
        if self
            .anchor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            return Ok(());
        }
        let options = self.connect_options();
        let raw = match tokio::time::timeout_at(deadline, options.connect()).await {
            Ok(r) => r?,
            Err(_) => return Err(Error::PoolTimedOut),
        };
        let mut anchor = self.anchor.lock().unwrap_or_else(PoisonError::into_inner);
        if anchor.is_none() && !self.is_closed() {
            *anchor = Some(raw);
        }
        Ok(())
    }

    /// Start the idle reaper once, inside a runtime, when there is work for it.
    fn start_reaper(self: &Arc<Self>) {
        let o = &self.options;
        if o.idle_timeout.is_none() && o.max_lifetime.is_none() && o.min_connections == 0 {
            return;
        }
        if self.reaper.load(Ordering::Relaxed) || self.reaper.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(rt) = serve_core::main_handle() else {
            self.reaper.store(false, Ordering::Release);
            return;
        };
        let period = [o.idle_timeout, o.max_lifetime]
            .into_iter()
            .flatten()
            .min()
            .map_or(Duration::from_secs(30), |d| d / 2)
            .clamp(Duration::from_secs(1), Duration::from_secs(30));
        let weak: Weak<Self> = Arc::downgrade(self);
        rt.spawn(async move {
            let mut tick = tokio::time::interval(period);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(shared) = weak.upgrade() else { return };
                if shared.is_closed() {
                    return;
                }
                shared.reap().await;
            }
        });
    }

    /// Start the WAL checkpointer once, inside a runtime, for a file-backed SQLite pool.
    #[cfg(feature = "sqlite")]
    fn start_checkpointer(self: &Arc<Self>) {
        let Some(wal) = &self.wal else { return };
        if self.is_closed()
            || wal.started.load(Ordering::Relaxed)
            || wal.started.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let Some(rt) = serve_core::main_handle() else {
            wal.started.store(false, Ordering::Release);
            return;
        };
        let life: Weak<dyn PoolLife> = Arc::downgrade(self) as Weak<dyn PoolLife>;
        let task = rt.spawn(super::sqlite_checkpoint::run(
            life,
            Arc::clone(&wal.shutdown),
            wal.plan,
            Arc::clone(&wal.stats),
        ));
        *wal.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
    }

    /// Close expired idle connections, then top up to `min_connections`.
    async fn reap(self: &Arc<Self>) {
        let min = self.options.min_connections;
        let mut open = self.counts.size.load(Ordering::Acquire);
        let mut expired = Vec::new();
        for slice in self.slices() {
            let mut idle = slice.lock_idle();
            // Oldest first; idle_timeout keeps `min`, max_lifetime does not.
            let mut i = 0;
            while i < idle.len() {
                let too_old = self.too_old(&idle[i].live);
                let idle_long = self
                    .options
                    .idle_timeout
                    .is_some_and(|max| idle[i].since.elapsed() >= max);
                if too_old || (idle_long && open > min) {
                    // Sliced, the slot stays taken until the close is done.
                    let permit = if self.is_sliced() {
                        let Ok(permit) = slice.permits.try_acquire() else {
                            break;
                        };
                        Some(permit)
                    } else {
                        None
                    };
                    expired.push((idle.remove(i).live, permit));
                    open = open.saturating_sub(1);
                } else {
                    i += 1;
                }
            }
        }
        for (live, permit) in expired {
            live.close().await;
            drop(permit);
        }
        let max = self.options.max_connections;
        while !self.is_closed() {
            let Some(counted) = Counted::reserve(&self.counts, min.min(max)) else {
                return;
            };
            let Ok(permit) = self.main.permits.try_acquire() else {
                return;
            };
            // The total is under the max, but the main slice may be full.
            if self.is_sliced() && !self.main.has_room(&self.main.lock_idle()) {
                return;
            }
            let deadline = tokio::time::Instant::now() + self.options.acquire_timeout;
            match self.open(deadline).await {
                Ok(raw) => {
                    let live = Live {
                        raw,
                        created: Instant::now(),
                        _counted: counted,
                    };
                    if let Err(live) = self.release(live, &self.main) {
                        self.retire(live);
                    }
                }
                Err(error) => {
                    tracing::warn!(target: "rustango::sql::pool", %error, "could not open a connection for min_connections");
                    return;
                }
            }
            drop(permit);
        }
    }
}

/// One checkout waiting in a slice under its share, while it lives.
struct Wanting<'a>(&'a AtomicU32);

impl<'a> Wanting<'a> {
    fn new(count: &'a AtomicU32) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Wanting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A connection checked out of a [`DbPool`]. Derefs to the driver
/// connection; goes back to the pool on drop.
///
/// Queries run through `&mut DbConn` (or `&DbPool`) are tracked: one
/// dropped mid-flight gets the connection discarded. Through a bare
/// `&mut` driver connection (`&mut *conn`) they cannot be, so such a
/// connection is pinged before it goes back: prefer `&mut conn`.
pub struct DbConn<DB: Database> {
    live: Option<Live<DB>>,
    state: State,
    pool: Arc<Shared<DB>>,
    /// The slice its permit goes back to.
    slice: usize,
}

impl<DB: Database> fmt::Debug for DbConn<DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbConn")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// A connection that can be closed instead of going back to its pool.
pub(crate) trait Discard: Send + 'static {
    fn discard(&mut self);
}

impl<DB: Database> Discard for DbConn<DB> {
    fn discard(&mut self) {
        self.close_on_drop();
    }
}

/// A connection with its borrower's session state still on it: dropped
/// before the reset is done, it is closed.
struct Unreset<C: Discard>(Option<C>);

impl<C: Discard> Drop for Unreset<C> {
    fn drop(&mut self) {
        if let Some(mut conn) = self.0.take() {
            conn.discard();
        }
    }
}

/// Run `reset` on a released connection, on the main runtime, then let it go
/// back to its pool. It is closed when `reset` answers `false`, panics, or
/// never ran.
pub(crate) fn reset_then_release<C, F>(conn: C, reset: F)
where
    C: Discard,
    F: for<'c> FnOnce(&'c mut C) -> BoxFuture<'c, bool> + Send + 'static,
{
    let mut held = Unreset(Some(conn));
    let Some(rt) = serve_core::main_handle() else {
        return;
    };
    rt.spawn(async move {
        let clean = match held.0.as_mut() {
            Some(conn) => reset(conn).await,
            None => false,
        };
        if clean {
            drop(held.0.take());
        }
    });
}

impl<DB: Database> DbConn<DB> {
    /// The driver connection, with no change to what is known of it.
    fn raw_mut(&mut self) -> &mut DB::Connection {
        &mut self.live.as_mut().expect("a checked-out connection").raw
    }

    /// Mark in flight; the returned state is restored by [`Self::settle`].
    fn start(&mut self) -> State {
        mem::replace(&mut self.state, State::Busy)
    }

    /// The operation ended: a database error leaves the protocol in step,
    /// unless the server ended the session with it.
    fn settle<T>(&mut self, before: State, result: &Result<T, Error>) {
        self.state = match result {
            Err(e) if ends_session(e) => State::Busy,
            Ok(_) | Err(Error::Database(_)) => before,
            // Raised around the exchange, not inside it: a ping drains the rest.
            Err(
                Error::Encode(_)
                | Error::Decode(_)
                | Error::ColumnDecode { .. }
                | Error::ColumnNotFound(_)
                | Error::ColumnIndexOutOfBounds { .. }
                | Error::TypeNotFound { .. }
                | Error::RowNotFound
                | Error::InvalidArgument(_),
            ) => drainable(before),
            Err(_) => State::Busy,
        };
    }

    /// Discard this connection on drop instead of returning it, e.g.
    /// after changing session state the next borrower must not see.
    ///
    /// Also call it after a raw `BEGIN`: only a transaction begun through
    /// [`Self::begin`] is seen, and rolled back or discarded, on release.
    pub fn close_on_drop(&mut self) {
        self.state = State::Busy;
    }

    /// Run `op` on the driver connection, tracked like a query: dropped
    /// part way, the connection is discarded.
    ///
    /// # Errors
    /// `op`'s error.
    pub(crate) async fn tracked<T, F>(&mut self, op: F) -> Result<T, Error>
    where
        F: for<'a> FnOnce(&'a mut DB::Connection) -> BoxFuture<'a, Result<T, Error>>,
    {
        let before = self.start();
        let result = op(self.raw_mut()).await;
        self.settle(before, &result);
        result
    }

    /// Every row of `query`, decoded as it arrives, so raw rows are never
    /// all held. Reads the driver's own stream, not a second one around
    /// it as [`stream_steps`] must.
    ///
    /// # Errors
    /// The query's error, or `decode`'s.
    pub(crate) async fn read_rows<'q, E, U>(
        &mut self,
        query: E,
        mut decode: impl FnMut(&DB::Row) -> Result<U, Error>,
    ) -> Result<Vec<U>, Error>
    where
        for<'a> &'a mut DB::Connection: Executor<'a, Database = DB>,
        E: 'q + Execute<'q, DB>,
    {
        let before = self.start();
        let mut out = Vec::new();
        let mut undecoded = None;
        let result = {
            let mut rows = self.raw_mut().fetch(query);
            loop {
                match rows.try_next().await {
                    Ok(Some(row)) => match decode(&row) {
                        Ok(v) => out.push(v),
                        Err(e) => {
                            undecoded = Some(e);
                            break Ok(());
                        }
                    },
                    Ok(None) => break Ok(()),
                    Err(e) => break Err(e),
                }
            }
        };
        if let Some(e) = undecoded {
            // Stopped between rows, whatever the error: a ping drains the rest.
            self.state = drainable(before);
            return Err(e);
        }
        self.settle(before, &result);
        result.map(|()| out)
    }

    async fn run_execute<'q, E>(&mut self, query: E) -> Result<DB::QueryResult, Error>
    where
        for<'a> &'a mut DB::Connection: Executor<'a, Database = DB>,
        E: 'q + Execute<'q, DB>,
    {
        let before = self.start();
        let result = self.raw_mut().execute(query).await;
        self.settle(before, &result);
        result
    }

    async fn run_fetch_all<'q, E>(&mut self, query: E) -> Result<Vec<DB::Row>, Error>
    where
        for<'a> &'a mut DB::Connection: Executor<'a, Database = DB>,
        E: 'q + Execute<'q, DB>,
    {
        let before = self.start();
        let result = self.raw_mut().fetch_all(query).await;
        self.settle(before, &result);
        result
    }

    /// Take the driver connection out of the pool for good; the pool
    /// may open another in its place.
    #[must_use]
    pub fn detach(mut self) -> DB::Connection {
        let Live { raw, _counted, .. } = self.live.take().expect("a checked-out connection");
        raw
    }

    /// Close this connection now, telling the server.
    ///
    /// # Errors
    /// The driver's close error.
    pub async fn close(mut self) -> Result<(), Error> {
        let Some(Live { raw, _counted, .. }) = self.live.take() else {
            return Ok(());
        };
        let r = raw.close().await;
        drop(_counted);
        r
    }

    /// Give its slot to slice `to`. Only with no connection, or one that is
    /// closed before the permit goes back.
    fn move_to(&mut self, to: usize) {
        self.pool
            .slice(self.slice)
            .slots
            .fetch_sub(1, Ordering::Relaxed);
        self.pool.slice(to).slots.fetch_add(1, Ordering::Relaxed);
        self.slice = to;
    }

    /// Close `live`, whose slot this is, then release the slot.
    async fn close_and_release(self, live: Live<DB>) {
        live.close().await;
        drop(self);
    }

    /// Ping an unchecked connection, then return or discard it.
    async fn check_and_release(mut self) {
        if let Ok(Ok(())) = tokio::time::timeout(CLOSE_TIMEOUT, self.raw_mut().ping()).await {
            self.state = State::Clean;
        } else {
            tracing::warn!(target: "rustango::sql::pool", "a released connection failed its ping; closing it");
        }
    }
}

impl<DB: Database> Deref for DbConn<DB> {
    type Target = DB::Connection;

    fn deref(&self) -> &DB::Connection {
        &self.live.as_ref().expect("a checked-out connection").raw
    }
}

impl<DB: Database> DerefMut for DbConn<DB> {
    fn deref_mut(&mut self) -> &mut DB::Connection {
        if self.state == State::Clean {
            self.state = State::Unchecked;
        }
        self.raw_mut()
    }
}

impl<DB: Database> AsMut<DB::Connection> for DbConn<DB> {
    fn as_mut(&mut self) -> &mut DB::Connection {
        self
    }
}

impl<DB: Database> Drop for DbConn<DB> {
    fn drop(&mut self) {
        let slice = self.pool.slice(self.slice);
        let wanted = self.pool.wanted(self.slice);
        let slot = |live| DbConn {
            live,
            state: State::Busy,
            pool: Arc::clone(&self.pool),
            slice: self.slice,
        };
        let to_close = match (self.live.take(), self.state) {
            (None, _) => None,
            (Some(live), State::Clean) if wanted.is_none() => self.pool.release(live, slice).err(),
            (Some(live), State::Unchecked) => {
                if let Some(rt) = serve_core::main_handle() {
                    // The permit travels with the connection being checked.
                    rt.spawn(slot(Some(live)).check_and_release());
                    return;
                }
                drop(live);
                None
            }
            (Some(live), State::Clean | State::Busy) => Some(live),
        };
        if let Some(live) = to_close {
            // Sliced, the slot comes back once the connection is closed: a
            // slot that moved must not leave its connection behind.
            match serve_core::main_handle() {
                Some(rt) if self.pool.is_sliced() => {
                    rt.spawn(slot(None).close_and_release(live));
                    return;
                }
                _ => self.pool.retire(live),
            }
        }
        if let Some(to) = wanted.filter(|_| slice.has_room(&slice.lock_idle())) {
            self.move_to(to);
        }
        self.pool.slice(self.slice).permits.add_permits(1);
    }
}

/// A transaction on a checked-out connection, owned (`DbTx<'static, DB>`
/// from [`DbPool::begin`]) or borrowed ([`DbConn::begin`]). Derefs to the
/// driver connection.
///
/// Dropped before [`Self::commit`] or [`Self::rollback`]: the rollback is
/// queued and sent by the release ping, which keeps the connection (an
/// in-memory SQLite database lives on it); a failed rollback, or a commit or
/// rollback cut off mid-exchange, discards it.
pub struct DbTx<'a, DB: Database> {
    hold: Hold<'a, DB>,
    /// The connection's state before `BEGIN`, restored once it ends.
    before: State,
    /// Transaction depth before `BEGIN`.
    depth: usize,
    phase: Phase,
}

/// Where a [`DbTx`] is: what its drop must do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Begun, not ended: a drop queues the rollback.
    Open,
    /// Its `COMMIT` or `ROLLBACK` is in flight: a drop discards the connection.
    Ending,
    /// Committed or rolled back.
    Done,
}

enum Hold<'a, DB: Database> {
    Owned(DbConn<DB>),
    Borrowed(&'a mut DbConn<DB>),
}

impl<DB: Database> fmt::Debug for DbTx<'_, DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbTx")
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

impl<DB: Database> DbConn<DB> {
    /// Begin a transaction (a savepoint inside one) on this connection.
    ///
    /// # Errors
    /// The `BEGIN`'s error.
    pub async fn begin(&mut self) -> Result<DbTx<'_, DB>, Error> {
        DbTx::start(Hold::Borrowed(self), None).await
    }

    /// [`Self::begin`] with its own statement, e.g. SQLite's `BEGIN IMMEDIATE`.
    ///
    /// # Errors
    /// The `BEGIN`'s error.
    pub async fn begin_with(&mut self, statement: impl SqlSafeStr) -> Result<DbTx<'_, DB>, Error> {
        DbTx::start(Hold::Borrowed(self), Some(statement.into_sql_str())).await
    }
}

impl<'a, DB: Database> DbTx<'a, DB> {
    async fn start(mut hold: Hold<'a, DB>, statement: Option<SqlStr>) -> Result<Self, Error> {
        let conn = hold.conn();
        // `Busy` even from `Unchecked`: a ping must never pass an open transaction.
        let before = conn.state;
        conn.state = State::Busy;
        let depth =
            <DB::TransactionManager as TransactionManager>::get_transaction_depth(conn.raw_mut());
        let begun =
            <DB::TransactionManager as TransactionManager>::begin(conn.raw_mut(), statement).await;
        if let Err(e) = begun {
            if matches!(e, Error::Database(_)) && !ends_session(&e) && depth == 0 {
                conn.state = before;
            }
            return Err(e);
        }
        Ok(Self {
            hold,
            before,
            depth,
            phase: Phase::Open,
        })
    }

    fn raw(&mut self) -> &mut DB::Connection {
        self.hold.conn().raw_mut()
    }

    /// Commit (or release the savepoint).
    ///
    /// # Errors
    /// The `COMMIT`'s error; the transaction is then rolled back.
    pub async fn commit(mut self) -> Result<(), Error> {
        self.phase = Phase::Ending;
        let r = <DB::TransactionManager as TransactionManager>::commit(self.raw()).await;
        if r.is_err() {
            let _ = <DB::TransactionManager as TransactionManager>::rollback(self.raw()).await;
        }
        self.finish();
        r
    }

    /// Roll back (to the savepoint).
    ///
    /// # Errors
    /// The `ROLLBACK`'s error; the drop then queues it again, and a failure
    /// there discards the connection.
    pub async fn rollback(mut self) -> Result<(), Error> {
        self.phase = Phase::Ending;
        let r = <DB::TransactionManager as TransactionManager>::rollback(self.raw()).await;
        self.finish();
        r
    }

    /// The connection is reusable only once the depth is back where it was;
    /// else the drop queues one more rollback.
    fn finish(&mut self) {
        let depth =
            <DB::TransactionManager as TransactionManager>::get_transaction_depth(self.raw());
        if depth == self.depth {
            self.phase = Phase::Done;
            let before = self.before;
            self.hold.conn().state = before;
        } else {
            self.phase = Phase::Open;
        }
    }
}

impl<DB: Database> Hold<'_, DB> {
    fn conn(&mut self) -> &mut DbConn<DB> {
        match self {
            Hold::Owned(c) => c,
            Hold::Borrowed(c) => c,
        }
    }
}

impl<DB: Database> Drop for DbTx<'_, DB> {
    fn drop(&mut self) {
        // `Ending` stays `Busy`: the connection is discarded.
        if self.phase != Phase::Open {
            return;
        }
        let before = self.before;
        let conn = self.hold.conn();
        <DB::TransactionManager as TransactionManager>::start_rollback(conn.raw_mut());
        // Sent with the next statement or by the release ping; a failure discards it.
        conn.state = drainable(before);
    }
}

impl<DB: Database> Deref for DbTx<'_, DB> {
    type Target = DB::Connection;

    fn deref(&self) -> &DB::Connection {
        match &self.hold {
            Hold::Owned(c) => c,
            Hold::Borrowed(c) => c,
        }
    }
}

impl<DB: Database> DerefMut for DbTx<'_, DB> {
    fn deref_mut(&mut self) -> &mut DB::Connection {
        // `Busy` until commit or rollback: no state to change.
        self.raw()
    }
}

impl<DB: Database> AsMut<DB::Connection> for DbTx<'_, DB> {
    fn as_mut(&mut self) -> &mut DB::Connection {
        self
    }
}

impl<'p, DB: Database> Executor<'p> for &'_ DbPool<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    type Database = DB;

    fn fetch_many<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxStream<'e, Result<Either<DB::QueryResult, DB::Row>, Error>>
    where
        E: 'q + Execute<'q, DB>,
    {
        let pool = self.clone();
        Box::pin(TryAsyncStream::new(move |yielder| async move {
            let mut conn = pool.acquire().await?;
            stream_steps(&mut conn, query, yielder).await
        }))
    }

    fn execute<'e, 'q: 'e, E>(self, query: E) -> BoxFuture<'e, Result<DB::QueryResult, Error>>
    where
        E: 'q + Execute<'q, DB>,
    {
        let pool = self.clone();
        Box::pin(async move { pool.acquire().await?.run_execute(query).await })
    }

    fn fetch_all<'e, 'q: 'e, E>(self, query: E) -> BoxFuture<'e, Result<Vec<DB::Row>, Error>>
    where
        E: 'q + Execute<'q, DB>,
    {
        let pool = self.clone();
        Box::pin(async move { pool.acquire().await?.run_fetch_all(query).await })
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxFuture<'e, Result<Option<DB::Row>, Error>>
    where
        E: 'q + Execute<'q, DB>,
    {
        let pool = self.clone();
        Box::pin(async move {
            let mut conn = pool.acquire().await?;
            let before = conn.start();
            let result = conn.raw_mut().fetch_optional(query).await;
            conn.settle(before, &result);
            result
        })
    }

    fn prepare_with<'e>(
        self,
        sql: SqlStr,
        parameters: &'e [DB::TypeInfo],
    ) -> BoxFuture<'e, Result<DB::Statement, Error>>
    where
        'p: 'e,
    {
        let pool = self.clone();
        Box::pin(async move {
            let mut conn = pool.acquire().await?;
            let before = conn.start();
            let result = conn.raw_mut().prepare_with(sql, parameters).await;
            conn.settle(before, &result);
            result
        })
    }

    #[doc(hidden)]
    fn describe<'e>(self, sql: SqlStr) -> BoxFuture<'e, Result<sqlx::Describe<DB>, Error>> {
        let pool = self.clone();
        Box::pin(async move {
            let mut conn = pool.acquire().await?;
            let before = conn.start();
            let result = conn.raw_mut().describe(sql).await;
            conn.settle(before, &result);
            result
        })
    }
}

// One impl per backend, not a blanket one: a blanket `&mut DbConn<DB>` impl
// sends trait solving into overflow wherever `DB` is still being inferred.
fn conn_fetch_many<'c, 'e, 'q: 'e, DB, E>(
    conn: &'c mut DbConn<DB>,
    query: E,
) -> BoxStream<'e, Result<Either<DB::QueryResult, DB::Row>, Error>>
where
    'c: 'e,
    DB: Database,
    for<'a> &'a mut DB::Connection: Executor<'a, Database = DB>,
    E: 'q + Execute<'q, DB>,
{
    Box::pin(TryAsyncStream::new(move |yielder| async move {
        stream_steps(conn, query, yielder).await
    }))
}

/// Run `query`, yielding each step. `Busy` only while the driver is
/// awaited: a consumer that stops between rows leaves a drainable connection.
async fn stream_steps<'q, DB, E>(
    conn: &mut DbConn<DB>,
    query: E,
    yielder: Yielder<Either<DB::QueryResult, DB::Row>>,
) -> Result<(), Error>
where
    DB: Database,
    for<'a> &'a mut DB::Connection: Executor<'a, Database = DB>,
    E: 'q + Execute<'q, DB>,
{
    let before = conn.start();
    let result = {
        let DbConn { live, state, .. } = &mut *conn;
        let mut s = live
            .as_mut()
            .expect("a checked-out connection")
            .raw
            .fetch_many(query);
        loop {
            *state = State::Busy;
            match s.try_next().await {
                Ok(Some(v)) => {
                    *state = drainable(before);
                    yielder.r#yield(v).await;
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            }
        }
    };
    conn.settle(before, &result);
    result
}

macro_rules! conn_executor {
    ($feature:literal, $db:ty) => {
        #[cfg(feature = $feature)]
        impl<'c> Executor<'c> for &'c mut DbConn<$db> {
            type Database = $db;

            fn fetch_many<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxStream<
                'e,
                Result<Either<<$db as Database>::QueryResult, <$db as Database>::Row>, Error>,
            >
            where
                'c: 'e,
                E: 'q + Execute<'q, $db>,
            {
                conn_fetch_many(self, query)
            }

            fn execute<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxFuture<'e, Result<<$db as Database>::QueryResult, Error>>
            where
                'c: 'e,
                E: 'q + Execute<'q, $db>,
            {
                Box::pin(self.run_execute(query))
            }

            fn fetch_all<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxFuture<'e, Result<Vec<<$db as Database>::Row>, Error>>
            where
                'c: 'e,
                E: 'q + Execute<'q, $db>,
            {
                Box::pin(self.run_fetch_all(query))
            }

            fn fetch_optional<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxFuture<'e, Result<Option<<$db as Database>::Row>, Error>>
            where
                'c: 'e,
                E: 'q + Execute<'q, $db>,
            {
                Box::pin(async move {
                    let before = self.start();
                    let result = self.raw_mut().fetch_optional(query).await;
                    self.settle(before, &result);
                    result
                })
            }

            fn prepare_with<'e>(
                self,
                sql: SqlStr,
                parameters: &'e [<$db as Database>::TypeInfo],
            ) -> BoxFuture<'e, Result<<$db as Database>::Statement, Error>>
            where
                'c: 'e,
            {
                Box::pin(async move {
                    let before = self.start();
                    let result = self.raw_mut().prepare_with(sql, parameters).await;
                    self.settle(before, &result);
                    result
                })
            }

            #[doc(hidden)]
            fn describe<'e>(self, sql: SqlStr) -> BoxFuture<'e, Result<sqlx::Describe<$db>, Error>>
            where
                'c: 'e,
            {
                Box::pin(async move {
                    let before = self.start();
                    let result = self.raw_mut().describe(sql).await;
                    self.settle(before, &result);
                    result
                })
            }
        }
    };
}

conn_executor!("postgres", sqlx::Postgres);
conn_executor!("mysql", sqlx::MySql);
conn_executor!("sqlite", sqlx::Sqlite);

#[cfg(test)]
mod cores_tests;

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use crate::sql::{SqlitePool, SqlitePoolOptions};
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use sqlx::sqlite::SqliteConnectOptions;

    #[test]
    fn in_memory_sqlite_options_are_recognised() {
        let parse = |url: &str| url.parse::<SqliteConnectOptions>().unwrap();
        assert!(super::in_memory(&parse("sqlite::memory:")));
        assert!(super::in_memory(&parse("sqlite://named.db?mode=memory")));
        assert!(!super::in_memory(&parse("sqlite://file.db")));
    }

    use std::sync::atomic::Ordering;

    use sqlx::{ConnectOptions as _, Connection as _};

    use super::CheckpointPlan;

    fn plan(
        period_ms: u64,
        skip_below: u64,
        truncate_above: u64,
        idle_ticks: u32,
    ) -> CheckpointPlan {
        CheckpointPlan {
            period: Duration::from_millis(period_ms),
            skip_below,
            truncate_above,
            idle_ticks,
        }
    }

    /// A WAL file pool with no reaper, so the checkpointer is its only task.
    async fn file_pool(dir: &Path, plan: CheckpointPlan) -> SqlitePool {
        let url = format!("sqlite://{}", dir.join("w.db").display());
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .idle_timeout(None)
            .max_lifetime(None)
            .checkpoint_plan(plan)
            .connect_with(crate::sql::pool::sqlite_connect_options(&url).unwrap())
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (v TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    fn stats(pool: &SqlitePool) -> &super::CheckpointStats {
        &pool
            .shared
            .wal
            .as_ref()
            .expect("a file pool checkpoints")
            .stats
    }

    async fn write(pool: &SqlitePool, rows: usize) {
        for _ in 0..rows {
            sqlx::query("INSERT INTO t (v) VALUES (?)")
                .bind("x".repeat(2000))
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// A reader holding its snapshot, so SQLite cannot reset the WAL.
    async fn hold_snapshot(dir: &Path) -> sqlx::SqliteConnection {
        let mut c = SqliteConnectOptions::new()
            .filename(dir.join("w.db"))
            .connect()
            .await
            .unwrap();
        sqlx::query("BEGIN").execute(&mut c).await.unwrap();
        let _: i64 = sqlx::query_scalar("SELECT count(*) FROM t")
            .fetch_one(&mut c)
            .await
            .unwrap();
        c
    }

    fn wal_len(dir: &Path) -> u64 {
        fs::metadata(dir.join("w.db-wal")).map_or(0, |m| m.len())
    }

    /// Below the truncate threshold a tick is PASSIVE: it takes no write lock,
    /// so a long reader does not turn it into a writer stall.
    #[tokio::test]
    async fn passive_ticks_do_not_block_writers() {
        let dir = tempfile::tempdir().unwrap();
        let pool = file_pool(dir.path(), plan(20, 0, u64::MAX, 1000)).await;
        let reader = hold_snapshot(dir.path()).await;
        let (mut total, mut slow) = (0u32, 0u32);
        let end = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < end {
            let t = Instant::now();
            write(&pool, 1).await;
            total += 1;
            if t.elapsed() > Duration::from_millis(90) {
                slow += 1;
            }
        }
        drop(reader);
        let s = stats(&pool);
        assert!(s.passive.load(Ordering::Relaxed) > 0, "no tick ran");
        assert_eq!(
            s.truncate.load(Ordering::Relaxed),
            0,
            "truncated below the threshold"
        );
        assert!(
            slow * 5 < total,
            "{slow} of {total} writes waited on a checkpoint"
        );
        pool.close().await;
    }

    /// TRUNCATE only once the WAL passes the threshold; then the WAL is bounded.
    #[tokio::test]
    async fn the_checkpoint_truncates_only_above_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let pool = file_pool(dir.path(), plan(20, 0, 4 << 20, 1000)).await;
        let reader = hold_snapshot(dir.path()).await;
        write(&pool, 32).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let s = stats(&pool);
        assert!(s.passive.load(Ordering::Relaxed) > 0, "no passive tick");
        assert_eq!(
            s.truncate.load(Ordering::Relaxed),
            0,
            "truncated a {} byte WAL",
            wal_len(dir.path())
        );
        write(&pool, 2000).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            s.truncate.load(Ordering::Relaxed) > 0,
            "never truncated a {} byte WAL",
            wal_len(dir.path())
        );
        drop(reader);
        // A slow disk takes seconds here; a WAL that never shrinks still fails.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut wal = wal_len(dir.path());
        while wal >= 1 << 20 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            wal = wal_len(dir.path());
        }
        assert!(wal < 1 << 20, "WAL still {wal} bytes once the reader left");
        pool.close().await;
    }

    /// The first connection switches the file to WAL alone: a checkpoint
    /// connection beside it makes that fail with "database is locked".
    #[tokio::test]
    async fn the_checkpointer_waits_for_the_first_connection() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("later");
        let url = format!("sqlite://{}", sub.join("w.db").display());
        let pool = SqlitePoolOptions::new()
            .checkpoint_plan(plan(20, 0, u64::MAX, 1000))
            .connect_lazy_with(crate::sql::pool::sqlite_connect_options(&url).unwrap());
        let started = || {
            let wal = pool.shared.wal.as_ref().unwrap();
            wal.started.load(Ordering::Relaxed)
        };
        assert!(pool.acquire().await.is_err(), "connected without a folder");
        assert!(!started(), "started before any connection was open");
        fs::create_dir(&sub).unwrap();
        drop(pool.acquire().await.unwrap());
        assert!(started(), "never started");
        pool.close().await;
    }

    /// `close` waits for the checkpointer, which closes its connection.
    #[tokio::test(flavor = "current_thread")]
    async fn close_waits_for_the_checkpointer() {
        let dir = tempfile::tempdir().unwrap();
        let pool = file_pool(dir.path(), plan(20, 0, u64::MAX, 1000)).await;
        write(&pool, 10).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let s = Arc::clone(&pool.shared.wal.as_ref().unwrap().stats);
        assert!(
            s.open.load(Ordering::Relaxed),
            "the checkpoint connection never opened"
        );
        // Detach every connection: `close` then has nothing else to wait on.
        let mut detached = Vec::new();
        while pool.num_idle() > 0 {
            detached.push(pool.acquire().await.unwrap().detach());
        }
        assert_eq!(pool.size(), 0);
        // Longer than `CLOSE_TIMEOUT`: a checkpointer that never stops fails `stopped` below.
        let closed = tokio::time::timeout(super::CLOSE_TIMEOUT * 6, pool.close()).await;
        assert!(closed.is_ok(), "close hung on the checkpointer");
        assert!(
            s.stopped.load(Ordering::Relaxed),
            "close returned before the checkpointer stopped"
        );
        assert!(!s.open.load(Ordering::Relaxed));
        for c in detached {
            c.close().await.unwrap();
        }
        assert_eq!(
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks(),
            0
        );
    }

    /// Once its pool is dropped or closed, the checkpointer never brings a deleted file back.
    #[tokio::test]
    async fn a_dropped_or_closed_pool_never_recreates_a_purged_file() {
        for close in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let pool = file_pool(dir.path(), plan(20, 0, u64::MAX, 1000)).await;
            write(&pool, 10).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            if close {
                pool.close().await;
            }
            drop(pool);
            // Windows refuses to delete a file a closing connection still holds.
            for _ in 0..100 {
                for f in ["w.db", "w.db-wal", "w.db-shm"] {
                    let _ = fs::remove_file(dir.path().join(f));
                }
                if !dir.path().join("w.db").exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                !dir.path().join("w.db").exists(),
                "not deleted (close: {close})"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                !dir.path().join("w.db").exists(),
                "recreated (close: {close})"
            );
        }
    }

    /// With nothing to checkpoint, the connection closes after the idle ticks.
    #[tokio::test]
    async fn an_idle_pool_closes_its_checkpoint_connection() {
        let dir = tempfile::tempdir().unwrap();
        let pool = file_pool(dir.path(), plan(20, 1 << 30, u64::MAX, 3)).await;
        write(&pool, 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s = stats(&pool);
        assert_eq!(
            s.opened.load(Ordering::Relaxed),
            1,
            "opened once, to check the journal mode"
        );
        assert!(
            !s.open.load(Ordering::Relaxed),
            "still open after the idle ticks"
        );
        assert_eq!(
            s.passive.load(Ordering::Relaxed) + s.truncate.load(Ordering::Relaxed),
            0
        );
        pool.close().await;
    }

    /// A pool on a database not in WAL mode stops its checkpointer.
    #[tokio::test]
    async fn the_checkpointer_stops_without_wal() {
        let dir = tempfile::tempdir().unwrap();
        let opts = SqliteConnectOptions::new()
            .filename(dir.path().join("w.db"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .idle_timeout(None)
            .max_lifetime(None)
            .checkpoint_plan(plan(20, 0, u64::MAX, 1000))
            .connect_with(opts)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let s = stats(&pool);
        assert!(
            s.stopped.load(Ordering::Relaxed),
            "still checkpointing a rollback-journal database"
        );
        assert_eq!(s.passive.load(Ordering::Relaxed), 0);
        pool.close().await;
    }
}
