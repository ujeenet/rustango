//! Job workers for every active tenant, under one budget per process.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::future::Future;
use std::num::{NonZeroU32, NonZeroUsize};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::pg::{self, jitter, unit_random, Claim, QueueCore, QueueFilter, TableShape, Worker};
use super::runs::{Retention, RunHistory, Turns};
use super::{
    DeadLetterFn, Dispatch, Enqueued, Job, JobCtx, JobDeadLetter, JobError, JobId, JobRegistry,
    JobSink, Origin, PayloadCodec, QueueName, Running, StopSignal,
};
use crate::core::tenant::{Org, StorageMode, TenantSlug};
use crate::sql::Pool;
use crate::tenancy::{TenancyError, TenantDb, TenantPools};

/// Jobs one slice runs before the tenant goes to the back of the line.
const SLICE_JOBS: usize = 8;
/// Time one slice may take before the tenant goes to the back of the line.
const SLICE_TIME: Duration = Duration::from_millis(250);
/// Bound on resolving a tenant's pool and on one probe.
const STEP_TIMEOUT: Duration = pg::STEP_TIMEOUT;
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
/// Probes at once, apart from the workers: a tenant that does not answer
/// never holds a job's slot.
const PROBES: usize = 4;
/// Slots of each [`SlowLine`], apart from the [`PROBES`], so a hung database
/// server with many tenants keeps no healthy one waiting.
const SLOW_PROBES: usize = 4;
/// How long a step of a probe may keep one of the [`PROBES`].
const PROBE_QUICK: Duration = Duration::from_millis(250);
/// How long a step may keep a slot of the [`Pace::Slow`] line: short, so a
/// tenant that answers late soon has its turn among those that never do.
const PROBE_SLOW: Duration = Duration::from_secs(1);
/// Ready hooks at once, on slots of their own: one that hangs holds neither
/// a probe nor a job's slot.
const HOOKS: usize = 4;
/// Bound on one run of a ready hook; its tenant's jobs wait that long.
const HOOK_TIMEOUT: Duration = Duration::from_secs(10);
/// Clean-ups of old rows at once, on slots of their own.
const CLEAN_UPS: usize = 2;
/// Most time one clean-up holds its tenant's turn.
const CLEAN_UP_TIME: Duration = Duration::from_secs(1);
/// How long past the grace aborted jobs' rows may take to go back: what the
/// history may take, and half a second to hand them back without it.
const RELEASE_BOUND: Duration = pg::RELEASE_HISTORY.saturating_add(Duration::from_millis(500));
/// First wait between list reads that tenant faults ask for; it doubles.
const FAULT_RELIST_FIRST: Duration = Duration::from_secs(1);
/// Backoff bounds of a tenant whose due jobs wait on a full limit.
const LIMIT_FULL: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(5));
/// The wait after a busy gate, doubling while it stays busy: its holder's
/// claim ends in milliseconds.
const GATE_BUSY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_millis(500));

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

/// A tenant with the [`TenantJobs`] whose workers run it: a run's origin,
/// and what a ready hook gets.
#[derive(Clone)]
pub(crate) struct TenantRun {
    tenant: JobTenant,
    shared: Arc<Shared>,
    /// The queue the run came from: a follow-up goes there too.
    queue: Option<QueueName>,
}

impl TenantRun {
    pub(crate) fn tenant(&self) -> &JobTenant {
        &self.tenant
    }

    pub(crate) fn queue(&self) -> TenantQueue {
        TenantQueue::of(&self.shared, &self.tenant, self.queue.clone())
    }
}

/// A tenant whose job tables are ready: what [`TenantJobs::on_tenant_ready`]
/// hands its hook. Use it inside the hook only: its pool may close after.
#[derive(Clone)]
#[non_exhaustive]
pub struct TenantReady {
    run: TenantRun,
}

impl TenantReady {
    /// The tenant, with its pool.
    #[must_use]
    pub fn tenant(&self) -> &JobTenant {
        &self.run.tenant
    }

    /// The tenant's pool, never the registry's.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        self.run.tenant.pool()
    }

    /// Queue a job for this tenant. Inside an `atomic` block on
    /// [`Self::pool`] it joins the block, and a worker wakes after the commit.
    ///
    /// # Errors
    /// As [`JobSink::enqueue`] on [`TenantJobs::on`].
    pub async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        self.run.queue().enqueue(payload, opts).await
    }
}

impl std::fmt::Debug for TenantReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantReady")
            .field("tenant", self.tenant())
            .finish_non_exhaustive()
    }
}

/// A hook of [`TenantJobs::on_tenant_ready`].
type ReadyHook = Arc<
    dyn Fn(TenantReady) -> Pin<Box<dyn Future<Output = Result<(), JobError>> + Send>> + Send + Sync,
>;

pub(crate) mod sealed {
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
    /// Named queues, apart from the unnamed one every tenant has.
    queues: Vec<QueueLimits>,
    /// [`TenantJobs::per_tenant_cluster`].
    cluster: Option<NonZeroU32>,
    idle_poll_max: Duration,
    heartbeat: Duration,
    reclaim_after: Option<Duration>,
    shutdown_grace: Duration,
    retention: Retention,
}

impl Config {
    /// The unnamed queue, then the named ones: a turn's queue is an index here.
    fn lanes(&self) -> Vec<Lane> {
        std::iter::once(Lane {
            name: None,
            per_tenant: self.per_tenant,
            workers: None,
        })
        .chain(self.queues.iter().map(|q| Lane {
            name: Some(q.name.clone()),
            per_tenant: q.per_tenant,
            workers: q.workers,
        }))
        .collect()
    }
}

/// One queue as the supervisor runs it.
#[derive(Clone)]
struct Lane {
    name: Option<QueueName>,
    per_tenant: NonZeroUsize,
    workers: Option<NonZeroUsize>,
}

/// A named queue for [`TenantJobs::queue`], and what it may use.
///
/// ```
/// use std::num::NonZeroUsize;
/// use rustango::jobs::{QueueLimits, QueueName, TenantJobs};
///
/// # fn demo() -> Result<(), rustango::jobs::JobError> {
/// let two = NonZeroUsize::new(2).unwrap();
/// let jobs = TenantJobs::new()
///     .queue(QueueLimits::new(QueueName::new("emails")?).per_tenant(two).workers(two));
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QueueLimits {
    name: QueueName,
    per_tenant: NonZeroUsize,
    workers: Option<NonZeroUsize>,
}

impl QueueLimits {
    /// One job at a time per tenant in this process, from the whole budget.
    #[must_use]
    pub fn new(name: QueueName) -> Self {
        Self {
            name,
            per_tenant: NonZeroUsize::MIN,
            workers: None,
        }
    }

    /// Jobs of this queue running at once per tenant in this process. Default 1.
    #[must_use]
    pub fn per_tenant(mut self, n: NonZeroUsize) -> Self {
        self.per_tenant = n;
        self
    }

    /// The most of [`TenantJobs::workers`] this queue may use at once,
    /// over all tenants. Default: all of them.
    #[must_use]
    pub fn workers(mut self, n: NonZeroUsize) -> Self {
        self.workers = Some(n);
        self
    }

    #[must_use]
    pub fn name(&self) -> &QueueName {
        &self.name
    }
}

/// What every clone of one [`TenantJobs`] shares.
struct Shared {
    core: QueueCore,
    dead_letter: Arc<Mutex<Option<DeadLetterFn>>>,
    ready_hooks: std::sync::Mutex<Vec<ReadyHook>>,
    /// The running supervisor's wake channel: a dispatch here names its tenant.
    wake: std::sync::Mutex<Option<mpsc::UnboundedSender<i64>>>,
    /// Table shapes by tenant id and pool scope, shared by dispatch and workers.
    shapes: std::sync::Mutex<HashMap<(i64, u64), TableShape>>,
    prefix: String,
    /// When each tenant's old rows are next cleaned up; none before the first.
    clean_ups: std::sync::Mutex<HashMap<i64, (Instant, Turns)>>,
    /// Named queues some clone runs, and those a dispatch was warned about.
    queues: std::sync::Mutex<(Vec<QueueName>, Vec<QueueName>)>,
    /// Beats on each turn of the supervisor's loop.
    pulse: crate::server::shutdown::Pulse,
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

    fn clean_ups(&self) -> std::sync::MutexGuard<'_, HashMap<i64, (Instant, Turns)>> {
        self.clean_ups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a supervisor of these jobs runs now.
    fn is_running(&self) -> bool {
        self.wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|w| !w.is_closed())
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
    /// The most a probe was planned after a job's known due time, in µs.
    planned_late: std::sync::atomic::AtomicU64,
    /// Each tenant's latest state name, by org id.
    phases: std::sync::Mutex<HashMap<i64, &'static str>>,
    /// Set: the supervisor's loop stops, as if hung.
    hang: std::sync::atomic::AtomicBool,
}

#[cfg(feature = "testkit")]
impl Stats {
    fn note_planned(&self, at: Instant, due: Instant) {
        let late = at.saturating_duration_since(due).as_micros();
        self.planned_late.fetch_max(
            u64::try_from(late).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// What [`TenantJobs::probe_stats`] counted, for tests.
#[cfg(feature = "testkit")]
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProbeStats {
    /// Probes run.
    pub probes: u64,
    /// Pools opened only for a probe: the tenant had no cached pool.
    pub own_pools: u64,
    /// The most a probe was planned after a job's known due time.
    pub planned_late: Duration,
}

/// Job workers for every active tenant, under one budget per process:
/// register job types once, then [`Self::start`] (or `Cli::tenant_jobs`).
/// Cheap to clone; clones share handlers and workers.
///
/// Each tenant's jobs stay in its own `rustango_jobs` and run on its own
/// pool. A tenant created or reactivated later gets workers without a
/// restart, and a removed or parked one stops.
///
/// ```no_run
/// use std::num::NonZeroUsize;
///
/// use rustango::jobs::{Job, JobError, JobRegistry as _, JobSink as _, TenantJobs};
/// use rustango::tenancy::extractors::TenantScope;
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// struct WelcomeEmail {
///     to: String,
/// }
///
/// impl Job for WelcomeEmail {
///     const NAME: &'static str = "welcome_email";
///     async fn run(&self) -> Result<(), JobError> {
///         Ok(())
///     }
/// }
///
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// let jobs = TenantJobs::new().workers(NonZeroUsize::new(8).unwrap());
/// jobs.register::<WelcomeEmail>().await;
/// rustango::manage::Cli::new()
///     .tenancy()
///     .tenant_jobs(jobs.clone())
///     .run()
///     .await?;
/// # Ok(())
/// # }
///
/// // In a handler (`Extension(jobs): Extension<TenantJobs>`):
/// async fn signup(jobs: TenantJobs, t: TenantScope, to: String) -> Result<(), JobError> {
///     jobs.on(&t).dispatch(&WelcomeEmail { to }).await
/// }
/// ```
///
/// An idle tenant is probed with one plain read, on its cached pool or on
/// a small pool closed after the probe; the wait between probes doubles
/// up to [`Self::idle_poll_max`]. A dispatch through [`Self::on`] in this
/// process wakes its tenant at once, and a busy tenant is probed again
/// after each slice of jobs. The org list is read again when this process
/// writes it, when the registry fingerprint moves, and at least every
/// `org_change_settles_within`. Workers never write to the registry.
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
                queues: Vec::new(),
                cluster: None,
                idle_poll_max: Duration::from_secs(300),
                heartbeat: pg::DEFAULT_HEARTBEAT,
                reclaim_after: Some(pg::DEFAULT_RECLAIM_AFTER),
                shutdown_grace: super::DEFAULT_SHUTDOWN_GRACE,
                retention: Retention::default(),
            },
            shared: Arc::new(Shared {
                core: QueueCore::default(),
                dead_letter: Arc::default(),
                ready_hooks: std::sync::Mutex::default(),
                wake: std::sync::Mutex::new(None),
                shapes: std::sync::Mutex::default(),
                prefix: pg::worker_id_prefix(),
                clean_ups: std::sync::Mutex::default(),
                queues: std::sync::Mutex::default(),
                pulse: crate::server::shutdown::Pulse::new(),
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

    /// Jobs of one tenant's unnamed queue running at once in this process.
    /// Default 1. With several processes a tenant runs up to this many per
    /// process; [`Self::per_tenant_cluster`] caps all of them.
    #[must_use]
    pub fn per_tenant(mut self, n: NonZeroUsize) -> Self {
        self.config.per_tenant = n;
        self
    }

    /// Also run the named queue `limits` names, for every tenant. Jobs reach
    /// it through [`TenantQueue::queue`]; the unnamed queue never runs them.
    /// A second call with the same name replaces the first.
    #[must_use]
    pub fn queue(mut self, limits: QueueLimits) -> Self {
        self.config.queues.retain(|q| q.name != limits.name);
        let mut known = self
            .shared
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !known.0.contains(&limits.name) {
            known.0.push(limits.name.clone());
        }
        drop(known);
        self.config.queues.push(limits);
        self
    }

    /// At most `n` jobs of one tenant run at once over every process,
    /// named queues included: each claim then goes through the tenant's
    /// `rustango_job_gate`. Every worker must run with the same setting.
    #[must_use]
    pub fn per_tenant_cluster(mut self, n: NonZeroU32) -> Self {
        self.config.cluster = Some(n);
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

    /// Keep a row in each tenant's `rustango_job_runs` for each run that
    /// ended there; as `DatabaseJobQueue::run_history`. Workers write it in
    /// the tenant's own database, never in the registry.
    ///
    /// Old rows are deleted while the tenant's workers run. A suspended
    /// tenant is not visited: call `DatabaseJobQueue::purge_runs` for it.
    #[must_use]
    pub fn run_history(mut self, history: RunHistory) -> Self {
        self.config.retention.runs = Some(history);
        self
    }

    /// Delete a tenant's dead jobs `age` after they died, of the queues these
    /// workers run. Default: never, as a dead job can still be retried.
    #[must_use]
    pub fn purge_failed_after(mut self, age: Duration) -> Self {
        self.config.retention.dead = Some(age);
        self
    }

    /// The clean-up's timers (first, every, limit, again), for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn clean_up_pace(mut self, [first, every, limit, again]: [Duration; 4]) -> Self {
        self.config.retention.pace = super::runs::Pace {
            first,
            every,
            limit,
            again,
        };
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

    /// Run `hook` for each tenant once its job tables are ready: at the first
    /// probe that finds them, also for a tenant created or migrated while the
    /// workers run. Use it to queue a tenant's first job, such as a clock.
    /// Call it before [`Self::start`]; several hooks run in order.
    ///
    /// Make it idempotent: every process runs it, and it runs again when the
    /// tenant comes back, moves to another database, or the workers restart.
    /// Keep it short and dispatch a job for longer work; after 10 seconds it
    /// is dropped and counts as failed.
    ///
    /// A hook that fails, panics or times out is logged and run again with
    /// backoff (1 second up to 5 minutes), until it returns `Ok`. Meanwhile
    /// the tenant's jobs still run, and other tenants never wait for it. Its
    /// pool is the tenant's: nothing here writes the registry.
    ///
    /// ```no_run
    /// # use rustango::jobs::{Dispatch, Job, JobError, TenantJobs, UniqueKey};
    /// # #[derive(serde::Serialize, serde::Deserialize)]
    /// # struct Clock;
    /// # impl Job for Clock {
    /// #     const NAME: &'static str = "clock";
    /// #     async fn run(&self) -> Result<(), JobError> { Ok(()) }
    /// # }
    /// # fn demo(jobs: &TenantJobs) {
    /// jobs.on_tenant_ready(|ready| async move {
    ///     let once = Dispatch::now().unique(UniqueKey::new("clock")?);
    ///     ready.enqueue(&Clock, once).await.map(drop)
    /// });
    /// # }
    /// ```
    pub fn on_tenant_ready<F, Fut>(&self, hook: F)
    where
        F: Fn(TenantReady) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        if self.shared.is_running() {
            tracing::warn!(
                target: "rustango::jobs::tenant",
                "on_tenant_ready after start: the hook first runs at the next start"
            );
        }
        self.shared
            .ready_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(move |ready| Box::pin(hook(ready))));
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
            queue: None,
        }
    }

    /// The queue of `org`, for code that holds an `Org`, such as a
    /// scheduled task. `org` must come from the registry: its id names the
    /// tenant woken.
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
            queue: None,
        })
    }

    /// Start the workers for every active tenant of `pools`. One running
    /// set per `TenantJobs`; stop it with [`TenantWorkers::shutdown`]
    /// (dropping the handle stops them too, without waiting).
    ///
    /// # Errors
    /// [`JobError::Queue`] when this `TenantJobs` already runs, or on prod
    /// when a sealed job is registered and the key is missing or short.
    pub async fn start<DB: TenantDb>(
        &self,
        pools: Arc<TenantPools<DB>>,
    ) -> Result<TenantWorkers, JobError> {
        if let Some(problem) = super::sealed::key_problem(&*self.shared.core.registry.lock().await)
        {
            if problem.refuse {
                return Err(JobError::Queue(problem.message));
            }
            tracing::error!(target: "rustango::jobs::tenant", "{}", problem.message);
        }
        crate::observe::announce();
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
            super::local_wake::add_tenants(tx.clone());
            *wake = Some(tx);
        }
        // A tenant a migration run parks stops here too, in any binary.
        pools.watch_maintenance();
        let (stop, stop_rx) = watch::channel(false);
        self.shared.pulse.beat();
        let supervisor = Supervisor::new(pools, Arc::clone(&self.shared), self.config.clone());
        let task = tokio::spawn(supervisor.run(rx, stop_rx));
        Ok(TenantWorkers {
            stop,
            task: Mutex::new(Some(task)),
            shared: Arc::clone(&self.shared),
        })
    }

    /// The state name (`denied`, `not_migrated`, ...) a tenant's workers last
    /// left it in, for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn phase_of(&self, org_id: i64) -> Option<&'static str> {
        let phases = self
            .shared
            .stats
            .phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        phases.get(&org_id).copied()
    }

    /// Probes run and pools opened only for a probe, for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn probe_stats(&self) -> ProbeStats {
        use std::sync::atomic::Ordering;
        let s = &self.shared.stats;
        ProbeStats {
            probes: s.probes.load(Ordering::Relaxed),
            own_pools: s.own_pools.load(Ordering::Relaxed),
            planned_late: Duration::from_micros(s.planned_late.load(Ordering::Relaxed)),
        }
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
#[derive(Clone)]
#[non_exhaustive]
pub struct TenantQueue {
    shared: Arc<Shared>,
    pool: Pool,
    tenant: Option<TenantSlug>,
    queue: Option<QueueName>,
}

impl std::fmt::Debug for TenantQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantQueue")
            .field("tenant", &self.tenant)
            .field("queue", &self.queue)
            .finish_non_exhaustive()
    }
}

impl TenantQueue {
    fn of(shared: &Arc<Shared>, tenant: &JobTenant, queue: Option<QueueName>) -> Self {
        Self {
            shared: Arc::clone(shared),
            pool: tenant.pool.clone(),
            tenant: Some(tenant.slug.clone()),
            queue,
        }
    }

    /// The same tenant's named queue `name`. A queue no [`TenantJobs::queue`]
    /// of this process runs still takes jobs, for another process's
    /// workers, with one warning.
    #[must_use]
    pub fn queue(mut self, name: QueueName) -> Self {
        let mut known = self
            .shared
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !known.0.contains(&name) && !known.1.contains(&name) {
            known.1.push(name.clone());
            tracing::warn!(
                target: "rustango::jobs::tenant", queue = %name,
                "dispatch to a queue these workers do not run; another process must run it"
            );
        }
        drop(known);
        self.queue = Some(name);
        self
    }

    /// The named queue its jobs go to; `None` for the unnamed one.
    #[must_use]
    pub fn queue_name(&self) -> Option<&QueueName> {
        self.queue.as_ref()
    }

    /// The database this queue stores its jobs in.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The tenant its jobs run for; `None` when it was not resolved.
    #[must_use]
    pub fn tenant(&self) -> Option<&TenantSlug> {
        self.tenant.as_ref()
    }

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
        // Its workers open it as their tenant's; bound to none it never would.
        if T::PAYLOAD == PayloadCodec::Sealed && org_id.is_none() {
            return Err(JobError::Queue(format!(
                "job `{}` is sealed, and this queue's tenant was not resolved; \
                 take the queue from a resolved tenant or `TenantJobs::for_org`",
                T::NAME
            )));
        }
        let shape = self.shape();
        let queue = self.queue.as_ref().map(QueueName::as_str);
        self.shared
            .core
            .enqueue_on(
                &self.pool,
                &shape,
                queue,
                payload,
                opts,
                org_id,
                move || {
                    if let Some(id) = org_id {
                        shared.wake(id);
                    }
                },
            )
            .await
    }

    async fn cancel(&self, id: &JobId) -> Result<bool, JobError> {
        self.shared
            .core
            .cancel_on(
                &self.pool,
                &self.shape(),
                self.queue.as_ref().map(QueueName::as_str),
                id,
            )
            .await
    }
}

/// Running tenant workers, from [`TenantJobs::start`]. Dropped without
/// [`Self::shutdown`], they stop in the background under the same grace.
pub struct TenantWorkers {
    stop: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for TenantWorkers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantWorkers")
            .field("stopped", &*self.stop.borrow())
            .finish_non_exhaustive()
    }
}

impl TenantWorkers {
    /// The supervisor's pulse: it beats at least every second while the loop turns.
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    pub(crate) fn pulse(&self) -> crate::server::shutdown::Pulse {
        self.shared.pulse.clone()
    }

    /// Whether the supervisor's loop turned within `limit`, for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    #[must_use]
    pub fn beat_within(&self, limit: Duration) -> bool {
        self.shared.pulse.beat_within(limit)
    }

    /// Stop the supervisor's loop where it is, as a bug would, for tests.
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn hang(&self) {
        let hang = &self.shared.stats.hang;
        hang.store(true, std::sync::atomic::Ordering::Relaxed);
        self.shared.wake(0);
    }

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
    tenant: TenantSlug,
    held: Arc<std::sync::Mutex<Option<(Pool, Worker)>>>,
}

/// One tenant's slots in this process: its turns, and per queue (by lane
/// index) the jobs it may run there.
struct Seats {
    turns: Arc<Semaphore>,
    places: Vec<Arc<Semaphore>>,
    /// All turns' slots: none of its turns runs.
    full: usize,
}

impl Seats {
    fn new(lanes: &[Lane]) -> Self {
        let full = lanes.iter().map(|l| l.per_tenant.get()).sum();
        Self {
            turns: Arc::new(Semaphore::new(full)),
            places: lanes
                .iter()
                .map(|l| Arc::new(Semaphore::new(l.per_tenant.get())))
                .collect(),
            full,
        }
    }

    fn idle(&self) -> bool {
        self.turns.available_permits() >= self.full
    }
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
    /// Its due jobs wait on a full limit or a busy queue.
    Blocked,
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
            Self::Blocked => "blocked",
        }
    }
}

struct TenantState {
    org: Org,
    slug: TenantSlug,
    /// Which stay in the list this is: a turn from an earlier one is stale.
    generation: u64,
    permit: Arc<Seats>,
    running: Running<Lease>,
    phase: Phase,
    backoff: Duration,
    /// When the tenant is next probed; `None` while saturated.
    next: Option<Instant>,
    /// A turn found the tenant permit taken: re-queue it when one ends.
    saturated: bool,
    /// Its last turn met a busy gate.
    gate_busy: bool,
    /// A turn of it is probing; at most one does at a time.
    probing: bool,
    /// Due while it was probing: probe it when that probe ends.
    after_probe: bool,
    /// Which slots its next probe takes.
    pace: Pace,
    /// It waits in a [`SlowLine`].
    in_line: bool,
    since: Instant,
    ready: ReadyHooks,
}

/// A tenant's ready hooks that have not returned `Ok` yet.
struct ReadyHooks {
    /// Empty once all did, and while a turn holds them.
    left: Vec<ReadyHook>,
    /// Turns in a row that put hooks off.
    tries: u32,
    /// Not before this, after a failure.
    retry_at: Option<Instant>,
}

impl ReadyHooks {
    fn new(hooks: &[ReadyHook]) -> Self {
        Self {
            left: hooks.to_vec(),
            tries: 0,
            retry_at: None,
        }
    }

    /// The hooks a turn starting at `now` runs.
    fn take_due(&mut self, now: Instant) -> Vec<ReadyHook> {
        if self.retry_at.is_some_and(|at| at > now) {
            return Vec::new();
        }
        std::mem::take(&mut self.left)
    }

    /// Back from a turn: what is left of `run` after it ran or was put off.
    fn put_back(&mut self, run: HookRun, now: Instant) {
        // Not empty: the tenant's tables moved meanwhile, so every hook runs.
        if run.left.is_empty() || !self.left.is_empty() {
            return;
        }
        self.left = run.left;
        if run.put_off {
            self.tries = self.tries.saturating_add(1);
            let wait = crate::backoff::jittered(FAILING.0, FAILING.1, self.tries);
            self.retry_at = Some(now + wait);
        }
    }

    /// When to run what is left; `None` with nothing left.
    fn due(&self, now: Instant) -> Option<Instant> {
        (!self.left.is_empty()).then(|| self.retry_at.unwrap_or(now))
    }
}

/// A turn's ready hooks: [`Self::left`] shrinks as they return `Ok`.
#[derive(Default)]
struct HookRun {
    left: Vec<ReadyHook>,
    /// One failed, or every hook slot was taken: wait before the next try.
    put_off: bool,
}

/// What puts right a login that may not use its job tables.
#[derive(Clone, Copy)]
enum Fix {
    /// A schema tenant's own role: `ensure-tenant-roles`.
    EnsureRoles,
    /// Any other login: the grants are the operator's (`migrate` grants on MySQL).
    GrantRights,
}

impl Fix {
    fn advice(self, slug: &str) -> String {
        match self {
            Self::EnsureRoles => format!("run `ensure-tenant-roles --tenant {slug}`"),
            Self::GrantRights => "grant the tenant's login rights on the job tables \
                                  (`rustango_jobs`, `rustango_jobs_failed`)"
                .to_owned(),
        }
    }
}

/// How fast a tenant's last probe answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pace {
    /// In time, or it has not probed yet.
    Quick,
    /// Not within [`PROBE_QUICK`], or it failed.
    Slow,
    /// It answered, but not within [`PROBE_SLOW`].
    Late,
    /// It did not answer in time.
    Silent,
}

/// Slots for tenants of one slow [`Pace`]: first come, first served.
struct SlowLine {
    slots: Arc<Semaphore>,
    waiting: VecDeque<i64>,
}

impl SlowLine {
    fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(SLOW_PROBES)),
            waiting: VecDeque::new(),
        }
    }
}

/// What one turn did.
enum Outcome {
    Ran,
    /// No job is due; the time the next one is, when one is queued.
    Idle(Option<Instant>),
    NotMigrated,
    Denied(String, Fix),
    Failing {
        error: String,
        relist: bool,
        /// It gave no answer, not even an error.
        silent: bool,
    },
    Parked,
    /// Due jobs wait on a full limit; `local`: on a queue's places in this
    /// process, so a turn that ends here wakes it.
    LimitFull {
        local: bool,
    },
    /// Another claim held the gate: try again soon, no backoff.
    GateBusy,
    /// Its probe was cut short: go on at this pace.
    Slower(Pace),
}

/// What one read of the registry found.
#[derive(Default)]
struct RegistryRead {
    fingerprint: Option<crate::core::tenant::OrgGeneration>,
    /// The active orgs and the unreadable rows, when the list was read.
    orgs: Option<Result<(Vec<Org>, Vec<crate::core::tenant::BadOrgRow>), String>>,
}

/// A probe slot came back.
struct ProbeFreed {
    org_id: i64,
    generation: u64,
    /// The probe is over; else it only moved to a slow slot.
    ended: bool,
    /// More jobs may be due than the turn took.
    more: bool,
    /// The probe answered: how fast to take its tenant to be from now on.
    answered: Option<Pace>,
}

/// A probe's slot; freeing it names its tenant's turn, so the supervisor
/// starts the next probe and may probe that tenant again.
struct ProbeSlot {
    more: bool,
    permit: Option<OwnedSemaphorePermit>,
    freed: mpsc::UnboundedSender<ProbeFreed>,
    org_id: i64,
    generation: u64,
    pace: Pace,
    /// A step took longer than [`PROBE_SLOW`].
    late: bool,
    answered: Option<Pace>,
}

impl ProbeSlot {
    fn move_to_slow(&mut self, permit: OwnedSemaphorePermit) {
        self.pace = Pace::Slow;
        self.free(Some(permit), false);
    }

    fn free(&mut self, next: Option<OwnedSemaphorePermit>, ended: bool) {
        // Back first, so the woken supervisor finds it free.
        drop(std::mem::replace(&mut self.permit, next));
        let _ = self.freed.send(ProbeFreed {
            org_id: self.org_id,
            generation: self.generation,
            ended,
            more: self.more,
            answered: self.answered,
        });
    }
}

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        self.free(None, true);
    }
}

/// What a turn holds: one of its tenant's slots throughout, a probe slot
/// while it probes and a worker slot while it runs jobs.
struct Slots {
    probe: Option<ProbeSlot>,
    worker: Option<OwnedSemaphorePermit>,
    /// The tenant's place in the queue it runs, and the queue's own slot.
    place: Option<(OwnedSemaphorePermit, Option<OwnedSemaphorePermit>)>,
    _tenant: OwnedSemaphorePermit,
}

/// A turn's end, with its slots: the supervisor frees them before it
/// schedules the tenant again.
struct TurnDone {
    org_id: i64,
    generation: u64,
    outcome: Outcome,
    slots: Option<Slots>,
    hooks: HookRun,
}

/// Reports a turn's end however it ends: an outcome, a panic, an abort.
struct TurnEnd {
    done: mpsc::UnboundedSender<TurnDone>,
    org_id: i64,
    generation: u64,
    slots: Option<Slots>,
    outcome: Option<Outcome>,
    hooks: HookRun,
}

impl Drop for TurnEnd {
    fn drop(&mut self) {
        let outcome = self.outcome.take().unwrap_or_else(|| Outcome::Failing {
            error: "the tenant's turn panicked".into(),
            relist: false,
            silent: false,
        });
        let _ = self.done.send(TurnDone {
            org_id: self.org_id,
            generation: self.generation,
            outcome,
            slots: self.slots.take(),
            hooks: std::mem::take(&mut self.hooks),
        });
    }
}

struct Supervisor<DB: TenantDb> {
    pools: Arc<TenantPools<DB>>,
    shared: Arc<Shared>,
    config: Config,
    global: Arc<Semaphore>,
    probes: Arc<Semaphore>,
    slow: SlowLine,
    late: SlowLine,
    silent: SlowLine,
    hook_slots: Arc<Semaphore>,
    clean_slots: Arc<Semaphore>,
    ready_hooks: Vec<ReadyHook>,
    lanes: Arc<[Lane]>,
    /// Per lane, the cap of [`QueueLimits::workers`] over all tenants.
    lane_slots: Arc<[Option<Arc<Semaphore>>]>,
    /// Tenants waiting for a queue's place in this process.
    waiting: std::collections::HashSet<i64>,
    probe_freed: mpsc::UnboundedSender<ProbeFreed>,
    probe_freed_rx: Option<mpsc::UnboundedReceiver<ProbeFreed>>,
    tenants: HashMap<i64, TenantState>,
    /// Woken before the org list named them: probed at once when it does.
    early: std::collections::HashSet<i64>,
    /// Slots of tenants that left while their turns still run: a tenant
    /// back before they end takes them again, so it never runs more.
    retired: HashMap<i64, Arc<Seats>>,
    /// Stops of tenants that left, drained under the shutdown deadline.
    stopping: tokio::task::JoinSet<()>,
    heap: BinaryHeap<Reverse<(Instant, i64)>>,
    done_tx: mpsc::UnboundedSender<TurnDone>,
    done_rx: Option<mpsc::UnboundedReceiver<TurnDone>>,
    /// The last org list read, before the maintenance set is applied.
    listed: Vec<Org>,
    listed_at: Option<Instant>,
    /// Read the list again, whatever its age.
    relist_due: bool,
    /// The registry read under way, at most one: the loop never waits for it.
    registry: tokio::task::JoinSet<RegistryRead>,
    fingerprint: Option<crate::core::tenant::OrgGeneration>,
    fingerprint_at: Option<Instant>,
    fault_relist_at: Option<Instant>,
    /// Doubles while tenant faults keep asking for the list again.
    fault_relist_every: Duration,
    seq: u64,
    started: Instant,
}

impl<DB: TenantDb> Supervisor<DB> {
    fn new(pools: Arc<TenantPools<DB>>, shared: Arc<Shared>, config: Config) -> Self {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let (probe_freed, probe_freed_rx) = mpsc::unbounded_channel();
        let ready_hooks = shared
            .ready_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let lanes: Arc<[Lane]> = config.lanes().into();
        let lane_slots = lanes
            .iter()
            .map(|l| l.workers.map(|n| Arc::new(Semaphore::new(n.get()))))
            .collect();
        Self {
            pools,
            shared,
            hook_slots: Arc::new(Semaphore::new(HOOKS)),
            clean_slots: Arc::new(Semaphore::new(CLEAN_UPS)),
            ready_hooks,
            lanes,
            lane_slots,
            waiting: std::collections::HashSet::new(),
            global: Arc::new(Semaphore::new(config.workers.get())),
            probes: Arc::new(Semaphore::new(PROBES)),
            slow: SlowLine::new(),
            late: SlowLine::new(),
            silent: SlowLine::new(),
            probe_freed,
            probe_freed_rx: Some(probe_freed_rx),
            config,
            tenants: HashMap::new(),
            early: std::collections::HashSet::new(),
            retired: HashMap::new(),
            stopping: tokio::task::JoinSet::new(),
            heap: BinaryHeap::new(),
            done_tx,
            done_rx: Some(done_rx),
            listed: Vec::new(),
            listed_at: None,
            relist_due: true,
            registry: tokio::task::JoinSet::new(),
            fingerprint: None,
            fingerprint_at: None,
            fault_relist_at: None,
            fault_relist_every: FAULT_RELIST_FIRST,
            seq: 0,
            started: Instant::now(),
        }
    }

    async fn run(
        mut self,
        mut wakes: mpsc::UnboundedReceiver<i64>,
        mut stop: watch::Receiver<bool>,
    ) {
        let mut done = self.done_rx.take().expect("one run");
        let mut org_writes = crate::tenancy::resolver::org_writes();
        let mut maintenance = self.pools.maintenance_changes();
        let mut tick = tokio::time::interval(REGISTRY_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut probe_freed = self.probe_freed_rx.take().expect("one run");
        self.read_registry();
        loop {
            self.shared.pulse.beat();
            #[cfg(feature = "testkit")]
            if self
                .shared
                .stats
                .hang
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                std::future::pending::<()>().await;
            }
            self.start_due_turns();
            let next = self.next_wake();
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                Some(d) = done.recv() => self.on_done(d),
                Some(id) = wakes.recv() => self.wake(id),
                Ok(()) = maintenance.changed() => self.apply_list(),
                Ok(()) = org_writes.changed() => {
                    self.relist_due = true;
                    self.read_registry();
                }
                Some(read) = self.registry.join_next() => {
                    self.on_registry_read(read.unwrap_or_default());
                }
                Some(freed) = probe_freed.recv() => {
                    if freed.ended {
                        self.probe_done(&freed);
                    }
                }
                () = tokio::time::sleep_until(next) => {}
                _ = tick.tick() => self.read_registry(),
            }
        }
        self.stop_all().await;
    }

    /// When the earliest probe is due, if a probe slot is free for it.
    fn next_wake(&self) -> Instant {
        let far = Instant::now() + Duration::from_secs(3600);
        if self.probes.available_permits() == 0 {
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
            // The new job may not need the full limit. Look soon, not at
            // once: a dispatch frees no seat, and a storm costs one look.
            if t.phase == Phase::Blocked {
                self.schedule(org_id, Instant::now() + LIMIT_FULL.0);
                return;
            }
            t.backoff = Duration::ZERO;
        } else {
            self.early.insert(org_id);
        }
        self.schedule(org_id, Instant::now());
    }

    /// Start a turn for every due tenant a probe slot is free for. A turn
    /// that finds work waits for a worker slot itself.
    fn start_due_turns(&mut self) {
        self.start_quick_turns();
        self.start_waiting_turns(Pace::Slow);
        self.start_waiting_turns(Pace::Late);
        self.start_waiting_turns(Pace::Silent);
    }

    /// The line of tenants at `pace`; quick ones have none.
    fn line(&mut self, pace: Pace) -> Option<&mut SlowLine> {
        match pace {
            Pace::Quick => None,
            Pace::Slow => Some(&mut self.slow),
            Pace::Late => Some(&mut self.late),
            Pace::Silent => Some(&mut self.silent),
        }
    }

    /// Start the turns at the head of `pace`'s line.
    fn start_waiting_turns(&mut self, pace: Pace) {
        let now = Instant::now();
        while let Some(line) = self.line(pace) {
            let Ok(probe) = Arc::clone(&line.slots).try_acquire_owned() else {
                return;
            };
            let Some(org_id) = line.waiting.pop_front() else {
                return;
            };
            let Some(t) = self.tenants.get_mut(&org_id) else {
                continue;
            };
            // It left and came back, or waits elsewhere by now.
            if !std::mem::take(&mut t.in_line) {
                continue;
            }
            // Another turn of it changed its pace, or is probing.
            if t.pace != pace || t.probing {
                self.schedule(org_id, now);
                continue;
            }
            let Ok(tenant) = Arc::clone(&t.permit.turns).try_acquire_owned() else {
                t.saturated = true;
                continue;
            };
            self.start_turn(org_id, tenant, probe);
        }
    }

    /// Start the due turns of quick tenants; the others join their line.
    fn start_quick_turns(&mut self) {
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
            // One probe per tenant: wakes during it must not fill every probe slot.
            if t.probing {
                self.heap.pop();
                t.next = None;
                t.after_probe = true;
                continue;
            }
            let pace = t.pace;
            if pace != Pace::Quick {
                self.heap.pop();
                t.next = None;
                if !std::mem::replace(&mut t.in_line, true) {
                    if let Some(line) = self.line(pace) {
                        line.waiting.push_back(org_id);
                    }
                }
                continue;
            }
            let Ok(tenant) = Arc::clone(&t.permit.turns).try_acquire_owned() else {
                // Its running turn re-queues it when it ends.
                self.heap.pop();
                t.next = None;
                t.saturated = true;
                continue;
            };
            let Ok(probe) = Arc::clone(&self.probes).try_acquire_owned() else {
                return;
            };
            self.heap.pop();
            t.next = None;
            self.start_turn(org_id, tenant, probe);
        }
    }

    fn start_turn(
        &mut self,
        org_id: i64,
        tenant: OwnedSemaphorePermit,
        probe: OwnedSemaphorePermit,
    ) {
        let Some(t) = self.tenants.get_mut(&org_id) else {
            return;
        };
        t.probing = true;
        self.seq += 1;
        let lease = Lease {
            locked_by: format!("{}:t{org_id}:j{}", self.shared.prefix, self.seq),
            tenant: t.slug.clone(),
            held: Arc::default(),
        };
        let slots = Slots {
            probe: Some(ProbeSlot {
                more: false,
                permit: Some(probe),
                freed: self.probe_freed.clone(),
                org_id,
                generation: t.generation,
                pace: t.pace,
                late: false,
                answered: None,
            }),
            worker: None,
            place: None,
            _tenant: tenant,
        };
        let end = TurnEnd {
            done: self.done_tx.clone(),
            org_id,
            generation: t.generation,
            slots: Some(slots),
            outcome: None,
            hooks: HookRun {
                left: t.ready.take_due(Instant::now()),
                put_off: false,
            },
        };
        let turn = Turn {
            pools: Arc::clone(&self.pools),
            shared: Arc::clone(&self.shared),
            config: self.config.clone(),
            org: t.org.clone(),
            slug: t.slug.clone(),
            lease: lease.clone(),
            stop: t.running.signal(),
            global: Arc::clone(&self.global),
            slow_probes: Arc::clone(&self.slow.slots),
            hook_slots: Arc::clone(&self.hook_slots),
            clean_slots: Arc::clone(&self.clean_slots),
            lanes: Arc::clone(&self.lanes),
            lane_slots: Arc::clone(&self.lane_slots),
            seats: Arc::clone(&t.permit),
        };
        t.running.spawn(lease, turn.run(end));
    }

    /// A turn finished probing: probe its tenant again if a wake came
    /// meanwhile, or if it left jobs that may start beside its own.
    fn probe_done(&mut self, probe: &ProbeFreed) {
        let org_id = probe.org_id;
        let Some(t) = self.tenants.get_mut(&org_id) else {
            return;
        };
        if t.generation != probe.generation {
            return;
        }
        t.probing = false;
        // Now, not when its jobs are done: more of them may start meanwhile.
        t.pace = probe.answered.unwrap_or(t.pace);
        if std::mem::take(&mut t.after_probe) || probe.more {
            self.schedule(org_id, Instant::now());
        }
    }

    fn on_done(&mut self, done: TurnDone) {
        let TurnDone {
            org_id,
            generation,
            outcome,
            mut slots,
            hooks,
        } = done;
        // The turn failed after its probe was answered: `probe_done` must not
        // put the answer over the pace set below.
        if matches!(outcome, Outcome::Failing { .. } | Outcome::Slower(_)) {
            if let Some(probe) = slots.as_mut().and_then(|s| s.probe.as_mut()) {
                probe.answered = None;
            }
        }
        // Free first: rescheduling below must find the tenant's slot back.
        let freed_place = slots.as_ref().is_some_and(|s| s.place.is_some());
        drop(slots);
        let now = Instant::now();
        // A queue's place came back: the tenants waiting for one look again.
        if freed_place {
            for id in std::mem::take(&mut self.waiting) {
                self.schedule(id, now);
            }
        }
        let idle_max = self.config.idle_poll_max;
        let Some(t) = self.tenants.get_mut(&org_id) else {
            return;
        };
        if t.generation != generation {
            // A turn from before the tenant left and came back: only its slot counts.
            if std::mem::take(&mut t.saturated) {
                self.schedule(org_id, now);
            }
            return;
        }
        t.ready.put_back(hooks, now);
        t.pace = match outcome {
            Outcome::Failing { silent: true, .. } => Pace::Silent,
            Outcome::Failing { .. } => Pace::Slow,
            Outcome::Slower(pace) => pace,
            Outcome::NotMigrated | Outcome::Denied(..) | Outcome::Parked => Pace::Quick,
            // `probe_done` has set it.
            _ => t.pace,
        };
        let mut job_due = None;
        let gate_was_busy =
            std::mem::replace(&mut t.gate_busy, matches!(outcome, Outcome::GateBusy));
        let (phase, wait) = match outcome {
            Outcome::Ran => {
                t.backoff = Duration::ZERO;
                self.fault_relist_every = FAULT_RELIST_FIRST;
                (Phase::Busy, Duration::ZERO)
            }
            Outcome::Idle(due) => {
                t.backoff = grow(t.backoff, (IDLE_FIRST, idle_max));
                self.fault_relist_every = FAULT_RELIST_FIRST;
                job_due = due;
                (Phase::Idle, t.backoff)
            }
            Outcome::NotMigrated => {
                if t.phase != Phase::NotMigrated {
                    t.backoff = Duration::ZERO;
                    // Its tables may come with other columns, and are new again.
                    self.shared.forget_shapes(org_id);
                    t.ready = ReadyHooks::new(&self.ready_hooks);
                }
                t.backoff = grow(t.backoff, NOT_MIGRATED);
                (Phase::NotMigrated, t.backoff)
            }
            Outcome::Denied(error, fix) => {
                if t.phase != Phase::Denied {
                    t.backoff = Duration::ZERO;
                    tracing::error!(
                        target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
                        state = "denied", error = %error,
                        "the tenant's login may not use its job tables; {}", fix.advice(&t.slug.slug)
                    );
                }
                t.backoff = grow(t.backoff, FAILING);
                (Phase::Denied, t.backoff)
            }
            Outcome::Failing { error, relist, .. } => {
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
                        .is_none_or(|at| at.elapsed() >= self.fault_relist_every)
                {
                    self.fault_relist_at = Some(now);
                    self.fault_relist_every = (self.fault_relist_every * 2)
                        .min(crate::tenancy::resolver::org_change_settles_within());
                    // Read on the next registry tick: maybe its URL moved.
                    self.relist_due = true;
                }
                (Phase::Failing, t.backoff)
            }
            Outcome::Parked => (Phase::Parked, idle_max),
            Outcome::Slower(_) => (t.phase, Duration::ZERO),
            Outcome::LimitFull { local } => {
                if t.phase != Phase::Blocked {
                    t.backoff = Duration::ZERO;
                }
                t.backoff = grow(t.backoff, LIMIT_FULL);
                if local {
                    self.waiting.insert(org_id);
                }
                (Phase::Blocked, t.backoff)
            }
            // Again and again busy: the holder is slow, so back off to 500 ms.
            Outcome::GateBusy => {
                if !gate_was_busy {
                    t.backoff = Duration::ZERO;
                }
                t.backoff = grow(t.backoff, GATE_BUSY);
                (Phase::Busy, t.backoff)
            }
        };
        if phase != t.phase {
            log_phase(t, phase);
            #[cfg(feature = "testkit")]
            self.shared
                .stats
                .phases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(org_id, phase.name());
            t.phase = phase;
            t.since = now;
        } else if phase == Phase::NotMigrated && t.since.elapsed() >= NOT_MIGRATED_WARN {
            tracing::warn!(
                target: "rustango::jobs::tenant", slug = %t.slug.slug, org_id = t.slug.org_id,
                state = "not_migrated", "tenant still has no job tables; run its migrations"
            );
            t.since = now;
        }
        // Jitter spreads the polls; a job's own due time is kept as it is.
        let mut at = now + jitter(wait);
        if let Some(due) = job_due {
            at = at.min(due);
            #[cfg(feature = "testkit")]
            self.shared.stats.note_planned(at, due);
        }
        if matches!(phase, Phase::Idle | Phase::Busy) {
            at = t.ready.due(now).map_or(at, |hook| at.min(hook));
            // Old rows left over, or no slot was free: come back for them.
            if let Some(clean) = self.shared.clean_ups().get(&org_id) {
                at = at.min(clean.0);
            }
        }
        let saturated = std::mem::take(&mut t.saturated);
        self.schedule(org_id, at);
        if saturated {
            self.schedule(org_id, now);
        }
    }

    /// Start a read of the org fingerprint when due, and of the list when it
    /// moved, was asked for, or is older than the resolver's settle bound. In
    /// a task of its own: a slow registry holds up neither a job nor a stop.
    fn read_registry(&mut self) {
        if !self.registry.is_empty() {
            return;
        }
        let settle = crate::tenancy::resolver::org_change_settles_within();
        let mut relist = std::mem::take(&mut self.relist_due)
            || self.listed_at.is_none_or(|at| at.elapsed() >= settle);
        let check = crate::tenancy::resolver::gen_check_every()
            .is_some_and(|every| self.fingerprint_at.is_none_or(|at| at.elapsed() >= every));
        if !relist && !check {
            return;
        }
        if check {
            self.fingerprint_at = Some(Instant::now());
        }
        let (pools, seen) = (Arc::clone(&self.pools), self.fingerprint);
        self.registry.spawn(async move {
            let mut read = RegistryRead::default();
            if check {
                let registry = pools.registry_pool();
                let generation = crate::core::tenant::org_generation(&registry);
                if let Ok(Ok(fp)) = tokio::time::timeout(STEP_TIMEOUT, generation).await {
                    relist |= seen.is_some_and(|seen| seen != fp);
                    read.fingerprint = Some(fp);
                }
            }
            if relist {
                let orgs = crate::tenancy::sweep::active_tenants_reporting(pools.as_ref());
                read.orgs = Some(match tokio::time::timeout(STEP_TIMEOUT, orgs).await {
                    Ok(found) => found.map_err(|e| e.to_string()),
                    Err(_) => Err("timed out".into()),
                });
            }
            read
        });
    }

    /// Follow what a registry read found; read again when that was asked for
    /// meanwhile.
    fn on_registry_read(&mut self, read: RegistryRead) {
        if read.fingerprint.is_some() {
            self.fingerprint = read.fingerprint;
        }
        if let Some(orgs) = read.orgs {
            self.listed_at = Some(Instant::now());
            match orgs {
                Ok((orgs, bad)) => {
                    for row in bad {
                        tracing::warn!(target: "rustango::jobs::tenant", slug = %row.slug, "unreadable org row; no job workers for it");
                    }
                    self.listed = orgs;
                    self.apply_list();
                    self.early.clear();
                }
                Err(error) => {
                    tracing::warn!(target: "rustango::jobs::tenant", error = %error, "reading the org list failed; tenants unchanged");
                }
            }
        }
        if self.relist_due {
            self.read_registry();
        }
    }

    /// Follow the last list minus the tenants in maintenance: new ones are
    /// probed, gone ones stop, edited ones resolve their new pool next turn.
    fn apply_list(&mut self) {
        while self.stopping.try_join_next().is_some() {}
        self.retired.retain(|_, seats| !seats.idle());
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
            let id = slug.org_id;
            keep.insert(id);
            if let Some(t) = self.tenants.get_mut(&id) {
                let moved = moved(&t.org, org);
                if moved {
                    t.ready = ReadyHooks::new(&self.ready_hooks);
                    // How its old database answered says nothing now.
                    t.pace = Pace::Quick;
                    t.backoff = Duration::ZERO;
                }
                // Edited in place (URL, schema, slug): the next turn resolves it.
                t.org = org.clone();
                t.slug = slug;
                // Moved, or out of maintenance: probe it now, not at the idle cap.
                if moved || t.phase == Phase::Parked {
                    self.schedule(id, Instant::now());
                }
                continue;
            }
            self.seq += 1;
            let state = TenantState {
                org: org.clone(),
                slug: slug.clone(),
                generation: self.seq,
                permit: self
                    .retired
                    .remove(&slug.org_id)
                    .unwrap_or_else(|| Arc::new(Seats::new(&self.lanes))),
                running: Running::new().0,
                phase: Phase::Idle,
                backoff: Duration::ZERO,
                next: None,
                saturated: false,
                gate_busy: false,
                probing: false,
                after_probe: false,
                pace: Pace::Quick,
                in_line: false,
                since: Instant::now(),
                ready: ReadyHooks::new(&self.ready_hooks),
            };
            self.tenants.insert(slug.org_id, state);
            // Spread the first probes after a start; a later tenant at once.
            let woken = self.early.contains(&slug.org_id);
            let wait = if first && !woken && self.started.elapsed() < spread {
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
                self.shared.clean_ups().remove(&id);
                self.retired.insert(id, t.permit);
                // Its queued jobs stay; they resume if it comes back.
                let deadline = Instant::now() + self.config.shutdown_grace;
                self.stopping.spawn(stop_tenant(t.running, deadline));
            }
        }
    }

    /// Stop every tenant under one deadline, then hand back aborted rows.
    async fn stop_all(&mut self) {
        self.registry.abort_all();
        let deadline = Instant::now() + self.config.shutdown_grace;
        for (_, t) in self.tenants.drain() {
            self.stopping.spawn(stop_tenant(t.running, deadline));
        }
        let stopping = &mut self.stopping;
        let drained = tokio::time::timeout_at(released_by(deadline), async {
            while stopping.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            tracing::warn!(target: "rustango::jobs::tenant", "tenant job workers did not stop in time; a reclaim frees their rows");
        }
        self.stopping.abort_all();
    }
}

/// When aborted jobs' rows must be back, for a stop due by `deadline`.
fn released_by(deadline: Instant) -> Instant {
    deadline + RELEASE_BOUND
}

/// Stop one tenant's running jobs by `deadline`; each aborted job's rows
/// go back on the pool it ran on, all at once and within [`RELEASE_BOUND`].
async fn stop_tenant(running: Running<Lease>, deadline: Instant) {
    let mut releases = tokio::task::JoinSet::new();
    for lease in running.stop_by(deadline).await {
        let held = lease
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some((pool, worker)) = held {
            releases.spawn(async move {
                pg::release_worker_rows(&pool, &worker, Some(&lease.tenant.slug)).await;
            });
        }
    }
    let all = tokio::time::timeout_at(released_by(deadline), async {
        while releases.join_next().await.is_some() {}
    })
    .await;
    if all.is_err() {
        tracing::warn!(target: "rustango::jobs::tenant", "handing aborted jobs back timed out; a reclaim frees them");
    }
}

fn log_phase(t: &TenantState, phase: Phase) {
    match phase {
        Phase::Busy | Phase::Idle | Phase::Failing | Phase::Denied | Phase::Blocked => {}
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

/// Whether `new` keeps its tables somewhere else than `old`.
fn moved(old: &Org, new: &Org) -> bool {
    old.storage_mode != new.storage_mode
        || old.database_url != new.database_url
        || old.schema_name != new.schema_name
}

/// The next wait of a backoff within `(first, max)`.
fn grow(current: Duration, (first, max): (Duration, Duration)) -> Duration {
    if current.is_zero() {
        first.min(max)
    } else {
        current.saturating_mul(2).min(max)
    }
}

// ------------------------------------------------------------------ one turn

/// One tenant's turn: probe and reclaim on a probe slot, then a slice of
/// jobs on a worker slot.
struct Turn<DB: TenantDb> {
    pools: Arc<TenantPools<DB>>,
    shared: Arc<Shared>,
    config: Config,
    org: Org,
    slug: TenantSlug,
    lease: Lease,
    stop: StopSignal,
    global: Arc<Semaphore>,
    slow_probes: Arc<Semaphore>,
    hook_slots: Arc<Semaphore>,
    clean_slots: Arc<Semaphore>,
    lanes: Arc<[Lane]>,
    lane_slots: Arc<[Option<Arc<Semaphore>>]>,
    seats: Arc<Seats>,
}

/// A queue a turn may run, from its probe.
struct Candidate {
    lane: usize,
    at: chrono::DateTime<chrono::Utc>,
    claim: Claim,
}

impl<DB: TenantDb> Turn<DB> {
    async fn run(self, mut end: TurnEnd) {
        let slots = end.slots.as_mut().expect("held until the end");
        end.outcome = Some(self.work(slots, &mut end.hooks).await);
    }

    fn tenant_run(&self, pool: &Pool, queue: Option<QueueName>) -> TenantRun {
        TenantRun {
            tenant: JobTenant::new(self.slug.clone(), pool.clone()),
            shared: Arc::clone(&self.shared),
            queue,
        }
    }

    /// Run this turn's ready hooks on `pool`. They give the probe slot back
    /// first, and put themselves off rather than wait for a hook slot.
    async fn run_hooks(&self, pool: &Pool, slots: &mut Slots, hooks: &mut HookRun) {
        if hooks.left.is_empty() || self.stop.is_set() {
            return;
        }
        let Ok(_slot) = self.hook_slots.try_acquire() else {
            hooks.put_off = true;
            return;
        };
        slots.probe = None;
        let mut at = 0;
        while let Some(hook) = hooks.left.get(at).cloned() {
            let ready = TenantReady {
                run: self.tenant_run(pool, None),
            };
            // Built inside the guard: the closure itself may panic too.
            let run = crate::panic_guard::catch_unwind(async move { hook(ready).await });
            let run = pg::run_scope(pool, Some(&self.slug), run);
            let error = match tokio::time::timeout(HOOK_TIMEOUT, run).await {
                Ok(Ok(Ok(()))) => {
                    hooks.left.remove(at);
                    continue;
                }
                Ok(Ok(Err(e))) => e.to_string(),
                Ok(Err(panic)) => {
                    format!("panicked: {}", crate::panic_guard::panic_message(&*panic))
                }
                Err(_) => format!("took over {HOOK_TIMEOUT:?}"),
            };
            tracing::warn!(
                target: "rustango::jobs::tenant", slug = %self.slug.slug, org_id = self.slug.org_id,
                error = %error, "tenant ready hook failed; it runs again with backoff"
            );
            hooks.put_off = true;
            at += 1;
        }
    }

    /// Delete this tenant's old history and dead jobs when that is due, in a
    /// time budget of its own. It never fails or parks the turn.
    async fn clean_up(&self, pool: &Pool, shape: &TableShape, slots: &mut Slots) {
        let retention = &self.config.retention;
        let (pace, id) = (retention.pace, self.slug.org_id);
        if !retention.cleans() || self.stop.is_set() {
            return;
        }
        let later = |wait| Instant::now() + jitter(wait);
        let slot = {
            let mut due = self.shared.clean_ups();
            let (at, turns) = *due
                .entry(id)
                .or_insert_with(|| (later(pace.first), Turns::default()));
            if at > Instant::now() {
                return;
            }
            let slot = self.clean_slots.try_acquire().ok();
            // Another turn of this tenant finds it taken.
            let wait = if slot.is_some() {
                pace.every
            } else {
                pace.again
            };
            due.insert(id, (later(wait), turns));
            slot.map(|slot| (slot, turns))
        };
        let Some((_slot, mut turns)) = slot else {
            return;
        };
        slots.probe = None;
        let queues: Vec<Option<&str>> = self
            .lanes
            .iter()
            .map(|l| l.name.as_ref().map(QueueName::as_str))
            .collect();
        let limit = pace.limit.min(CLEAN_UP_TIME);
        let clean = retention.sweep(pool, shape, &queues, limit).await;
        let wait = later(turns.after(clean, &pace));
        self.shared.clean_ups().insert(id, (wait, turns));
    }

    /// Only a schema tenant with its own role is mended by `ensure-tenant-roles`.
    fn fix(&self) -> Fix {
        if self.org.storage_mode == StorageMode::Schema
            && self.pools.pool_config().schema_tenant_roles
        {
            Fix::EnsureRoles
        } else {
            Fix::GrantRights
        }
    }

    fn worker(&self, pool: &Pool, lane: usize) -> Worker {
        Worker {
            id: self.lease.locked_by.clone(),
            heartbeat: self.config.heartbeat,
            shape: self.shared.shape(self.slug.org_id, pool),
            queue_name: self.lanes[lane].name.as_ref().map(QueueName::arc),
            history: self.config.retention.mode(),
            ending_lease: super::pg::ENDING_LEASE,
        }
    }

    /// A place for `lane`: the tenant's in this process, and the queue's
    /// own slot. Never waits, so a full queue holds no other.
    fn take_place(
        &self,
        lane: usize,
    ) -> Option<(OwnedSemaphorePermit, Option<OwnedSemaphorePermit>)> {
        let place = Arc::clone(&self.seats.places[lane])
            .try_acquire_owned()
            .ok()?;
        let slot = match &self.lane_slots[lane] {
            Some(slots) => Some(Arc::clone(slots).try_acquire_owned().ok()?),
            None => None,
        };
        Some((place, slot))
    }

    /// The queues with a job claimable now, earliest first, and whether a
    /// due one waits on a full limit.
    async fn candidates(
        &self,
        pool: &Pool,
        columns: pg::Columns,
        due: &pg::Due,
    ) -> Result<(Vec<Candidate>, bool), JobError> {
        let cluster = self.config.cluster.map(NonZeroU32::get);
        let gated = Claim::Gated { cluster };
        let mut found = Vec::new();
        let mut blocked = false;
        for (lane, q) in due.queues.iter().enumerate() {
            // A limited row with room goes through the gate, which takes
            // free rows too by `run_at`: a free backlog never starves it.
            let mut limited = None;
            if q.limited_due() && columns.can_limit() {
                let name = self.lanes[lane].name.as_ref().map(QueueName::as_str);
                if let Ok(queue) = QueueFilter::of(name, columns) {
                    let skip = pg::Skip(self.shared.core.unhandled.skip());
                    let (next, full) = pg::limited_due(pool, queue, &skip).await?;
                    limited = next.filter(|at| pg::due_now(Some(*at)));
                    blocked |= limited.is_none() && full && !q.free_due();
                }
            }
            let free = q.next_free.filter(|_| q.free_due());
            let claim = if cluster.is_some() || limited.is_some() {
                gated
            } else {
                Claim::plain(columns)
            };
            let at = match (free, limited) {
                (Some(a), Some(b)) => a.min(b),
                (a, b) => match a.or(b) {
                    Some(at) => at,
                    None => continue,
                },
            };
            found.push(Candidate { lane, at, claim });
        }
        found.sort_by_key(|c| c.at);
        Ok((found, blocked))
    }

    /// A step of the probe, for [`STEP_TIMEOUT`] at most. Over
    /// [`PROBE_QUICK`] it goes on in a slow slot, or ends when none is free;
    /// over [`PROBE_SLOW`] it ends there too, and is tried again as silent.
    async fn probe_step<F: std::future::Future>(
        &self,
        slots: &mut Slots,
        step: &str,
        fut: F,
    ) -> Result<F::Output, Outcome> {
        let mut fut = std::pin::pin!(fut);
        if let Some(slot) = slots.probe.as_mut().filter(|s| s.pace == Pace::Quick) {
            if let Ok(out) = tokio::time::timeout(PROBE_QUICK, &mut fut).await {
                return Ok(out);
            }
            let Ok(permit) = Arc::clone(&self.slow_probes).try_acquire_owned() else {
                return Err(Outcome::Slower(Pace::Slow));
            };
            slot.move_to_slow(permit);
        }
        if slots.probe.as_ref().is_some_and(|s| s.pace == Pace::Slow) {
            return tokio::time::timeout(PROBE_SLOW, fut)
                .await
                .map_err(|_| Outcome::Slower(Pace::Silent));
        }
        let began = Instant::now();
        let out = tokio::time::timeout(STEP_TIMEOUT, fut).await;
        if let Some(slot) = slots.probe.as_mut() {
            slot.late |= began.elapsed() > PROBE_SLOW;
        }
        out.map_err(|_| timed_out(step))
    }

    async fn work(&self, slots: &mut Slots, hooks: &mut HookRun) -> Outcome {
        let resolve = self.pools.background_pool(&self.org);
        let resolved = self.probe_step(slots, "resolving the tenant's pool", resolve);
        let bg = match resolved.await {
            Ok(Ok(bg)) => bg,
            Ok(Err(e)) => return refused(e),
            Err(outcome) => return outcome,
        };
        #[cfg(feature = "testkit")]
        {
            use std::sync::atomic::Ordering;
            self.shared.stats.probes.fetch_add(1, Ordering::Relaxed);
            if !bg.is_cached() {
                self.shared.stats.own_pools.fetch_add(1, Ordering::Relaxed);
            }
        }
        let names: Vec<Option<&str>> = self
            .lanes
            .iter()
            .map(|l| l.name.as_ref().map(QueueName::as_str))
            .collect();
        let shape = self.shared.shape(self.slug.org_id, bg.pool());
        let cluster = self.config.cluster;
        let probe = pg::probe(
            bg.pool(),
            &shape,
            &names,
            &self.shared.core.unhandled,
            cluster.is_some(),
        );
        let probed = self.probe_step(slots, "probing the tenant's jobs", probe);
        let (columns, due) = match probed.await {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => {
                bg.close().await;
                return fault(e, self.fix());
            }
            Err(outcome) => {
                bg.close().await;
                return outcome;
            }
        };
        if let Some(slot) = slots.probe.as_mut() {
            slot.answered = Some(if slot.late { Pace::Late } else { Pace::Quick });
        }
        if let Some(older_than) = self.reclaim_after() {
            let mut reclaimed = None;
            // A dead pod's seat in a queue no one here runs still counts.
            let seat_age = pg::seat_age(older_than);
            if due.stale_seat(seat_age) {
                let reclaim = pg::reclaim_seats(
                    bg.pool(),
                    seat_age,
                    cluster.is_some(),
                    (&shape, columns),
                    Some(&self.slug.slug),
                );
                match tokio::time::timeout(STEP_TIMEOUT, reclaim).await {
                    Ok(Ok(n)) => *reclaimed.get_or_insert(0) += n,
                    Ok(Err(e)) => {
                        bg.close().await;
                        return fault(e, self.fix());
                    }
                    Err(_) => {
                        bg.close().await;
                        return timed_out("unlocking the tenant's stuck jobs");
                    }
                }
            }
            for lane in (0..self.lanes.len()).filter(|l| due.stale_lock(*l, older_than)) {
                let worker = self.worker(bg.pool(), lane);
                let reclaim = pg::reclaim_for(bg.pool(), &worker, older_than, &self.slug.slug);
                match tokio::time::timeout(STEP_TIMEOUT, reclaim).await {
                    Ok(Ok(n)) => *reclaimed.get_or_insert(0) += n,
                    Ok(Err(e)) => {
                        bg.close().await;
                        return fault(e, self.fix());
                    }
                    Err(_) => {
                        bg.close().await;
                        return timed_out("unlocking the tenant's stuck jobs");
                    }
                }
            }
            if let Some(n) = reclaimed {
                if n > 0 {
                    tracing::warn!(
                        target: "rustango::jobs::tenant", slug = %self.slug.slug, reclaimed = n,
                        "unlocked jobs a dead worker left locked"
                    );
                }
                // Freed rows (and limit seats) are claimable now.
                bg.close().await;
                return Outcome::Ran;
            }
        }
        // An instant, not a wait: the hooks and the close below take time.
        let next_job = due.wait().map(|wait| Instant::now() + wait);
        self.run_hooks(bg.pool(), slots, hooks).await;
        self.clean_up(bg.pool(), &shape, slots).await;
        let any_due = due.queues.iter().any(|q| q.free_due() || q.limited_due());
        if !any_due {
            bg.close().await;
            return Outcome::Idle(next_job);
        }
        // Limits never run without the gate: no table, no claim.
        if cluster.is_some() && !columns.can_limit() {
            bg.close().await;
            return fault(
                JobError::TableMissing {
                    table: "rustango_job_gate",
                },
                self.fix(),
            );
        }
        // The cheap count first: at the cluster limit the gate is not touched.
        if cluster.is_some_and(|n| due.running.unwrap_or(0) >= i64::from(n.get())) {
            bg.close().await;
            return Outcome::LimitFull { local: false };
        }
        let picked = tokio::time::timeout(STEP_TIMEOUT, self.candidates(bg.pool(), columns, &due));
        let (candidates, blocked) = match picked.await {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => {
                bg.close().await;
                return fault(e, self.fix());
            }
            Err(_) => {
                bg.close().await;
                return timed_out("counting the tenant's limited jobs");
            }
        };
        if candidates.is_empty() {
            bg.close().await;
            return if blocked {
                Outcome::LimitFull { local: false }
            } else {
                Outcome::Idle(next_job)
            };
        }
        // A full queue never holds the turn: the next queue with room runs.
        let Some((lane, claim, place)) = candidates
            .iter()
            .find_map(|c| self.take_place(c.lane).map(|p| (c.lane, c.claim, p)))
        else {
            bg.close().await;
            return Outcome::LimitFull { local: true };
        };
        slots.place = Some(place);
        if let Some(probe) = slots.probe.as_mut() {
            probe.more = candidates.len() > 1 || self.seats.places[lane].available_permits() > 0;
        }
        // Work: hand the probe slot on, keep only a cached pool, then wait
        // for a worker slot.
        slots.probe = None;
        let cached = bg.is_cached().then(|| bg.pool().clone());
        bg.close().await;
        let mut stop = self.stop.clone();
        tokio::select! {
            permit = Arc::clone(&self.global).acquire_owned() => match permit {
                Ok(p) => slots.worker = Some(p),
                Err(_) => return Outcome::Idle(None),
            },
            () = stop.wait() => return Outcome::Idle(None),
        }
        // Run on the cached pool, so only busy tenants hold one.
        let pool = match cached {
            Some(pool) => pool,
            // Never sets up a schema role: the worker may have waited long for its slot.
            None => match tokio::time::timeout(STEP_TIMEOUT, self.pools.work_pool(&self.org)).await
            {
                Ok(Ok(pool)) => pool,
                Ok(Err(e)) => return refused(e),
                Err(_) => return timed_out("resolving the tenant's pool"),
            },
        };
        let worker = self.worker(&pool, lane);
        *self
            .lease
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((pool.clone(), worker.clone()));
        let queue = self.lanes[lane].name.clone();
        #[cfg(feature = "_failpoints")]
        if matches!(claim, Claim::Gated { .. }) {
            crate::jobs::failpoint::before_gated_claim().await;
        }
        match pg::run_slice(
            &pool,
            &self.shared.core,
            &self.shared.dead_letter,
            &worker,
            claim,
            &self.stop,
            &Origin::Tenant(self.tenant_run(&pool, queue)),
            (SLICE_JOBS, SLICE_TIME),
        )
        .await
        {
            Ok(slice) if slice.ran > 0 => Outcome::Ran,
            Ok(slice) if slice.blocked => Outcome::LimitFull { local: false },
            Ok(slice) if slice.busy => Outcome::GateBusy,
            Ok(_) => Outcome::Idle(None),
            Err(e) => fault(e, self.fix()),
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

/// A tenant pool refused, as the tenant's next state.
fn refused(e: TenancyError) -> Outcome {
    match e {
        TenancyError::RoleNotReady { .. } => Outcome::Denied(e.to_string(), Fix::EnsureRoles),
        TenancyError::Maintenance { .. } => Outcome::Parked,
        e => Outcome::Failing {
            relist: matches!(e, TenancyError::Driver(_) | TenancyError::Validation(_)),
            error: e.to_string(),
            // The pool gave up before the step did.
            silent: matches!(
                e,
                TenancyError::Driver(crate::sql::sqlx::Error::PoolTimedOut)
            ),
        },
    }
}

/// A step over [`STEP_TIMEOUT`].
fn timed_out(step: &str) -> Outcome {
    Outcome::Failing {
        error: format!("{step} timed out"),
        relist: false,
        silent: true,
    }
}

/// A job-store fault as the tenant's next state.
fn fault(e: JobError, fix: Fix) -> Outcome {
    match &e {
        JobError::TableMissing { .. } => Outcome::NotMigrated,
        JobError::Store(x) if x.is_permission_denied() => Outcome::Denied(e.to_string(), fix),
        _ => Outcome::Failing {
            error: e.to_string(),
            relist: false,
            silent: matches!(
                e,
                JobError::Store(crate::sql::ExecError::Driver(
                    crate::sql::sqlx::Error::PoolTimedOut
                ))
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bound to no tenant, a sealed row would open for no tenant's workers.
    #[cfg(all(feature = "sqlite", feature = "_aead"))]
    #[tokio::test]
    async fn an_unresolved_tenant_queue_refuses_a_sealed_job() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Secret;
        impl Job for Secret {
            const NAME: &'static str = "test:tenant_sealed";
            const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }
        let jobs = TenantJobs::new();
        jobs.register::<Secret>().await;
        let q = TenantQueue {
            shared: Arc::clone(&jobs.shared),
            pool: Pool::connect("sqlite::memory:").await.unwrap(),
            tenant: None,
            queue: None,
        };
        let err = q.dispatch(&Secret).await.unwrap_err();
        assert!(
            matches!(&err, JobError::Queue(m) if m.contains("not resolved")),
            "{err:?}"
        );
    }

    #[test]
    fn only_a_role_tenant_is_told_to_ensure_roles() {
        assert!(Fix::EnsureRoles
            .advice("acme")
            .contains("ensure-tenant-roles --tenant acme"));
        assert!(!Fix::GrantRights
            .advice("acme")
            .contains("ensure-tenant-roles"));
    }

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

    /// Wakes during a probe start no second probe of the same tenant, so
    /// one tenant never fills every probe slot, whatever its `per_tenant`.
    #[cfg(all(feature = "sqlite", feature = "testkit"))]
    #[tokio::test]
    async fn one_tenant_probes_once_at_a_time() {
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pools = Arc::new(TenantPools::new(registry));
        let jobs = TenantJobs::new().per_tenant(NonZeroUsize::new(PROBES).unwrap());
        let mut sup = Supervisor::new(pools, Arc::clone(&jobs.shared), jobs.config.clone());
        sup.listed = vec![crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Set(7);
            o.slug = "busy".into();
        })];
        sup.listed_at = Some(Instant::now());
        sup.apply_list();
        // Turns are spawned, not run: this task never yields.
        for _ in 0..PROBES {
            sup.wake(7);
            sup.start_due_turns();
        }
        assert_eq!(
            sup.probes.available_permits(),
            PROBES - 1,
            "one tenant took more than one probe slot"
        );
        let freed = ProbeFreed {
            org_id: 7,
            generation: sup.tenants[&7].generation,
            ended: true,
            more: false,
            answered: Some(Pace::Quick),
        };
        sup.probe_done(&freed);
        sup.start_due_turns();
        assert_eq!(
            sup.probes.available_permits(),
            PROBES - 2,
            "a wake during the probe was lost"
        );
    }

    /// Only a tenant that gave no answer waits among those that give none,
    /// and it leaves them with its first answer, not when its jobs are done.
    #[cfg(all(feature = "sqlite", feature = "testkit"))]
    #[tokio::test]
    async fn an_answer_takes_a_tenant_out_of_the_silent_line() {
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pools = Arc::new(TenantPools::new(registry));
        let jobs = TenantJobs::new();
        let mut sup = Supervisor::new(pools, Arc::clone(&jobs.shared), jobs.config.clone());
        let org = |url: &str| {
            crate::testkit::org_with(|o| {
                o.id = crate::sql::Auto::Set(7);
                o.slug = "late".into();
                o.database_url = Some(url.into());
            })
        };
        sup.listed = vec![org("sqlite://old.db")];
        sup.listed_at = Some(Instant::now());
        sup.apply_list();
        let generation = sup.tenants[&7].generation;
        let ends = |sup: &mut Supervisor<_>, outcome| {
            sup.on_done(TurnDone {
                org_id: 7,
                generation,
                outcome,
                slots: None,
                hooks: HookRun::default(),
            });
            sup.tenants[&7].pace
        };
        let failing = |silent| Outcome::Failing {
            error: "x".into(),
            relist: false,
            silent,
        };
        assert_eq!(ends(&mut sup, failing(false)), Pace::Slow, "an error");
        assert_eq!(ends(&mut sup, failing(true)), Pace::Silent, "no answer");
        for pace in [Pace::Late, Pace::Quick] {
            sup.tenants.get_mut(&7).unwrap().pace = Pace::Silent;
            sup.probe_done(&ProbeFreed {
                org_id: 7,
                generation,
                ended: true,
                more: true,
                answered: Some(pace),
            });
            assert_eq!(sup.tenants[&7].pace, pace, "while its jobs run");
            assert_eq!(ends(&mut sup, Outcome::Ran), pace, "after them");
        }
        // Its probe was answered, then a step of the same turn hung. The
        // supervisor hears of the freed probe slot last.
        let seat = || Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        sup.on_done(TurnDone {
            org_id: 7,
            generation,
            outcome: failing(true),
            slots: Some(Slots {
                probe: Some(ProbeSlot {
                    more: false,
                    permit: Some(seat()),
                    freed: sup.probe_freed.clone(),
                    org_id: 7,
                    generation,
                    pace: Pace::Quick,
                    late: false,
                    answered: Some(Pace::Quick),
                }),
                worker: None,
                place: None,
                _tenant: seat(),
            }),
            hooks: HookRun::default(),
        });
        let freed = sup.probe_freed_rx.as_mut().unwrap().try_recv().unwrap();
        sup.probe_done(&freed);
        assert_eq!(sup.tenants[&7].pace, Pace::Silent, "a later step hung");
        // Moved to another database: its turn comes now.
        ends(&mut sup, failing(true));
        sup.listed = vec![org("sqlite://new.db")];
        sup.apply_list();
        let t = &sup.tenants[&7];
        assert_eq!(t.pace, Pace::Quick);
        assert!(
            t.next.unwrap() <= Instant::now(),
            "it waits out its backoff"
        );
    }

    /// A job dispatched before the first org list is read is looked for as
    /// soon as the list names its tenant, not somewhere in the start spread.
    #[cfg(all(feature = "sqlite", feature = "testkit"))]
    #[tokio::test]
    async fn a_wake_before_the_org_list_is_kept() {
        let registry = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pools = Arc::new(TenantPools::new(registry));
        let jobs = TenantJobs::new();
        let mut sup = Supervisor::new(pools, Arc::clone(&jobs.shared), jobs.config.clone());
        sup.wake(7);
        let read = |orgs| RegistryRead {
            orgs: Some(orgs),
            ..RegistryRead::default()
        };
        sup.on_registry_read(read(Err("the registry is down".into())));
        let orgs = (1..=20)
            .map(|id| {
                crate::testkit::org_with(|o| {
                    o.id = crate::sql::Auto::Set(id);
                    o.slug = format!("t{id}");
                })
            })
            .collect();
        sup.on_registry_read(read(Ok((orgs, Vec::new()))));
        let now = Instant::now();
        assert!(sup.tenants[&7].next.unwrap() <= now, "the wake was lost");
        let later = sup.tenants.values().filter(|t| t.next.unwrap() > now);
        assert!(later.count() > 0, "the others are spread");
    }

    /// A turn that panics outside the handler still reports its end, with
    /// its slots, so its tenant is scheduled again.
    #[tokio::test]
    async fn a_turn_that_panics_still_reports_its_end() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tenant = Arc::new(Semaphore::new(1));
        let end = TurnEnd {
            done: tx,
            org_id: 7,
            generation: 1,
            slots: Some(Slots {
                probe: None,
                worker: None,
                place: None,
                _tenant: Arc::clone(&tenant).try_acquire_owned().unwrap(),
            }),
            outcome: None,
            hooks: HookRun::default(),
        };
        let task = tokio::spawn(async move {
            let _end = end;
            panic!("outside the handler");
        });
        assert!(task.await.is_err());
        let done = rx.try_recv().expect("the turn's end");
        assert_eq!((done.org_id, done.generation), (7, 1));
        assert!(matches!(done.outcome, Outcome::Failing { .. }));
        assert_eq!(
            tenant.available_permits(),
            0,
            "the slot travels with the end"
        );
        drop(done);
        assert_eq!(tenant.available_permits(), 1);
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
