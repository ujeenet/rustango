//! Job workers for every active tenant, under one budget per process.
//!
//! Each tenant's jobs stay in its own `rustango_jobs` and run on its own
//! pool. One supervisor follows the registry: a tenant created or
//! reactivated later gets workers without a restart, and a removed or
//! parked one stops.
//!
//! ```ignore
//! use rustango::jobs::{JobRegistry as _, JobSink as _, TenantJobs};
//!
//! let jobs = TenantJobs::new().workers(NonZeroUsize::new(8).unwrap());
//! jobs.register::<WelcomeEmail>().await;
//! Cli::new().tenancy().tenant_jobs(jobs.clone()) /* … */ .run().await?;
//!
//! // In a handler (`Extension(jobs): Extension<TenantJobs>`):
//! jobs.on(&t).dispatch(&WelcomeEmail { to }).await?;
//! ```
//!
//! ## How workers find work
//!
//! An idle tenant is probed with one plain read, on its cached pool or on
//! a small pool that is closed after the probe. The wait between probes
//! doubles up to [`TenantJobs::idle_poll_max`]. A dispatch through
//! [`TenantJobs::on`] in this process wakes its tenant at once, and a busy
//! tenant is probed again after each slice of jobs. The org list is read
//! again when this process writes it, when the registry fingerprint moves,
//! and at least every `org_change_settles_within`.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::pg::{self, QueueCore, TableShape, Worker};
use super::{
    DeadLetterFn, Dispatch, Enqueued, Job, JobCtx, JobDeadLetter, JobError, JobId, JobRegistry,
    JobSink, Running, StopSignal,
};
use crate::core::tenant::{Org, TenantSlug};
use crate::sql::Pool;
use crate::tenancy::{TenancyError, TenantDb, TenantPools};

/// Jobs one slice runs before the tenant goes to the back of the line.
const SLICE_JOBS: usize = 8;
/// Time one slice may take before the tenant goes to the back of the line.
const SLICE_TIME: Duration = Duration::from_millis(250);
/// Bound on resolving a tenant's pool and on one probe.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// First and last wait of an idle tenant's backoff.
const IDLE_FIRST: Duration = Duration::from_secs(1);
/// Backoff bounds of a tenant whose tables are missing.
const NOT_MIGRATED: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(300));
/// Backoff bounds of a tenant that fails.
const FAILING: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(300));
/// A tenant missing its tables this long is logged as a warning.
const NOT_MIGRATED_WARN: Duration = Duration::from_secs(600);
/// The widest spread of the first probes after `start`.
const START_SPREAD: Duration = Duration::from_secs(60);
/// How often the registry fingerprint and the list age are checked.
const REGISTRY_TICK: Duration = Duration::from_secs(1);

// ------------------------------------------------------------------ JobTenant

/// The tenant whose worker runs a job: [`JobCtx::tenant`].
#[derive(Clone)]
#[non_exhaustive]
pub struct JobTenant {
    slug: TenantSlug,
    pool: Pool,
}

impl JobTenant {
    pub(crate) fn new(slug: TenantSlug, pool: Pool) -> Self {
        Self { slug, pool }
    }

    /// The tenant's slug and registry id.
    #[must_use]
    pub fn slug(&self) -> &TenantSlug {
        &self.slug
    }

    /// The tenant's pool the job runs on.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }
}

impl std::fmt::Debug for JobTenant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobTenant")
            .field("slug", &self.slug)
            .finish_non_exhaustive()
    }
}

mod sealed {
    pub trait Sealed {
        /// The tenant's pool and the tenant as it was resolved.
        fn target(&self) -> (&crate::sql::Pool, Option<&crate::core::tenant::TenantSlug>);
    }
}

/// One tenant and its pool, as [`TenantJobs::on`] takes it: a request's
/// [`Tenant`](crate::tenancy::extractors::Tenant) or
/// [`TenantScope`](crate::tenancy::extractors::TenantScope), or a job's
/// [`JobTenant`]. The tenant is the one resolved, never the caller-editable
/// `org` field. Sealed.
pub trait TenantBound: sealed::Sealed {}

impl<DB: TenantDb> sealed::Sealed for crate::tenancy::extractors::Tenant<DB> {
    fn target(&self) -> (&Pool, Option<&TenantSlug>) {
        (self.pool(), self.bound())
    }
}
impl<DB: TenantDb> TenantBound for crate::tenancy::extractors::Tenant<DB> {}

impl sealed::Sealed for crate::tenancy::extractors::TenantScope {
    fn target(&self) -> (&Pool, Option<&TenantSlug>) {
        (self.pool(), self.bound())
    }
}
impl TenantBound for crate::tenancy::extractors::TenantScope {}

impl sealed::Sealed for JobTenant {
    fn target(&self) -> (&Pool, Option<&TenantSlug>) {
        (&self.pool, Some(&self.slug))
    }
}
impl TenantBound for JobTenant {}

// ------------------------------------------------------------------ TenantJobs

/// The supervisor's settings, fixed at `start`.
#[derive(Clone)]
struct Config {
    workers: NonZeroUsize,
    per_tenant: NonZeroUsize,
    idle_poll_max: Duration,
    heartbeat: Duration,
    reclaim_after: Option<Duration>,
    shutdown_grace: Duration,
}

/// What every clone of one [`TenantJobs`] shares.
struct Shared {
    core: QueueCore,
    dead_letter: Arc<Mutex<Option<DeadLetterFn>>>,
    /// The running supervisor's wake channel: a dispatch here names its tenant.
    wake: std::sync::Mutex<Option<mpsc::UnboundedSender<i64>>>,
    /// Table shapes by tenant id and pool scope, shared by dispatch and workers.
    shapes: std::sync::Mutex<HashMap<(i64, u64), TableShape>>,
    prefix: String,
    #[cfg(feature = "testkit")]
    stats: Stats,
}

impl Shared {
    fn shape(&self, org_id: i64, pool: &Pool) -> TableShape {
        self.shapes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((org_id, pool.scope_key()))
            .or_default()
            .clone()
    }

    /// Forget a tenant's shapes: it left, or its tables appeared.
    fn forget_shapes(&self, org_id: i64) {
        self.shapes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _), _| *id != org_id);
    }

    fn wake(&self, org_id: i64) {
        if let Some(tx) = self
            .wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let _ = tx.send(org_id);
        }
    }
}

/// Probe and pool counters for tests.
#[cfg(feature = "testkit")]
#[derive(Default)]
struct Stats {
    probes: std::sync::atomic::AtomicU64,
    own_pools: std::sync::atomic::AtomicU64,
}

/// Job workers for every active tenant: register job types once, then
/// [`Self::start`] (or `Cli::tenant_jobs`). Cheap to clone; clones share
/// handlers and workers. See the [module docs](self).
#[derive(Clone)]
pub struct TenantJobs {
    config: Config,
    shared: Arc<Shared>,
}

impl Default for TenantJobs {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TenantJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantJobs")
            .field("workers", &self.config.workers)
            .field("per_tenant", &self.config.per_tenant)
            .field("idle_poll_max", &self.config.idle_poll_max)
            .finish_non_exhaustive()
    }
}

impl TenantJobs {
    /// 8 workers, 1 job at a time per tenant, idle tenants probed at
    /// least every 5 minutes.
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: Config {
                workers: NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN),
                per_tenant: NonZeroUsize::MIN,
                idle_poll_max: Duration::from_secs(300),
                heartbeat: pg::DEFAULT_HEARTBEAT,
                reclaim_after: Some(pg::DEFAULT_RECLAIM_AFTER),
                shutdown_grace: super::DEFAULT_SHUTDOWN_GRACE,
            },
            shared: Arc::new(Shared {
                core: QueueCore::default(),
                dead_letter: Arc::default(),
                wake: std::sync::Mutex::new(None),
                shapes: std::sync::Mutex::default(),
                prefix: pg::worker_id_prefix(),
                #[cfg(feature = "testkit")]
                stats: Stats::default(),
            }),
        }
    }

    /// Jobs running at once in this process, over all tenants. Default 8.
    #[must_use]
    pub fn workers(mut self, n: NonZeroUsize) -> Self {
        self.config.workers = n;
        self
    }

    /// Jobs of one tenant running at once in this process. Default 1.
    /// With several processes a tenant runs up to this many per process.
    #[must_use]
    pub fn per_tenant(mut self, n: NonZeroUsize) -> Self {
        self.config.per_tenant = n;
        self
    }

    /// The longest wait between probes of an idle tenant, so the longest
    /// pickup of a job another process dispatched to it. Default 5 minutes;
    /// a dispatch through [`Self::on`] in this process is picked up at once.
    #[must_use]
    pub fn idle_poll_max(mut self, max: Duration) -> Self {
        self.config.idle_poll_max = max.max(Duration::from_millis(10));
        self
    }

    /// How often a running job refreshes its lock. Default 10 seconds.
    #[must_use]
    pub fn heartbeat_interval(mut self, every: Duration) -> Self {
        self.config.heartbeat = every.max(Duration::from_millis(1));
        self
    }

    /// Unlock a tenant's rows locked longer than `older_than`, checked at
    /// each probe of it. Raised to the pool acquire timeout plus three
    /// heartbeats. Default 5 minutes.
    #[must_use]
    pub fn reclaim_stuck_after(mut self, older_than: Duration) -> Self {
        self.config.reclaim_after = Some(older_than);
        self
    }

    /// Never unlock stuck rows; see `DatabaseJobQueue::reclaim_stuck_jobs`.
    #[must_use]
    pub fn no_reclaim(mut self) -> Self {
        self.config.reclaim_after = None;
        self
    }

    /// How long a stop lets running jobs finish, one deadline for all
    /// tenants. Default [`super::DEFAULT_SHUTDOWN_GRACE`].
    #[must_use]
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.config.shutdown_grace = grace;
        self
    }

    /// Called for a job that runs out of attempts or fails fatally, with
    /// [`JobDeadLetter::tenant`] set. The job is already in its tenant's
    /// `rustango_jobs_failed`.
    pub async fn on_dead_letter<F, Fut>(&self, callback: F)
    where
        F: Fn(JobDeadLetter) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let boxed: DeadLetterFn = Arc::new(move |dl| Box::pin(callback(dl)));
        *self.shared.dead_letter.lock().await = Some(boxed);
    }

    /// The queue of `tenant`, on its pool: a request's tenant, or a job's
    /// [`JobCtx::tenant`]. Inside an `atomic` block on that pool the job
    /// joins the block and is woken after the commit.
    #[must_use]
    pub fn on<T: TenantBound>(&self, tenant: &T) -> TenantQueue {
        let (pool, slug) = tenant.target();
        TenantQueue {
            shared: Arc::clone(&self.shared),
            pool: pool.clone(),
            tenant: slug.cloned(),
        }
    }

    /// The queue of `org`, for code that holds an `Org`, such as a
    /// scheduled task.
    ///
    /// # Errors
    /// [`TenancyError::Validation`] for an org with no id (not read from
    /// the registry), else as [`TenantPools::scoped_pool`].
    pub async fn for_org<DB: TenantDb>(
        &self,
        org: &Org,
        pools: &TenantPools<DB>,
    ) -> Result<TenantQueue, TenancyError> {
        let slug = TenantSlug::of(org).ok_or_else(|| {
            TenancyError::Validation(format!(
                "org `{}` has no id; read it from the registry first",
                org.slug
            ))
        })?;
        let pool = pools.scoped_pool(org).await?;
        Ok(TenantQueue {
            shared: Arc::clone(&self.shared),
            pool,
            tenant: Some(slug),
        })
    }

    /// Start the workers for every active tenant of `pools`. One running
    /// set per `TenantJobs`; stop it with [`TenantWorkers::shutdown`].
    ///
    /// # Errors
    /// [`JobError::Queue`] when this `TenantJobs` already runs.
    pub async fn start<DB: TenantDb>(
        &self,
        pools: Arc<TenantPools<DB>>,
    ) -> Result<TenantWorkers, JobError> {
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut wake = self
                .shared
                .wake
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if wake.as_ref().is_some_and(|w| !w.is_closed()) {
                return Err(JobError::Queue(
                    "these tenant job workers already run; shut them down first".into(),
                ));
            }
            *wake = Some(tx);
        }
        // A tenant a migration run parks stops here too, in any binary.
        pools.watch_maintenance();
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let supervisor = Supervisor::new(pools, Arc::clone(&self.shared), self.config.clone());
        let task = tokio::spawn(supervisor.run(rx, stop_rx));
        Ok(TenantWorkers {
            stop,
            task: Mutex::new(Some(task)),
            shared: Arc::clone(&self.shared),
        })
    }

    /// Probes run and pools opened only for a probe, for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn probe_stats(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        let s = &self.shared.stats;
        (
            s.probes.load(Ordering::Relaxed),
            s.own_pools.load(Ordering::Relaxed),
        )
    }
}

impl JobRegistry for TenantJobs {
    async fn register<T: Job>(&self) {
        self.shared.core.registry.lock().await.register::<T>();
    }

    async fn register_with<T, F, Fut>(&self, run: F)
    where
        T: Job,
        F: Fn(T, JobCtx) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), JobError>> + Send + 'static,
    {
        self.shared
            .core
            .registry
            .lock()
            .await
            .register_with::<T, F, Fut>(run);
    }
}

/// One tenant's queue, from [`TenantJobs::on`] or [`TenantJobs::for_org`].
#[non_exhaustive]
pub struct TenantQueue {
    shared: Arc<Shared>,
    pool: Pool,
    tenant: Option<TenantSlug>,
}

impl TenantQueue {
    fn shape(&self) -> TableShape {
        let id = self.tenant.as_ref().map_or(0, |t| t.org_id);
        self.shared.shape(id, &self.pool)
    }
}

impl JobSink for TenantQueue {
    async fn dispatch<T: Job>(&self, payload: &T) -> Result<(), JobError> {
        self.enqueue(payload, Dispatch::now()).await.map(drop)
    }

    async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        let shared = Arc::clone(&self.shared);
        let org_id = self.tenant.as_ref().map(|t| t.org_id);
        let shape = self.shape();
        self.shared
            .core
            .enqueue_on(&self.pool, &shape, payload, opts, move || {
                if let Some(id) = org_id {
                    shared.wake(id);
                }
            })
            .await
    }

    async fn cancel(&self, id: &JobId) -> Result<bool, JobError> {
        self.shared
            .core
            .cancel_on(&self.pool, &self.shape(), id)
            .await
    }
}

/// Running tenant workers, from [`TenantJobs::start`].
pub struct TenantWorkers {
    stop: tokio::sync::watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shared: Arc<Shared>,
}

impl TenantWorkers {
    /// Stop every tenant's jobs at once under one grace period, then hand
    /// the aborted ones back on the pools they ran on. Idempotent.
    pub async fn shutdown(&self) {
        let Some(task) = self.task.lock().await.take() else {
            return;
        };
        let _ = self.stop.send(true);
        if let Err(e) = task.await {
            tracing::error!(target: "rustango::jobs::tenant", error = %e, "tenant job supervisor ended badly");
        }
        *self
            .shared
            .wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

// ------------------------------------------------------------------ supervisor

/// A running job's row lease: handed back on the pool it ran on if aborted.
#[derive(Clone)]
struct Lease {
    locked_by: String,
    pool: Arc<std::sync::Mutex<Option<Pool>>>,
}

/// Why a tenant cannot run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Busy,
    NotMigrated,
    Denied,
    Failing,
    Parked,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Busy => "busy",
            Self::NotMigrated => "not_migrated",
            Self::Denied => "denied",
            Self::Failing => "failing",
            Self::Parked => "parked",
        }
    }
}

struct TenantState {
    org: Org,
    slug: TenantSlug,
    permit: Arc<Semaphore>,
    running: Running<Lease>,
    phase: Phase,
    backoff: Duration,
    /// When the tenant is next probed; `None` while saturated.
    next: Option<Instant>,
    /// A turn found the tenant permit taken: re-queue it when one ends.
    saturated: bool,
    since: Instant,
}

/// What one turn did.
enum Outcome {
    Ran,
    Idle(Option<Duration>),
    NotMigrated,
    Denied(String),
    Failing { error: String, relist: bool },
    Parked,
}

struct TurnDone {
    org_id: i64,
    outcome: Outcome,
}

struct Supervisor<DB: TenantDb> {
    pools: Arc<TenantPools<DB>>,
    shared: Arc<Shared>,
    config: Config,
    global: Arc<Semaphore>,
    tenants: HashMap<i64, TenantState>,
    heap: BinaryHeap<Reverse<(Instant, i64)>>,
    done_tx: mpsc::UnboundedSender<TurnDone>,
    done_rx: Option<mpsc::UnboundedReceiver<TurnDone>>,
    /// The last org list read, before the maintenance set is applied.
    listed: Vec<Org>,
    listed_at: Option<Instant>,
    fingerprint: Option<crate::core::tenant::OrgGeneration>,
    fingerprint_at: Option<Instant>,
    fault_relist_at: Option<Instant>,
    seq: u64,
    started: Instant,
}

impl<DB: TenantDb> Supervisor<DB> {
    fn new(pools: Arc<TenantPools<DB>>, shared: Arc<Shared>, config: Config) -> Self {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        Self {
            pools,
            shared,
            global: Arc::new(Semaphore::new(config.workers.get())),
            config,
            tenants: HashMap::new(),
            heap: BinaryHeap::new(),
            done_tx,
            done_rx: Some(done_rx),
            listed: Vec::new(),
            listed_at: None,
            fingerprint: None,
            fingerprint_at: None,
            fault_relist_at: None,
            seq: 0,
            started: Instant::now(),
        }
    }

    async fn run(
        mut self,
        mut wakes: mpsc::UnboundedReceiver<i64>,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut done = self.done_rx.take().expect("one run");
        let mut org_writes = crate::tenancy::resolver::org_writes();
        let mut maintenance = self.pools.maintenance_changes();
        let mut tick = tokio::time::interval(REGISTRY_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        self.relist().await;
        loop {
            self.start_due_turns();
            let next = self.next_wake();
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                Some(d) = done.recv() => self.on_done(d),
                Some(id) = wakes.recv() => self.wake(id),
                Ok(()) = maintenance.changed() => self.apply_list(),
                Ok(()) = org_writes.changed() => self.relist().await,
                () = tokio::time::sleep_until(next) => {}
                _ = tick.tick() => self.poll_registry().await,
            }
        }
        self.stop_all().await;
    }

    /// When the earliest probe is due, if a worker is free for it.
    fn next_wake(&self) -> Instant {
        let far = Instant::now() + Duration::from_secs(3600);
        if self.global.available_permits() == 0 {
            return far;
        }
        self.heap.peek().map_or(far, |Reverse((at, _))| *at)
    }

    fn schedule(&mut self, org_id: i64, at: Instant) {
        if let Some(t) = self.tenants.get_mut(&org_id) {
            // Never later than a probe already due.
            if t.next.is_some_and(|n| n <= at) {
                return;
            }
            t.next = Some(at);
            self.heap.push(Reverse((at, org_id)));
        }
    }

    fn wake(&mut self, org_id: i64) {
        if let Some(t) = self.tenants.get_mut(&org_id) {
            t.backoff = Duration::ZERO;
        }
        self.schedule(org_id, Instant::now());
    }

    /// Start a turn for every due tenant a worker is free for.
    fn start_due_turns(&mut self) {
        let now = Instant::now();
        while let Some(&Reverse((at, org_id))) = self.heap.peek() {
            if at > now {
                return;
            }
            let Some(t) = self.tenants.get_mut(&org_id) else {
                self.heap.pop();
                continue;
            };
            // A stale entry: the tenant was moved to another time.
            if t.next != Some(at) {
                self.heap.pop();
                continue;
            }
            let Ok(tenant_permit) = Arc::clone(&t.permit).try_acquire_owned() else {
                // Its running job re-queues it when it ends.
                self.heap.pop();
                t.next = None;
                t.saturated = true;
                continue;
            };
            let Ok(global) = Arc::clone(&self.global).try_acquire_owned() else {
                return;
            };
            self.heap.pop();
            t.next = None;
            self.seq += 1;
            let lease = Lease {
                locked_by: format!("{}:t{org_id}:j{}", self.shared.prefix, self.seq),
                pool: Arc::default(),
            };
            let turn = Turn {
                pools: Arc::clone(&self.pools),
                shared: Arc::clone(&self.shared),
                config: self.config.clone(),
                org: t.org.clone(),
                slug: t.slug.clone(),
                lease: lease.clone(),
                stop: t.running.signal(),
                done: self.done_tx.clone(),
                permits: (global, tenant_permit),
            };
            t.running.spawn(lease, turn.run());
        }
    }

    fn on_done(&mut self, done: TurnDone) {
        let now = Instant::now();
        let idle_max = self.config.idle_poll_max;
        let Some(t) = self.tenants.get_mut(&done.org_id) else {
            return;
        };
        let (phase, wait) = match done.outcome {
            Outcome::Ran => {
                t.backoff = Duration::ZERO;
                (Phase::Busy, Duration::ZERO)
            }
            Outcome::Idle(due_in) => {
                t.backoff = grow(t.backoff, (IDLE_FIRST, idle_max));
                let wait = due_in.map_or(t.backoff, |d| d.min(t.backoff));
                (Phase::Idle, wait)
            }
            Outcome::NotMigrated => {
                if t.phase != Phase::NotMigrated {
                    t.backoff = Duration::ZERO;
                    // Its tables may come with other columns.
                    self.shared.forget_shapes(done.org_id);
                }
                t.backoff = grow(t.backoff, NOT_MIGRATED);
                (Phase::NotMigrated, t.backoff)
            }
            Outcome::Denied(error) => {
                if t.phase != Phase::Denied {
                    tracing::error!(
                        target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
                        state = "denied", error = %error,
                        "the tenant's login may not use its job tables; run \
                         `ensure-tenant-roles --tenant {}`", t.slug.slug
                    );
                }
                t.backoff = grow(t.backoff, FAILING);
                (Phase::Denied, t.backoff)
            }
            Outcome::Failing { error, relist } => {
                if t.phase != Phase::Failing {
                    t.backoff = Duration::ZERO;
                }
                t.backoff = grow(t.backoff, FAILING);
                if t.phase != Phase::Failing {
                    tracing::warn!(
                        target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
                        state = "failing", error = %error, retry_in = ?t.backoff,
                        "tenant job worker failed; retrying with backoff"
                    );
                }
                if relist
                    && self
                        .fault_relist_at
                        .is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
                {
                    self.fault_relist_at = Some(now);
                    // Read on the next registry tick: maybe its URL moved.
                    self.listed_at = None;
                }
                (Phase::Failing, t.backoff)
            }
            Outcome::Parked => (Phase::Parked, idle_max),
        };
        if phase != t.phase {
            log_phase(t, phase);
            t.phase = phase;
            t.since = now;
        } else if phase == Phase::NotMigrated && t.since.elapsed() >= NOT_MIGRATED_WARN {
            tracing::warn!(
                target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
                state = "not_migrated", "tenant still has no job tables; run its migrations"
            );
            t.since = now;
        }
        let at = now + jitter(wait);
        let saturated = std::mem::take(&mut t.saturated);
        self.schedule(done.org_id, at);
        if saturated {
            self.schedule(done.org_id, now);
        }
    }

    /// Read the org fingerprint when due, and the list when it moved or is
    /// older than the resolver's settle bound.
    async fn poll_registry(&mut self) {
        let settle = crate::tenancy::resolver::org_change_settles_within();
        let mut relist = self.listed_at.is_none_or(|at| at.elapsed() >= settle);
        if let Some(every) = crate::tenancy::resolver::gen_check_every() {
            if self.fingerprint_at.is_none_or(|at| at.elapsed() >= every) {
                self.fingerprint_at = Some(Instant::now());
                let registry = self.pools.registry_pool();
                if let Ok(Ok(fp)) = tokio::time::timeout(
                    STEP_TIMEOUT,
                    crate::core::tenant::org_generation(&registry),
                )
                .await
                {
                    relist |= self.fingerprint.is_some_and(|seen| seen != fp);
                    self.fingerprint = Some(fp);
                }
            }
        }
        if relist {
            self.relist().await;
        }
    }

    /// Read the active orgs again, then follow them.
    async fn relist(&mut self) {
        let read = tokio::time::timeout(
            STEP_TIMEOUT,
            crate::tenancy::sweep::active_tenants_reporting(self.pools.as_ref()),
        )
        .await;
        self.listed_at = Some(Instant::now());
        match read {
            Ok(Ok((orgs, bad))) => {
                for row in bad {
                    tracing::warn!(target: "rustango::jobs::tenant", slug = %row.slug, "unreadable org row; no job workers for it");
                }
                self.listed = orgs;
                self.apply_list();
            }
            Ok(Err(e)) => {
                tracing::warn!(target: "rustango::jobs::tenant", error = %e, "reading the org list failed; tenants unchanged");
            }
            Err(_) => {
                tracing::warn!(target: "rustango::jobs::tenant", "reading the org list timed out; tenants unchanged");
            }
        }
    }

    /// Follow the last list minus the tenants in maintenance: new ones are
    /// probed, gone ones stop, edited ones resolve their new pool next turn.
    fn apply_list(&mut self) {
        let parked: std::collections::HashSet<String> =
            self.pools.tenants_in_maintenance().into_iter().collect();
        let mut keep = std::collections::HashSet::new();
        let first = self.listed_at.is_some() && self.tenants.is_empty();
        let spread = START_SPREAD.min(self.config.idle_poll_max);
        let listed = std::mem::take(&mut self.listed);
        for org in &listed {
            let Some(slug) = TenantSlug::of(org) else {
                continue;
            };
            if parked.contains(&org.slug) {
                continue;
            }
            keep.insert(slug.org_id);
            if let Some(t) = self.tenants.get_mut(&slug.org_id) {
                // Edited in place (URL, schema): the next turn resolves it.
                t.org = org.clone();
                continue;
            }
            let state = TenantState {
                org: org.clone(),
                slug: slug.clone(),
                permit: Arc::new(Semaphore::new(self.config.per_tenant.get())),
                running: Running::new().0,
                phase: Phase::Idle,
                backoff: Duration::ZERO,
                next: None,
                saturated: false,
                since: Instant::now(),
            };
            self.tenants.insert(slug.org_id, state);
            // Spread the first probes after a start; a later tenant at once.
            let wait = if first && self.started.elapsed() < spread {
                spread.mul_f64(unit_random())
            } else {
                Duration::ZERO
            };
            self.schedule(slug.org_id, Instant::now() + wait);
        }
        self.listed = listed;
        let gone: Vec<i64> = self
            .tenants
            .keys()
            .copied()
            .filter(|id| !keep.contains(id))
            .collect();
        for id in gone {
            if let Some(t) = self.tenants.remove(&id) {
                log_phase(&t, Phase::Parked);
                self.shared.forget_shapes(id);
                let grace = self.config.shutdown_grace;
                // Its queued jobs stay; they resume if it comes back.
                tokio::spawn(stop_tenant(t.running, Instant::now() + grace));
            }
        }
    }

    /// Stop every tenant under one deadline, then hand back aborted rows.
    async fn stop_all(&mut self) {
        let deadline = Instant::now() + self.config.shutdown_grace;
        let mut stops = tokio::task::JoinSet::new();
        for (_, t) in self.tenants.drain() {
            stops.spawn(stop_tenant(t.running, deadline));
        }
        while stops.join_next().await.is_some() {}
    }
}

/// Stop one tenant's running jobs by `deadline`; each aborted job's rows
/// go back on the pool it ran on.
async fn stop_tenant(running: Running<Lease>, deadline: Instant) {
    for lease in running.stop_by(deadline).await {
        let pool = lease
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(pool) = pool {
            pg::release_worker_rows(&pool, &lease.locked_by).await;
        }
    }
}

fn log_phase(t: &TenantState, phase: Phase) {
    match phase {
        Phase::Busy | Phase::Idle | Phase::Failing | Phase::Denied => {}
        Phase::NotMigrated => tracing::info!(
            target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
            state = phase.name(), "tenant has no job tables yet; checking again with backoff"
        ),
        Phase::Parked => tracing::info!(
            target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
            state = phase.name(), "tenant removed or in maintenance; its jobs pause"
        ),
    }
    if matches!(phase, Phase::Idle | Phase::Busy)
        && matches!(t.phase, Phase::Failing | Phase::Denied | Phase::NotMigrated)
    {
        tracing::info!(
            target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
            state = phase.name(), "tenant job worker recovered"
        );
    }
}

/// The next wait of a backoff within `(first, max)`.
fn grow(current: Duration, (first, max): (Duration, Duration)) -> Duration {
    if current.is_zero() {
        first.min(max)
    } else {
        current.saturating_mul(2).min(max)
    }
}

/// `wait` ±10 %, so tenants and processes do not probe in step.
fn jitter(wait: Duration) -> Duration {
    wait.mul_f64(0.9 + 0.2 * unit_random())
}

/// A number in `[0, 1)`, not for secrets.
fn unit_random() -> f64 {
    let bits = uuid::Uuid::new_v4().as_u128() >> 75;
    #[allow(clippy::cast_precision_loss)]
    let unit = bits as f64 / (1u64 << 53) as f64;
    unit
}

// ------------------------------------------------------------------ one turn

/// One tenant's turn on a worker: probe, reclaim, then a slice of jobs.
struct Turn<DB: TenantDb> {
    pools: Arc<TenantPools<DB>>,
    shared: Arc<Shared>,
    config: Config,
    org: Org,
    slug: TenantSlug,
    lease: Lease,
    stop: StopSignal,
    done: mpsc::UnboundedSender<TurnDone>,
    /// Held for the turn: a worker slot and one of the tenant's.
    permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}

impl<DB: TenantDb> Turn<DB> {
    async fn run(self) {
        let outcome = self.work().await;
        let _ = self.done.send(TurnDone {
            org_id: self.slug.org_id,
            outcome,
        });
        drop(self.permits);
    }

    fn worker(&self, pool: &Pool) -> Worker {
        Worker {
            id: self.lease.locked_by.clone(),
            heartbeat: self.config.heartbeat,
            shape: self.shared.shape(self.slug.org_id, pool),
            queue_name: None,
        }
    }

    async fn work(&self) -> Outcome {
        let bg =
            match tokio::time::timeout(STEP_TIMEOUT, self.pools.background_pool(&self.org)).await {
                Ok(Ok(bg)) => bg,
                Ok(Err(TenancyError::Maintenance { .. })) => return Outcome::Parked,
                Ok(Err(e)) => {
                    return Outcome::Failing {
                        relist: matches!(e, TenancyError::Driver(_) | TenancyError::Validation(_)),
                        error: e.to_string(),
                    }
                }
                Err(_) => {
                    return Outcome::Failing {
                        error: "resolving the tenant's pool timed out".into(),
                        relist: false,
                    }
                }
            };
        #[cfg(feature = "testkit")]
        {
            use std::sync::atomic::Ordering;
            self.shared.stats.probes.fetch_add(1, Ordering::Relaxed);
            if !bg.is_cached() {
                self.shared.stats.own_pools.fetch_add(1, Ordering::Relaxed);
            }
        }
        let worker = self.worker(bg.pool());
        let due = match tokio::time::timeout(STEP_TIMEOUT, pg::probe(bg.pool(), &worker)).await {
            Ok(Ok(due)) => due,
            Ok(Err(e)) => {
                bg.close().await;
                return fault(e);
            }
            Err(_) => {
                bg.close().await;
                return Outcome::Failing {
                    error: "probing the tenant's jobs timed out".into(),
                    relist: false,
                };
            }
        };
        if let Some(older_than) = self.reclaim_after() {
            if due.stale_lock(older_than) {
                match pg::reclaim_for(bg.pool(), &worker, older_than).await {
                    Ok(0) => {}
                    Ok(n) => tracing::warn!(
                        target: "rustango::jobs::tenant", slug = %self.slug.slug, reclaimed = n,
                        "unlocked jobs a dead worker left locked"
                    ),
                    Err(e) => {
                        bg.close().await;
                        return fault(e);
                    }
                }
                // Freed rows are claimable now.
                bg.close().await;
                return Outcome::Ran;
            }
        }
        if !due.is_due() {
            bg.close().await;
            return Outcome::Idle(due.wait());
        }
        // Work: run it on the cached pool, so only busy tenants hold one.
        let pool = if bg.is_cached() {
            bg.pool().clone()
        } else {
            bg.close().await;
            match tokio::time::timeout(STEP_TIMEOUT, self.pools.scoped_pool(&self.org)).await {
                Ok(Ok(pool)) => pool,
                Ok(Err(TenancyError::Maintenance { .. })) => return Outcome::Parked,
                Ok(Err(e)) => {
                    return Outcome::Failing {
                        error: e.to_string(),
                        relist: false,
                    }
                }
                Err(_) => {
                    return Outcome::Failing {
                        error: "resolving the tenant's pool timed out".into(),
                        relist: false,
                    }
                }
            }
        };
        *self
            .lease
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pool.clone());
        let worker = self.worker(&pool);
        match pg::run_slice(
            &pool,
            &self.shared.core.registry,
            &self.shared.dead_letter,
            &worker,
            &self.stop,
            &self.slug,
            (SLICE_JOBS, SLICE_TIME),
        )
        .await
        {
            Ok(0) => Outcome::Idle(None),
            Ok(_) => Outcome::Ran,
            Err(e) => fault(e),
        }
    }

    /// The reclaim threshold: above the acquire timeout plus three beats,
    /// so a heartbeat waiting for a connection never loses a live lease.
    fn reclaim_after(&self) -> Option<Duration> {
        let floor =
            self.pools.pool_config().database_pool_acquire_timeout + self.config.heartbeat * 3;
        self.config.reclaim_after.map(|d| d.max(floor))
    }
}

/// A job-store fault as the tenant's next state.
fn fault(e: JobError) -> Outcome {
    match &e {
        JobError::TableMissing { .. } => Outcome::NotMigrated,
        JobError::Store(crate::sql::ExecError::Driver(sqlx::Error::Database(d)))
            if is_denied(d.as_ref()) =>
        {
            Outcome::Denied(e.to_string())
        }
        _ => Outcome::Failing {
            error: e.to_string(),
            relist: false,
        },
    }
}

/// Postgres `42501` or MySQL `1142`: the login may not use the table.
fn is_denied(d: &dyn sqlx::error::DatabaseError) -> bool {
    if d.code().as_deref() == Some("42501") {
        return true;
    }
    #[cfg(feature = "mysql")]
    if let Some(my) = d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return my.number() == 1142;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_its_cap() {
        let cap = (Duration::from_secs(1), Duration::from_secs(5));
        let mut b = Duration::ZERO;
        let seen: Vec<u64> = (0..5)
            .map(|_| {
                b = grow(b, cap);
                b.as_secs()
            })
            .collect();
        assert_eq!(seen, [1, 2, 4, 5, 5]);
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        for _ in 0..1000 {
            let j = jitter(Duration::from_secs(100)).as_secs_f64();
            assert!((90.0..=110.0).contains(&j), "{j}");
        }
    }

    /// The closure shape takes the run's context on every registry.
    #[tokio::test]
    async fn register_with_hands_the_closure_its_ctx() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct J;
        impl Job for J {
            const NAME: &'static str = "tenant-test:j";
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }
        let jobs = TenantJobs::new();
        jobs.register_with(|_: J, ctx: JobCtx| async move {
            assert!(ctx.tenant().is_none());
            Ok(())
        })
        .await;
        assert!(jobs
            .shared
            .core
            .registry
            .lock()
            .await
            .lookup(J::NAME)
            .is_some());
    }
}
