//! Background job queue — async work outside the request lifecycle.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::jobs::{InMemoryJobQueue, Job, JobError, JobQueue, JobRegistry, JobSink};
//! use serde::{Serialize, Deserialize};
//! use std::sync::Arc;
//!
//! #[derive(Serialize, Deserialize)]
//! struct SendWelcomeEmail { user_id: i64 }
//!
//! impl Job for SendWelcomeEmail {
//!     const NAME: &'static str = "welcome_email";
//!
//!     async fn run(&self) -> Result<(), JobError> {
//!         // ... send the email
//!         Ok(())
//!     }
//! }
//!
//! // At startup:
//! let queue = Arc::new(InMemoryJobQueue::with_workers(4));
//! queue.register::<SendWelcomeEmail>().await;
//! queue.start().await;
//!
//! // From a handler:
//! queue.dispatch(&SendWelcomeEmail { user_id: 42 }).await?;
//!
//! // On shutdown:
//! queue.shutdown().await;
//! ```
//!
//! ## Backends
//!
//! | Backend | When to use |
//! |---|---|
//! | [`InMemoryJobQueue`] | One process: dev, tests, small apps. Jobs are lost on restart. |
//! | `pg::PgJobQueue` (feature `jobs-postgres`) | Many processes or replicas. Runs on PostgreSQL, MySQL 8+ or SQLite. |
//!
//! ## Retry policy
//!
//! A job that returns `Err(JobError::Retryable(_))` is retried with
//! growing backoff (1s, 2s, 4s, 8s, … up to 1024s). `max_attempts` counts **all**
//! runs, so the default of 5 means one run plus four retries.
//! A job can set its own wait with `Job::retry_backoff`.
//! `Err(JobError::Fatal(_))` goes straight to the dead-letter handler.
//!
//! [`InMemoryJobQueue`]: crate::jobs::InMemoryJobQueue

#[cfg(feature = "jobs-postgres")]
pub mod pg;
/// The job tables: their columns, indexes and query parts.
#[cfg(feature = "jobs-postgres")]
mod tables;

/// The run history: one row per ended run, and its clean-up.
#[cfg(feature = "jobs-postgres")]
pub(crate) mod runs;
#[cfg(feature = "jobs-postgres")]
#[doc(hidden)]
pub use runs::delete_older;
#[cfg(feature = "jobs-postgres")]
pub use runs::{RunHistory, RunOutcome};
#[cfg(feature = "jobs-postgres")]
pub(crate) mod run_list;
#[cfg(feature = "jobs-postgres")]
pub use run_list::{JobRun, RunFilter, RunPage, RunSummary};

/// What the admin's Jobs page reads and changes.
#[cfg(all(feature = "admin", feature = "jobs-postgres"))]
pub(crate) mod admin_ops;
#[cfg(all(feature = "admin", feature = "jobs-postgres"))]
pub use admin_ops::ProtectedJob;

/// Wakes for the database queues this process runs.
#[cfg(feature = "jobs-postgres")]
pub(crate) mod local_wake;

mod init;
pub use init::{JobsInit, JobsInitError};

/// The sealed payload envelope a database queue stores.
pub(crate) mod sealed;

/// Job workers for every active tenant under one budget.
#[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
pub(crate) mod tenant;

#[cfg(all(feature = "jobs-postgres", feature = "tenancy", feature = "testkit"))]
#[doc(hidden)]
pub use tenant::ProbeStats;

/// Pause points for race tests, built only with `_failpoints`.
#[cfg(all(
    feature = "jobs-postgres",
    feature = "tenancy",
    feature = "_failpoints"
))]
#[doc(hidden)]
pub mod failpoint;
#[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
pub use tenant::{
    JobTenant, QueueLimits, TenantBound, TenantJobs, TenantQueue, TenantReady, TenantWorkers,
};

/// Alias for [`pg::PgJobQueue`]. The queue is not PG-only — the `Pg`
/// prefix is historical. Prefer this name in new code.
#[cfg(feature = "jobs-postgres")]
pub type DatabaseJobQueue = pg::PgJobQueue;
#[cfg(feature = "jobs-postgres")]
pub use pg::JobState;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinSet;

use crate::observe::{self, End, TenantLabel, TraceLink, Watch, Work};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JobError {
    /// Transient failure — worker will retry with exponential backoff.
    #[error("retryable: {0}")]
    Retryable(String),
    /// Permanent failure — goes straight to dead-letter, no retries.
    #[error("fatal: {0}")]
    Fatal(String),
    /// Internal error in the queue itself (serialization, registration, etc.).
    #[error("queue error: {0}")]
    Queue(String),
    /// A table the database queue needs is missing.
    #[error("job table `{table}` does not exist; run `migrate` or call PgJobQueue::ensure_table")]
    TableMissing {
        /// `rustango_jobs`, `rustango_jobs_failed`, `rustango_job_gate` or
        /// `rustango_job_runs`.
        table: &'static str,
    },
    /// A queue name or a job limit the caller built is not valid.
    #[error("invalid {what}: {reason}")]
    Invalid {
        /// `queue name`, `limit key` or `job limit`.
        what: &'static str,
        reason: String,
    },
    /// The database queue's own read or write failed.
    #[error("job store: {0}")]
    Store(#[source] crate::sql::ExecError),
}

// ------------------------------------------------------------------ Job trait

/// How a database queue stores a job's payload.
///
/// `Sealed` stores it as a versioned envelope under `RUSTANGO_SECRET_KEY`,
/// bound to the job's `NAME`, queue and tenant. The in-memory queue never
/// stores a payload, so it ignores this. A sealed job never runs a plain row.
///
/// Sealing needs the `email` feature; without it a sealed job does not compile:
///
#[cfg_attr(feature = "_aead", doc = "```no_run")]
#[cfg_attr(not(feature = "_aead"), doc = "```compile_fail,E0080")]
/// use rustango::jobs::{InMemoryJobQueue, Job, JobError, JobRegistry as _, PayloadCodec};
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// struct SendReset { link: String }
///
/// impl Job for SendReset {
///     const NAME: &'static str = "send_reset";
///     const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
///     async fn run(&self) -> Result<(), JobError> { Ok(()) }
/// }
///
/// #[tokio::main]
/// async fn main() {
///     InMemoryJobQueue::new().register::<SendReset>().await;
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadCodec {
    /// Plain JSON in `rustango_jobs.payload`.
    Plain,
    /// Encrypted and authenticated (XChaCha20-Poly1305).
    Sealed,
}

/// Which ended runs of a job the run history keeps; see `RunHistory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum HistoryMode {
    /// Every run.
    All,
    /// Only runs that failed or were lost with their worker.
    FailuresOnly,
    /// None.
    Never,
}

/// One unit of background work.
///
/// `NAME` identifies the job kind for routing (the queue uses it to find
/// the registered handler). Two job structs can't share the same NAME.
///
/// Native async: implement the methods with plain `async fn`, no
/// `#[async_trait]`. The futures must be `Send`.
pub trait Job: Send + Sync + Sized + Serialize + DeserializeOwned + 'static {
    /// Stable identifier for this job kind. Routes payloads to handlers.
    const NAME: &'static str;

    /// How a database queue stores the payload. Use
    /// [`PayloadCodec::Sealed`] for one that carries secrets, such as a
    /// reset link. The job name and unique key stay plain.
    const PAYLOAD: PayloadCodec = PayloadCodec::Plain;

    /// Which runs of this job the history of a database queue keeps. The
    /// stricter of this and the queue's own mode counts. It does nothing
    /// until the queue has a `RunHistory`.
    const HISTORY: HistoryMode = HistoryMode::All;

    /// Whether the database keeps the error text of a sealed job: history,
    /// `last_error` and the dead row. By default it keeps only the length
    /// and a hash: the text can quote the payload. Without effect on a plain job.
    const HISTORY_ERRORS: bool = false;

    /// Cap on **total** runs, not extra retries. The default of 5 is
    /// one run plus four retries; 3 gives two retries. 0 counts as 1.
    const MAX_ATTEMPTS: u32 = 5;

    /// Wait before the retry after run `failed_attempt` (0 is the first
    /// run). The default is 1s doubling; override it to ride out longer outages.
    fn retry_backoff(failed_attempt: u32) -> Duration {
        exponential_backoff(Duration::from_secs(1), failed_attempt)
    }

    /// [`Self::MAX_ATTEMPTS`] for this job, read at dispatch. Override it
    /// to set the cap per job from its payload.
    fn max_attempts(&self) -> u32 {
        Self::MAX_ATTEMPTS
    }

    /// [`Self::retry_backoff`] for this job. Override it to set the wait
    /// per job from its payload.
    fn retry_delay(&self, failed_attempt: u32) -> Duration {
        Self::retry_backoff(failed_attempt)
    }

    /// Run the job. Return `Ok(())` on success, `Err(Retryable(_))` to
    /// retry with backoff, `Err(Fatal(_))` to dead-letter at once.
    ///
    /// **Which ambient context reaches here depends on the queue.**
    /// [`tokio::spawn`] inherits no `tokio::task_local!` state, so the
    /// queue must carry it — see [`crate::core::task_context::TaskContext`].
    ///
    /// Both queues carry the enqueuer's audit source and active
    /// timezone. `PgJobQueue` keeps them in `rustango_jobs.context`,
    /// which `PgJobQueue::ensure_table` adds; without that column
    /// its jobs run as `System` in the default timezone.
    ///
    /// A source set by the tenant admin is recorded only on writes to
    /// its own tenant: write through `tenancy::with_tenant`.
    ///
    /// **Neither queue carries a session or a tenant.** Anything else a
    /// job needs travels in its payload.
    fn run(&self) -> impl Future<Output = Result<(), JobError>> + Send;

    /// What the queues call: [`Self::run`] by default. Override it to read the
    /// run's [`JobCtx`], such as the job id as an idempotency key.
    fn run_with(&self, ctx: &JobCtx) -> impl Future<Output = Result<(), JobError>> + Send {
        async move {
            let _ = ctx;
            self.run().await
        }
    }
}

// ------------------------------------------------------------------ JobCtx

/// A queued job's id, the same on every run of it. Unique on its queue only:
/// for an outside system use [`JobCtx::idempotency_key`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobId(Arc<str>);

impl JobId {
    /// A database row's id: the row id and its enqueue time in µs, so a
    /// recreated table, whose ids restart at 1, does not repeat one.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn of_row(id: i64, created_at: Option<chrono::DateTime<chrono::Utc>>) -> Self {
        match created_at {
            Some(at) => Self(format!("{id}-{}", at.timestamp_micros()).into()),
            None => Self(id.to_string().into()),
        }
    }

    /// The row id and enqueue time [`Self::of_row`] packed; `None` for
    /// an id another queue gave out.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn row_key(&self) -> Option<(i64, Option<chrono::DateTime<chrono::Utc>>)> {
        match self.0.split_once('-') {
            None => Some((self.0.parse().ok()?, None)),
            Some((id, micros)) => Some((
                id.parse().ok()?,
                Some(chrono::DateTime::from_timestamp_micros(
                    micros.parse().ok()?,
                )?),
            )),
        }
    }

    /// The row key of an id [`Self::of_row`] wrote exactly; `None` for any
    /// other text, so a page answers one 404 for every bad id.
    #[cfg(all(feature = "admin", feature = "jobs-postgres"))]
    pub(crate) fn parse(text: &str) -> Option<(i64, Option<chrono::DateTime<chrono::Utc>>)> {
        let (id, at) = Self::from(text.to_owned()).row_key()?;
        (id > 0 && Self::of_row(id, at).as_str() == text).then_some((id, at))
    }

    /// The id as text, e.g. for an idempotency-key header.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Back from [`JobId::as_str`], e.g. to [`JobSink::cancel`] a stored id.
impl std::str::FromStr for JobId {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.into()))
    }
}

impl From<String> for JobId {
    fn from(s: String) -> Self {
        Self(s.into())
    }
}

// ------------------------------------------------------------------ Dispatch

/// Keeps one job of a type with this key queued or running at a time;
/// see [`Dispatch::unique`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UniqueKey(Arc<str>);

impl UniqueKey {
    /// The longest key, in characters (MySQL's indexed `VARCHAR`).
    pub const MAX_CHARS: usize = 200;

    /// # Errors
    /// [`JobError::Queue`] for an empty key, one over [`Self::MAX_CHARS`], or
    /// one with leading or trailing whitespace (MySQL ignores trailing spaces
    /// when it compares, the other backends do not).
    pub fn new(key: impl Into<String>) -> Result<Self, JobError> {
        let key = key.into();
        let chars = key.chars().count();
        if chars == 0 || chars > Self::MAX_CHARS {
            return Err(JobError::Queue(format!(
                "a unique key needs 1 to {} characters, got {chars}",
                Self::MAX_CHARS
            )));
        }
        if key.trim() != key {
            return Err(JobError::Queue(format!(
                "a unique key may not start or end with whitespace: {key:?}"
            )));
        }
        Ok(Self(key.into()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The name of a job queue, such as `emails`: 1 to 64 of `a-z`, `0-9`,
/// `_`, `-`, `.` and `:`, so every backend compares it alike.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueueName(Arc<str>);

impl QueueName {
    /// The longest name, in characters.
    pub const MAX_CHARS: usize = 64;

    /// # Errors
    /// [`JobError::Invalid`] for an empty name, a longer one, or another character.
    pub fn new(name: impl Into<String>) -> Result<Self, JobError> {
        let name = name.into();
        let allowed = |c: char| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-' | '.' | ':');
        if name.is_empty() || name.len() > Self::MAX_CHARS || !name.chars().all(allowed) {
            return Err(JobError::Invalid {
                what: "queue name",
                reason: format!(
                    "it needs 1 to {} of a-z, 0-9, `_`, `-`, `.`, `:`; got {name:?}",
                    Self::MAX_CHARS
                ),
            });
        }
        Ok(Self(name.into()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg_attr(
        not(all(feature = "jobs-postgres", feature = "tenancy")),
        allow(dead_code)
    )]
    pub(crate) fn arc(&self) -> Arc<str> {
        Arc::clone(&self.0)
    }
}

impl std::fmt::Display for QueueName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// At most `max` jobs with this key run at once, over every worker on the
/// table; see [`Dispatch::limit`]. The key spans job types and queues.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobLimit {
    key: Arc<str>,
    max: std::num::NonZeroU32,
}

impl JobLimit {
    /// The largest `max` a table stores.
    pub const MAX: u32 = i32::MAX as u32;

    /// # Errors
    /// [`JobError::Invalid`] for a key [`UniqueKey::new`] refuses, or a `max`
    /// over [`Self::MAX`].
    pub fn new(key: impl Into<String>, max: std::num::NonZeroU32) -> Result<Self, JobError> {
        let key = UniqueKey::new(key).map_err(|e| JobError::Invalid {
            what: "limit key",
            reason: e.to_string().replace("unique key", "limit key"),
        })?;
        if max.get() > Self::MAX {
            return Err(JobError::Invalid {
                what: "job limit",
                reason: format!("it is at most {}, got {max}", Self::MAX),
            });
        }
        Ok(Self { key: key.0, max })
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub fn max(&self) -> std::num::NonZeroU32 {
        self.max
    }
}

/// How [`JobSink::enqueue`] queues a job: when it may run, an optional
/// [`UniqueKey`] and an optional [`JobLimit`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Dispatch {
    run_at: Option<chrono::DateTime<chrono::Utc>>,
    unique: Option<UniqueKey>,
    limit: Option<JobLimit>,
}

impl Dispatch {
    /// Run as soon as a worker is free.
    #[must_use]
    pub fn now() -> Self {
        Self::default()
    }

    /// Run no earlier than `when`; a past time runs now.
    #[must_use]
    pub fn at(when: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            run_at: Some(when),
            ..Self::default()
        }
    }

    /// Run no earlier than `delay` from now.
    #[must_use]
    pub fn after(delay: Duration) -> Self {
        let delay = chrono::Duration::from_std(cap_backoff(delay)).unwrap_or_default();
        Self::at(chrono::Utc::now() + delay)
    }

    /// Skip the dispatch while a job of this type with `key` is queued
    /// or running; [`Enqueued::Duplicate`] then names that job.
    #[must_use]
    pub fn unique(mut self, key: UniqueKey) -> Self {
        self.unique = Some(key);
        self
    }

    #[must_use]
    pub fn run_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.run_at
    }

    #[must_use]
    pub fn unique_key(&self) -> Option<&UniqueKey> {
        self.unique.as_ref()
    }

    /// Run only while fewer than `limit.max()` jobs with its key run, over
    /// every worker. A database queue refuses it on a table `migrate` has
    /// not given the limit columns and `rustango_job_gate` yet.
    #[must_use]
    pub fn limit(mut self, limit: JobLimit) -> Self {
        self.limit = Some(limit);
        self
    }

    /// The limit set by [`Self::limit`], for a custom sink that must refuse it.
    #[must_use]
    pub fn job_limit(&self) -> Option<&JobLimit> {
        self.limit.as_ref()
    }
}

/// What [`JobSink::enqueue`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Enqueued {
    /// A new job, with its id.
    Queued(JobId),
    /// Its unique key was held: the id of the job that holds it.
    Duplicate(JobId),
}

impl Enqueued {
    /// The new job's id, or the holder's.
    #[must_use]
    pub fn id(&self) -> &JobId {
        match self {
            Self::Queued(id) | Self::Duplicate(id) => id,
        }
    }

    #[must_use]
    pub fn into_id(self) -> JobId {
        match self {
            Self::Queued(id) | Self::Duplicate(id) => id,
        }
    }

    #[must_use]
    pub fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate(_))
    }
}

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One run of a job, as [`Job::run_with`] sees it.
#[derive(Clone)]
#[non_exhaustive]
pub struct JobCtx {
    id: JobId,
    attempt: u32,
    stop: StopSignal,
    lease: LeaseSignal,
    origin: Origin,
    /// Where it was queued, for the observer.
    sender: Option<TraceLink>,
}

/// The queue a run came from, where [`JobCtx::enqueue`] sends a follow-up.
#[derive(Clone)]
pub(crate) enum Origin {
    Memory(Arc<MemorySink>),
    #[cfg(feature = "jobs-postgres")]
    Database(Arc<pg::DbSink>),
    #[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
    Tenant(tenant::TenantRun),
}

impl JobCtx {
    pub(crate) fn new(id: JobId, attempt: u32, stop: StopSignal, origin: Origin) -> Self {
        Self {
            id,
            attempt,
            stop,
            lease: LeaseSignal::default(),
            origin,
            sender: None,
        }
    }

    /// This run, with the link its queue stored.
    pub(crate) fn with_sender(mut self, sender: Option<&TraceLink>) -> Self {
        self.sender = sender.cloned();
        self
    }

    /// Tell the observer that this run of the job `name` begins.
    fn watch(&self, name: &'static str) -> Option<Watch> {
        // The label is built only for somebody who reads it.
        if !observe::is_on() {
            return None;
        }
        let tenant = self.tenant_label();
        let work = Work::job(name, self.attempt, self.sender.as_ref(), tenant.as_ref());
        observe::begin(&work)
    }

    fn tenant_label(&self) -> Option<TenantLabel> {
        #[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
        if let Origin::Tenant(run) = &self.origin {
            let slug = run.tenant().slug();
            return Some(TenantLabel {
                slug: slug.slug.clone(),
                id: Some(slug.org_id),
            });
        }
        None
    }

    /// The tenant whose worker runs this job, with its pool; `None` on a
    /// queue of one database.
    #[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
    #[must_use]
    pub fn tenant(&self) -> Option<&tenant::JobTenant> {
        match &self.origin {
            Origin::Tenant(run) => Some(run.tenant()),
            Origin::Memory(_) | Origin::Database(_) => None,
        }
    }

    /// The database this job's queue lives in: the queue's own pool, or on a
    /// tenant's worker that tenant's. `None` on the in-memory queue, which
    /// has no database, so code that needs one must say what happens then.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub fn pool(&self) -> Option<&crate::sql::Pool> {
        match &self.origin {
            Origin::Memory(_) => None,
            Origin::Database(sink) => Some(sink.pool()),
            #[cfg(feature = "tenancy")]
            Origin::Tenant(run) => Some(run.tenant().pool()),
        }
    }

    /// Queue a follow-up where this job came from: the same queue, and on a
    /// tenant's worker the same tenant. Works on every built-in queue.
    ///
    /// Inside an `atomic` block on [`Self::pool`] the follow-up joins the
    /// block, and a worker wakes after the commit. The block's closure must
    /// own what it uses, so clone this context into it.
    ///
    /// # Errors
    /// As [`JobSink::enqueue`] on that queue: [`JobError::Queue`] for a job
    /// type with no handler there.
    pub async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        match &self.origin {
            Origin::Memory(sink) => sink.enqueue(payload, opts).await,
            #[cfg(feature = "jobs-postgres")]
            Origin::Database(sink) => sink.enqueue(payload, opts).await,
            #[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
            Origin::Tenant(run) => run.queue().enqueue(payload, opts).await,
        }
    }

    /// This run, told when another worker takes over its row.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn with_lease(mut self, lease: LeaseSignal) -> Self {
        self.lease = lease;
        self
    }

    /// The job's id, stable across its retries.
    #[must_use]
    pub fn id(&self) -> &JobId {
        &self.id
    }

    /// [`Self::id`] under `scope`, for an outside system such as a payment
    /// API. Pass what tells this queue's table apart from others, e.g. the
    /// tenant slug when each tenant has its own job table.
    #[must_use]
    pub fn idempotency_key(&self, scope: &str) -> String {
        format!("{scope}:{}", self.id)
    }

    /// This run's number: 1 for the first run, 2 for the first retry.
    #[must_use]
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// `true` once the queue is shutting down or [`Self::lease_lost`].
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.stop.is_set() || self.lease.is_lost()
    }

    /// Resolves once the queue starts shutting down: the job then has the
    /// shutdown grace period to finish before it is aborted and re-queued.
    /// Also resolves when [`Self::lease_lost`].
    pub async fn stopping(&self) {
        let mut stop = self.stop.clone();
        tokio::select! {
            () = stop.wait() => {}
            () = self.lease.wait() => {}
        }
    }

    /// `true` once a database queue found another worker holding this
    /// run's row: the job may be running there too, and this run's result
    /// is dropped. Stop early.
    #[must_use]
    pub fn lease_lost(&self) -> bool {
        self.lease.is_lost()
    }
}

impl std::fmt::Debug for JobCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobCtx")
            .field("id", &self.id)
            .field("attempt", &self.attempt)
            .field("stopping", &self.is_stopping())
            .field("lease_lost", &self.lease_lost())
            .finish()
    }
}

/// A run's view of its row lease; never fires on the in-memory queue.
#[derive(Clone, Default)]
pub(crate) struct LeaseSignal(Option<watch::Receiver<bool>>);

/// The heartbeat's side of a [`LeaseSignal`].
#[cfg(feature = "jobs-postgres")]
pub(crate) struct LeaseLoss(watch::Sender<bool>);

#[cfg(feature = "jobs-postgres")]
impl LeaseLoss {
    pub(crate) fn new() -> (Self, LeaseSignal) {
        let (tx, rx) = watch::channel(false);
        (Self(tx), LeaseSignal(Some(rx)))
    }

    pub(crate) fn fire(&self) {
        let _ = self.0.send(true);
    }
}

impl LeaseSignal {
    pub(crate) fn is_lost(&self) -> bool {
        self.0.as_ref().is_some_and(|rx| *rx.borrow())
    }

    /// Pends forever unless the lease is lost, even once the heartbeat ends.
    async fn wait(&self) {
        if let Some(mut rx) = self.0.clone() {
            if rx.wait_for(|lost| *lost).await.is_ok() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

// ------------------------------------------------------------------ Queue trait

/// Where a job type and its handler are registered: every queue, and the
/// tenant job workers, which run on no single queue.
///
/// Native async, never `dyn` (the methods are generic): implement it with
/// plain `async fn`, no `#[async_trait]`. The futures must be `Send`.
pub trait JobRegistry: Send + Sync + 'static {
    /// Register a job type. Must be called before `dispatch::<T>` or `start`.
    fn register<T: Job>(&self) -> impl Future<Output = ()> + Send;

    /// Register `T` with `run` in place of [`Job::run_with`], so the
    /// handler can hold state the payload cannot carry, such as a mailer.
    /// `run` gets the run's [`JobCtx`].
    ///
    /// The built-in queues override this. The default ignores `run`
    /// and registers [`Job::run`], so a custom queue keeps compiling.
    fn register_with<T, F, Fut>(&self, run: F) -> impl Future<Output = ()> + Send
    where
        T: Job,
        F: Fn(T, JobCtx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        async move {
            drop(run);
            tracing::warn!(
                target: "rustango::jobs",
                job = T::NAME,
                "this JobRegistry does not override register_with; the handler is ignored \
                 and Job::run (with any process-wide fallback) runs instead"
            );
            self.register::<T>().await;
        }
    }
}

/// Where a job is sent: a queue, or one tenant's queue.
///
/// Native async, never `dyn` (the methods are generic).
pub trait JobSink: Send + Sync {
    /// Enqueue a job for asynchronous execution.
    fn dispatch<T: Job>(&self, payload: &T) -> impl Future<Output = Result<(), JobError>> + Send;

    /// Enqueue with [`Dispatch`] options and return the job's id.
    ///
    /// The built-in sinks implement it. The default refuses, so a
    /// custom queue keeps compiling.
    fn enqueue<T: Job>(
        &self,
        payload: &T,
        opts: Dispatch,
    ) -> impl Future<Output = Result<Enqueued, JobError>> + Send {
        async move {
            drop(opts);
            let _ = payload;
            Err(JobError::Queue(format!(
                "this JobSink does not implement enqueue (job `{}`)",
                T::NAME
            )))
        }
    }

    /// Enqueue `payload` to run no earlier than `when`. Keep the id to
    /// [`Self::cancel`] it.
    fn dispatch_at<T: Job>(
        &self,
        payload: &T,
        when: chrono::DateTime<chrono::Utc>,
    ) -> impl Future<Output = Result<JobId, JobError>> + Send {
        async move {
            self.enqueue(payload, Dispatch::at(when))
                .await
                .map(Enqueued::into_id)
        }
    }

    /// Drop a job no worker has started, or one waiting on a retry:
    /// `Ok(true)` when it was dropped, `Ok(false)` when it is running,
    /// done or unknown. A running job is never stopped.
    fn cancel(&self, id: &JobId) -> impl Future<Output = Result<bool, JobError>> + Send {
        async move {
            Err(JobError::Queue(format!(
                "this JobSink does not implement cancel (job {id})"
            )))
        }
    }
}

/// Pluggable job-queue backend: a [`JobRegistry`] and a [`JobSink`] with
/// workers of its own.
///
/// Native async, never `dyn` (the methods are generic): implement it with
/// plain `async fn`, no `#[async_trait]`. The futures must be `Send`.
pub trait JobQueue: JobRegistry + JobSink {
    /// Spawn worker tasks. Calling `start` twice is a no-op; `start`
    /// after [`Self::shutdown`] starts a fresh set of workers.
    fn start(&self) -> impl Future<Output = ()> + Send;

    /// Stop all workers: running jobs get the shutdown grace period
    /// ([`DEFAULT_SHUTDOWN_GRACE`]), then are aborted and handed back
    /// to the queue. Queued jobs stay queued for the next `start`.
    ///
    /// A running job sees the stop through [`JobCtx::stopping`]. An aborted
    /// one runs again from the start, so jobs are at-least-once: make them
    /// idempotent, for example with [`JobCtx::id`].
    fn shutdown(&self) -> impl Future<Output = ()> + Send;

    /// Number of jobs currently queued (waiting to be picked up).
    fn pending_count(&self) -> impl Future<Output = usize> + Send;
}

// ------------------------------------------------------------------ Lifecycle

/// How long `shutdown` lets running jobs finish before aborting them.
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// The tasks of one `start()`, each under a key that names it when it is
/// aborted. A queue holds `None` while stopped, so each restart gets a
/// fresh stop signal. Finished tasks are reaped on each spawn.
pub(crate) struct Running<K = usize> {
    tasks: JoinSet<()>,
    keys: HashMap<tokio::task::Id, K>,
    stop: watch::Sender<bool>,
}

/// A worker's view of its run's stop signal.
#[derive(Clone)]
pub(crate) struct StopSignal(watch::Receiver<bool>);

impl StopSignal {
    /// Also true once the queue is dropped without `shutdown`.
    pub(crate) fn is_set(&self) -> bool {
        *self.0.borrow() || self.0.has_changed().is_err()
    }

    /// Resolves once the run stops, or its queue is dropped.
    pub(crate) async fn wait(&mut self) {
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

impl<K> Running<K> {
    pub(crate) fn new() -> (Self, StopSignal) {
        let (stop, rx) = watch::channel(false);
        let run = Self {
            tasks: JoinSet::new(),
            keys: HashMap::new(),
            stop,
        };
        (run, StopSignal(rx))
    }

    /// Another view of this run's stop signal.
    #[cfg_attr(
        not(all(feature = "jobs-postgres", feature = "tenancy")),
        allow(dead_code)
    )]
    pub(crate) fn signal(&self) -> StopSignal {
        StopSignal(self.stop.subscribe())
    }

    pub(crate) fn spawn<F>(&mut self, key: K, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.reap();
        let handle = self.tasks.spawn(task);
        self.keys.insert(handle.id(), key);
    }

    fn reap(&mut self) {
        while let Some(done) = self.tasks.try_join_next_with_id() {
            let id = match done {
                Ok((id, ())) => id,
                Err(e) => e.id(),
            };
            self.keys.remove(&id);
        }
    }

    /// Signal stop, wait up to `grace` for every task, then abort the
    /// rest. Returns the keys of the aborted tasks.
    pub(crate) async fn stop(self, grace: Duration) -> Vec<K> {
        self.stop_by(tokio::time::Instant::now() + grace).await
    }

    /// [`Self::stop`] with one `deadline` shared by many runs.
    pub(crate) async fn stop_by(mut self, deadline: tokio::time::Instant) -> Vec<K> {
        let _ = self.stop.send(true);
        loop {
            match tokio::time::timeout_at(deadline, self.tasks.join_next_with_id()).await {
                Ok(None) => return Vec::new(),
                Ok(Some(done)) => {
                    let id = match done {
                        Ok((id, ())) => id,
                        Err(e) => e.id(),
                    };
                    self.keys.remove(&id);
                }
                Err(_) => break,
            }
        }
        self.tasks.abort_all();
        let mut aborted = Vec::new();
        while let Some(done) = self.tasks.join_next_with_id().await {
            match done {
                Err(e) if e.is_cancelled() => aborted.extend(self.keys.remove(&e.id())),
                Ok((id, ())) => drop(self.keys.remove(&id)),
                Err(e) => drop(self.keys.remove(&e.id())),
            }
        }
        aborted
    }
}

// ------------------------------------------------------------------ JobEnvelope

#[derive(Debug, Clone)]
struct JobEnvelope {
    name: &'static str,
    /// Set at dispatch; a retry or a re-queue keeps it.
    id: JobId,
    payload: serde_json::Value,
    attempt: u32,
    max_attempts: u32,
    /// The caller's ambient context, captured at `dispatch`.
    ///
    /// Captured here rather than where the worker spawns, because
    /// workers are spawned once at `start()` — by then the caller is
    /// long gone and there is nothing to inherit. The context has to
    /// travel with the job.
    context: crate::core::task_context::TaskContext,
    /// A parked retry's due time; it survives a shutdown and restart.
    not_before: Option<tokio::time::Instant>,
    unique: Option<UniqueKey>,
    limit: Option<JobLimit>,
}

/// The jobs an in-memory queue holds, for `cancel` and unique keys.
#[derive(Default)]
struct Ledger {
    live: HashMap<JobId, Live>,
    unique: HashMap<(&'static str, UniqueKey), JobId>,
    /// Running jobs by [`JobLimit`] key.
    limited: HashMap<Arc<str>, u32>,
    /// Jobs waiting for a seat, by key, in arrival order.
    waiting: HashMap<Arc<str>, std::collections::VecDeque<JobEnvelope>>,
    /// The queue's channel: a freed seat sends its key's next job.
    wake: Option<mpsc::UnboundedSender<JobEnvelope>>,
}

/// What [`Ledger::start`] found.
enum Start {
    Run,
    Cancelled,
    /// Its limit's key has as many running as it allows.
    Full,
}

struct Live {
    unique: Option<(&'static str, UniqueKey)>,
    limit: Option<JobLimit>,
    running: bool,
    /// Enqueued in an `atomic` block that has not committed yet.
    uncommitted: bool,
}

impl Ledger {
    /// The job that holds `job`'s unique key, if another does.
    fn holder(&self, job: &JobEnvelope) -> Option<JobId> {
        let key = job.unique.clone()?;
        self.unique.get(&(job.name, key)).cloned()
    }

    /// Track `job`, or name the job that holds its key. `uncommitted` holds
    /// the key for a job that waits for its block's commit.
    fn admit(&mut self, job: &JobEnvelope, uncommitted: bool) -> Result<(), JobId> {
        if let Some(holder) = self.holder(job) {
            return Err(holder);
        }
        let unique = job.unique.clone().map(|k| (job.name, k));
        if let Some(key) = &unique {
            self.unique.insert(key.clone(), job.id.clone());
        }
        let live = Live {
            unique,
            limit: job.limit.clone(),
            running: false,
            uncommitted,
        };
        self.live.insert(job.id.clone(), live);
        Ok(())
    }

    /// Its block committed: the job is queued now.
    fn commit(&mut self, id: &JobId) {
        if let Some(j) = self.live.get_mut(id) {
            j.uncommitted = false;
        }
    }

    /// Mark `id` running, unless it was cancelled or its limit is full.
    fn start(&mut self, id: &JobId) -> Start {
        let Some(j) = self.live.get_mut(id) else {
            return Start::Cancelled;
        };
        if let Some(limit) = &j.limit {
            let running = self.limited.entry(Arc::clone(&limit.key)).or_default();
            if *running >= limit.max.get() {
                return Start::Full;
            }
            *running += 1;
        }
        j.running = true;
        Start::Run
    }

    /// Park `job` until a seat of its full limit frees.
    fn wait_for_seat(&mut self, job: JobEnvelope) {
        if let Some(limit) = &job.limit {
            let key = Arc::clone(&limit.key);
            self.waiting.entry(key).or_default().push_back(job);
        }
    }

    /// A running job's seat under its limit is free again: its key's next
    /// waiting job goes back on the queue.
    fn stop_running(&mut self, limit: Option<&JobLimit>) {
        let Some(limit) = limit else {
            return;
        };
        if let Some(n) = self.limited.get_mut(&limit.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.limited.remove(&limit.key);
            }
        }
        self.pass_seat(limit);
    }

    /// Send the next live job waiting on `limit`'s key while it has a seat
    /// by that job's own limit. Also when a cancelled job is skipped: a
    /// seat's wake sent for it must not be lost with it.
    fn pass_seat(&mut self, limit: &JobLimit) {
        let running = self.limited.get(&limit.key).copied().unwrap_or(0);
        let Some(waiting) = self.waiting.get_mut(&limit.key) else {
            return;
        };
        // Cancelled while they waited: the seat goes to the next one.
        while waiting
            .front()
            .is_some_and(|job| !self.live.contains_key(&job.id))
        {
            waiting.pop_front();
        }
        let has_seat =
            |job: &JobEnvelope| job.limit.as_ref().is_some_and(|l| running < l.max.get());
        if waiting.front().is_some_and(has_seat) {
            if let (Some(job), Some(wake)) = (waiting.pop_front(), &self.wake) {
                let _ = wake.send(job);
            }
        }
        if waiting.is_empty() {
            self.waiting.remove(&limit.key);
        }
    }

    fn requeue(&mut self, id: &JobId) {
        let freed = self
            .live
            .get_mut(id)
            .and_then(|j| std::mem::take(&mut j.running).then(|| j.limit.clone()))
            .flatten();
        self.stop_running(freed.as_ref());
    }

    fn finish(&mut self, id: &JobId) {
        if let Some(j) = self.live.remove(id) {
            if j.running {
                self.stop_running(j.limit.as_ref());
            }
            if let Some(key) = j.unique {
                self.unique.remove(&key);
            }
        }
    }

    /// Drop `id` unless a worker runs it or its block has not committed.
    fn cancel(&mut self, id: &JobId) -> bool {
        if self.live.get(id).is_none_or(|j| j.running || j.uncommitted) {
            return false;
        }
        self.finish(id);
        true
    }
}

type SharedLedger = Arc<std::sync::Mutex<Ledger>>;

/// A key held for a job in an uncommitted block; dropped unfired (a
/// rollback drops the block's `on_commit` hooks) it frees the key.
struct Reservation {
    ledger: SharedLedger,
    id: Option<JobId>,
}

impl Reservation {
    fn keep(mut self) -> JobId {
        self.id.take().expect("kept once")
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            lock(&self.ledger).finish(&id);
        }
    }
}

fn lock(ledger: &SharedLedger) -> std::sync::MutexGuard<'_, Ledger> {
    ledger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ------------------------------------------------------------------ Handler registry

/// Type-erased async handler. The queue stores one per registered Job::NAME.
/// It takes the payload and the run's context.
type HandlerFn =
    Arc<dyn Fn(sealed::Stored, JobCtx) -> Pin<Box<dyn Future<Output = Ran> + Send>> + Send + Sync>;

/// One run's result, and the wait before its retry should it fail.
struct Ran {
    result: Result<(), JobError>,
    retry_in: Duration,
}

tokio::task_local! {
    /// The least wait a running job asked for, see [`retry_after`].
    static RETRY_AFTER: std::cell::Cell<Option<Duration>>;
}

/// From inside [`Job::run`]: wait at least `at_least` before the retry,
/// as a receiver's `Retry-After` asks. Outside a run it does nothing.
#[cfg_attr(not(feature = "webhook-delivery"), allow(dead_code))]
pub(crate) fn retry_after(at_least: Duration) {
    let _ =
        RETRY_AFTER.try_with(|hint| hint.set(Some(hint.get().unwrap_or_default().max(at_least))));
}

/// A finished run's next step; one rule for every queue.
enum Next {
    Done,
    /// Run again after `wait`; `error` is the failed run's message.
    Retry {
        wait: Duration,
        error: String,
    },
    DeadLetter(String),
}

impl Ran {
    /// `runs` counts this run.
    fn next(self, runs: u32, max_attempts: u32) -> Next {
        let (error, again) = match self.result {
            Ok(()) => return Next::Done,
            Err(JobError::Retryable(error)) => (error, true),
            Err(e) => {
                // A follow-up enqueue that met a busy database, say.
                let again = matches!(&e, JobError::Store(db) if db.is_try_later());
                (e.to_string(), again)
            }
        };
        if again && !attempts_spent(runs, max_attempts) {
            return Next::Retry {
                wait: self.retry_in,
                error,
            };
        }
        Next::DeadLetter(error)
    }
}

/// `true` once `runs` finished runs leave no attempt for another.
fn attempts_spent(runs: u32, max_attempts: u32) -> bool {
    runs >= max_attempts.max(1)
}

/// The youngest lease a sweep may free: a heartbeat that waits for a
/// connection must not lose a live one.
#[cfg(feature = "jobs-postgres")]
pub(crate) fn lease_floor(acquire_timeout: Duration, heartbeat: Duration) -> Duration {
    acquire_timeout + heartbeat * 3
}

/// A job's backoff, capped at a year so a runaway hook cannot overflow
/// a deadline.
fn cap_backoff(wait: Duration) -> Duration {
    wait.min(Duration::from_secs(365 * 86_400))
}

/// One registered job type, as the workers need it.
#[derive(Clone)]
struct Registered {
    handler: HandlerFn,
    /// `JobDeadLetter` needs the static name.
    name: &'static str,
    current_shape: fn(serde_json::Value) -> serde_json::Value,
    codec: PayloadCodec,
    #[cfg(feature = "jobs-postgres")]
    history: HistoryMode,
    history_errors: bool,
}

/// `payload` as this release writes `T`. A row an older release stored
/// can hold what the current shape leaves out, such as a webhook's
/// signing secret. One that does not decode is returned as is.
fn current_shape<T: Job>(payload: serde_json::Value) -> serde_json::Value {
    serde_json::from_value::<T>(payload.clone())
        .ok()
        .and_then(|job| serde_json::to_value(job).ok())
        .unwrap_or(payload)
}

/// The error of a job whose earlier runs spent its attempts.
const NO_ATTEMPTS_LEFT: &str = "no attempts left: an earlier run stopped without finishing";

/// The same in memory, where only a shutdown stops a run.
const ABORTED_AT_SHUTDOWN: &str = "attempts spent by runs aborted at shutdown";

impl Registered {
    /// `error` as the database and the log keep it: a sealed job's text is
    /// withheld, as it can quote the payload the Jobs page hides.
    fn kept_error(&self, error: &str) -> String {
        let fixed =
            sealed::is_fixed(error) || [NO_ATTEMPTS_LEFT, ABORTED_AT_SHUTDOWN].contains(&error);
        if self.codec == PayloadCodec::Sealed && !self.history_errors && !fixed {
            let hash = crate::hex::hex_encode(&Sha256::digest(error.as_bytes()));
            return format!("withheld: {} bytes, sha256 {hash}", error.len());
        }
        error.to_owned()
    }

    /// The dead letter for a job of this type, its payload in the current
    /// shape; a sealed job's is redacted.
    fn dead_letter(
        &self,
        payload: serde_json::Value,
        attempts: u32,
        error: String,
    ) -> JobDeadLetter {
        let payload = match self.codec {
            PayloadCodec::Sealed => sealed::redacted(),
            _ => (self.current_shape)(payload),
        };
        JobDeadLetter {
            name: self.name,
            payload,
            attempts,
            error,
            #[cfg(feature = "tenancy")]
            tenant: None,
        }
    }
}

/// A small set of job names that pickups read without the registry's lock.
#[cfg(feature = "jobs-postgres")]
#[derive(Default)]
pub(crate) struct NameSet {
    /// Read at every pickup, so the usual empty set costs no lock.
    any: std::sync::atomic::AtomicBool,
    names: std::sync::Mutex<Arc<[String]>>,
}

#[cfg(feature = "jobs-postgres")]
impl NameSet {
    /// The names; `None` when there are none.
    fn skip(&self) -> Option<Arc<[String]>> {
        self.any
            .load(std::sync::atomic::Ordering::Acquire)
            .then(|| Arc::clone(&self.lock()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Arc<[String]>> {
        self.names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `true` the first time `name` is noted.
    fn note(&self, name: &str) -> bool {
        let mut names = self.lock();
        if names.iter().any(|n| n == name) {
            return false;
        }
        *names = names.iter().cloned().chain([name.to_owned()]).collect();
        self.any.store(true, std::sync::atomic::Ordering::Release);
        true
    }

    fn forget(&self, name: &str) {
        let mut names = self.lock();
        *names = names.iter().filter(|n| *n != name).cloned().collect();
        self.any
            .store(!names.is_empty(), std::sync::atomic::Ordering::Release);
    }
}

/// How a run ended, for the observer: never the error's text.
fn ended(out: &Result<(), JobError>, lease: Option<&LeaseSignal>) -> End {
    if lease.is_some_and(LeaseSignal::is_lost) {
        // Another worker has the job now, and this result is dropped.
        return End::Failed("lease_lost");
    }
    End::Failed(match out {
        Ok(()) => return End::done(),
        Err(JobError::Retryable(_)) => "retryable",
        Err(JobError::Fatal(_)) => "fatal",
        Err(JobError::Queue(_)) => "queue",
        Err(JobError::TableMissing { .. }) => "table_missing",
        Err(JobError::Invalid { .. }) => "invalid",
        Err(JobError::Store(_)) => "store",
    })
}

#[derive(Default)]
pub(crate) struct HandlerRegistry {
    handlers: HashMap<&'static str, Registered>,
    /// Names a worker picked and found no handler for. Pickups leave them in
    /// the table, so a name is handed back once, not in a loop. Written only
    /// under the registry's lock, so a handler registered meanwhile is never
    /// left out.
    #[cfg(feature = "jobs-postgres")]
    unhandled: Arc<NameSet>,
    /// Types with [`HistoryMode::Never`]: their claims store no start.
    #[cfg(feature = "jobs-postgres")]
    unrecorded: Arc<NameSet>,
}

impl HandlerRegistry {
    fn register<T: Job>(&mut self) {
        self.register_with::<T, _, _>(|job: T, ctx| async move { job.run_with(&ctx).await });
    }

    /// Register `T` with `run` standing in for [`Job::run_with`].
    fn register_with<T, F, Fut>(&mut self, run: F)
    where
        T: Job,
        F: Fn(T, JobCtx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        sealed::require_sealable::<T>();
        sealed::note_registered::<T>();
        observe::note_job(T::NAME);
        let run = Arc::new(run);
        let handler: HandlerFn = Arc::new(move |payload, ctx: JobCtx| {
            let run = run.clone();
            // 0-based, as the backoff hooks count.
            let failed_attempt = ctx.attempt().saturating_sub(1);
            Box::pin(async move {
                let job: T = match sealed::decode(payload) {
                    Ok(job) => job,
                    Err(e) => {
                        if let Some(watch) = ctx.watch(T::NAME) {
                            watch.finish(&End::Failed("undecodable"));
                        }
                        return Ran {
                            result: Err(e),
                            retry_in: cap_backoff(T::retry_backoff(failed_attempt)),
                        };
                    }
                };
                // A panicking override falls back to the type's backoff, not a dead worker.
                let delay = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    job.retry_delay(failed_attempt)
                }))
                .unwrap_or_else(|_| T::retry_backoff(failed_attempt));
                let (result, asked) = RETRY_AFTER
                    .scope(std::cell::Cell::new(None), async move {
                        let watch = ctx.watch(T::NAME);
                        let lease = watch.as_ref().map(|_| ctx.lease.clone());
                        let run = observe::watched(
                            watch,
                            || run(job, ctx),
                            |out| ended(out, lease.as_ref()),
                        );
                        // A panic is a failed run, not a dead worker.
                        let result =
                            crate::panic_guard::catch_unwind(run)
                                .await
                                .unwrap_or_else(|panic| {
                                    let msg = crate::panic_guard::panic_message(&*panic);
                                    Err(JobError::Retryable(format!("job panicked: {msg}")))
                                });
                        (result, RETRY_AFTER.with(std::cell::Cell::get))
                    })
                    .await;
                Ran {
                    result,
                    retry_in: cap_backoff(asked.map_or(delay, |a| a.max(delay))),
                }
            })
        });
        let entry = Registered {
            handler,
            name: T::NAME,
            current_shape: current_shape::<T>,
            codec: T::PAYLOAD,
            #[cfg(feature = "jobs-postgres")]
            history: T::HISTORY,
            history_errors: T::HISTORY_ERRORS,
        };
        self.handlers.insert(T::NAME, entry);
        #[cfg(feature = "jobs-postgres")]
        if T::HISTORY == HistoryMode::Never {
            self.unrecorded.note(T::NAME);
        } else {
            self.unrecorded.forget(T::NAME);
        }
        #[cfg(feature = "jobs-postgres")]
        self.unhandled.forget(T::NAME);
    }

    fn lookup(&self, name: &str) -> Option<Registered> {
        self.handlers.get(name).cloned()
    }

    /// The handler of a picked row; a name without one is noted, and logged
    /// the first time.
    #[cfg(feature = "jobs-postgres")]
    fn lookup_or_skip(&self, name: &str) -> Option<Registered> {
        let found = self.lookup(name);
        if found.is_none() && self.unhandled.note(name) {
            tracing::warn!(
                target: "rustango::jobs", job = %name,
                "no handler registered for this job; its rows are left to other workers"
            );
        }
        found
    }

    /// A registered job that seals its payload, for the boot key check.
    #[cfg(feature = "jobs-postgres")]
    fn sealed_job(&self) -> Option<&'static str> {
        self.handlers
            .values()
            .find(|r| r.codec == PayloadCodec::Sealed)
            .map(|r| r.name)
    }

    /// Refuse a dispatch nothing on this queue would run.
    fn require(&self, name: &str) -> Result<(), JobError> {
        if self.handlers.contains_key(name) {
            return Ok(());
        }
        Err(JobError::Queue(format!(
            "job `{name}` has no handler on this queue; register it before dispatching"
        )))
    }
}

// ------------------------------------------------------------------ DeadLetter

/// Callback invoked when a job exhausts retries or returns `Fatal`.
pub type DeadLetterFn =
    Arc<dyn Fn(JobDeadLetter) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JobDeadLetter {
    pub name: &'static str,
    pub payload: serde_json::Value,
    pub attempts: u32,
    pub error: String,
    /// The tenant whose worker ran it; `None` on a queue of one database.
    #[cfg(feature = "tenancy")]
    pub tenant: Option<crate::core::tenant::TenantSlug>,
}

/// Run a dead-letter callback; a panic in it is logged, not propagated.
pub(crate) async fn deliver_dead_letter(cb: DeadLetterFn, dl: JobDeadLetter) {
    let name = dl.name;
    if let Err(panic) = crate::panic_guard::catch_unwind(async move { cb(dl).await }).await {
        let msg = crate::panic_guard::panic_message(&*panic);
        tracing::error!(target: "rustango::jobs", job = name, panic = msg, "dead-letter callback panicked");
    }
}

/// [`Job::max_attempts`] as the queues read it: 0 would never run.
pub(crate) fn max_attempts<T: Job>(job: &T) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.max_attempts()))
        .unwrap_or(T::MAX_ATTEMPTS)
        .max(1)
}

/// `base`, doubled for each earlier failure and capped at `base · 2^10`.
/// `failed_attempt` is 0-based, so the first retry waits `base`.
#[must_use]
pub fn exponential_backoff(base: Duration, failed_attempt: u32) -> Duration {
    base.saturating_mul(1u32 << failed_attempt.min(10))
}

// ------------------------------------------------------------------ InMemoryJobQueue

/// In-process job queue built on tokio mpsc channels.
///
/// **Nothing is persisted.** Queued and in-flight jobs are lost when
/// the process restarts. For production or multi-process deploys use
/// `pg::PgJobQueue` (feature `jobs-postgres`).
pub struct InMemoryJobQueue {
    sink: Arc<MemorySink>,
    /// Owned by the queue, not a run, so jobs outlive a `shutdown`.
    rx: Arc<Mutex<mpsc::UnboundedReceiver<JobEnvelope>>>,
    run: Mutex<Option<InMemoryRun>>,
    worker_count: usize,
    dead_letter: Arc<Mutex<Option<DeadLetterFn>>>,
    /// Backoff timers; `shutdown` fires them at once and joins them.
    retries: Arc<std::sync::Mutex<JoinSet<()>>>,
    shutdown_grace: Duration,
}

/// The side of an in-memory queue that takes jobs, shared with its runs.
pub(crate) struct MemorySink {
    tx: mpsc::UnboundedSender<JobEnvelope>,
    registry: Mutex<HandlerRegistry>,
    pending: Arc<std::sync::atomic::AtomicUsize>,
    ledger: SharedLedger,
}

/// The job each worker is running, so an aborted one can be re-queued.
type CurrentJob = Arc<std::sync::Mutex<Option<JobEnvelope>>>;

struct InMemoryRun {
    run: Running,
    current: Vec<CurrentJob>,
}

impl InMemoryJobQueue {
    /// Build a queue with `worker_count` worker tasks (call `start` to spawn them).
    #[must_use]
    pub fn with_workers(worker_count: usize) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let wake = tx.clone();
        Self {
            sink: Arc::new(MemorySink {
                tx,
                registry: Mutex::default(),
                pending: Arc::default(),
                ledger: Arc::new(std::sync::Mutex::new(Ledger {
                    wake: Some(wake),
                    ..Ledger::default()
                })),
            }),
            rx: Arc::new(Mutex::new(rx)),
            run: Mutex::new(None),
            worker_count,
            dead_letter: Arc::new(Mutex::new(None)),
            retries: Arc::default(),
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        }
    }

    /// How long `shutdown` waits for running jobs before aborting them
    /// (default [`DEFAULT_SHUTDOWN_GRACE`]). An aborted job is re-queued.
    #[must_use]
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Default: 4 workers.
    #[must_use]
    pub fn new() -> Self {
        Self::with_workers(4)
    }

    /// Set a callback invoked for jobs that exhaust retries or return Fatal.
    /// Use this to write dead-letter rows to a DB / Slack / Sentry.
    pub async fn on_dead_letter<F, Fut>(&self, callback: F)
    where
        F: Fn(JobDeadLetter) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let boxed: DeadLetterFn = Arc::new(move |dl| Box::pin(callback(dl)));
        *self.dead_letter.lock().await = Some(boxed);
    }
}

impl Default for InMemoryJobQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Build an [`InMemoryJobQueue`] from a loaded
/// [`crate::config::JobsSettings`]. Uses `s.concurrency`, or 4 workers
/// when it is unset; 0 becomes 1.
///
/// ## Why only the in-memory backend?
///
/// [`JobQueue`] is not object-safe: `register<T>` and `dispatch<T>`
/// are generic, so `Arc<dyn JobQueue>` does not compile. There can be
/// no runtime backend picker with one shared return type. Wire any
/// other backend yourself:
///
/// ```ignore
/// let queue = match cfg.jobs.backend.as_deref() {
///     Some("pg") => Arc::new(rustango::jobs::pg::PgJobQueue::new(pool.clone())),
///     _ => rustango::jobs::inmemory_from_settings(&cfg.jobs),
/// };
/// ```
///
/// This function only reads `s.backend` to warn on a mismatch.
#[cfg(feature = "config")]
#[must_use]
pub fn inmemory_from_settings(s: &crate::config::JobsSettings) -> Arc<InMemoryJobQueue> {
    let workers = match s.concurrency {
        // No worker would take jobs and never run them.
        Some(0) => {
            tracing::warn!(target: "rustango::jobs", "`[jobs] concurrency = 0` starts no worker; using 1");
            1
        }
        Some(n) => n as usize,
        None => 4,
    };
    if let Some(backend) = s.backend.as_deref() {
        if backend != "memory" {
            tracing::warn!(
                target: "rustango::jobs",
                backend = %backend,
                "jobs.backend = `{backend}` but inmemory_from_settings only builds InMemoryJobQueue. \
                 Wire the desired backend directly via Arc::new(...). See the docstring."
            );
        }
    }
    Arc::new(InMemoryJobQueue::with_workers(workers))
}

impl JobRegistry for InMemoryJobQueue {
    async fn register<T: Job>(&self) {
        self.sink.registry.lock().await.register::<T>();
    }

    async fn register_with<T, F, Fut>(&self, run: F)
    where
        T: Job,
        F: Fn(T, JobCtx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        self.sink
            .registry
            .lock()
            .await
            .register_with::<T, F, Fut>(run);
    }
}

impl MemorySink {
    async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        // Memory is the job's only copy, and only this process's workers read it.
        self.registry.lock().await.require(T::NAME)?;
        let value = serde_json::to_value(payload).map_err(|e| JobError::Queue(e.to_string()))?;
        let not_before = match opts.run_at {
            Some(at) => Some(instant_at(at)?),
            None => None,
        };
        let envelope = JobEnvelope {
            name: T::NAME,
            id: JobId(uuid::Uuid::new_v4().to_string().into()),
            payload: value,
            attempt: 0,
            max_attempts: max_attempts(payload),
            // Captured here, at the hand-off. A worker is spawned at
            // boot and has no caller to inherit from.
            context: crate::core::task_context::TaskContext::capture().with_trace(observe::link()),
            not_before,
            unique: opts.unique,
            limit: opts.limit,
        };
        // Inside an `atomic` block the job waits for the commit, as on
        // the DB queue, and a rollback drops it.
        if crate::sql::in_any_block() {
            // The key is held from here, so a second enqueue sees it as on the DB queue.
            if let Err(holder) = lock(&self.ledger).admit(&envelope, true) {
                return Ok(Enqueued::Duplicate(holder));
            }
            let id = envelope.id.clone();
            let reservation = Reservation {
                ledger: self.ledger.clone(),
                id: Some(id.clone()),
            };
            let (tx, pending, ledger) =
                (self.tx.clone(), self.pending.clone(), self.ledger.clone());
            crate::sql::on_commit(move || {
                let id = reservation.keep();
                lock(&ledger).commit(&id);
                if let Err(e) = enqueue(&tx, &pending, envelope) {
                    lock(&ledger).finish(&id);
                    tracing::error!(target: "rustango::jobs", error = %e, "job dispatched in a committed block was lost");
                }
            });
            return Ok(Enqueued::Queued(id));
        }
        submit(&self.tx, &self.pending, &self.ledger, envelope)
    }
}

impl JobSink for InMemoryJobQueue {
    async fn dispatch<T: Job>(&self, payload: &T) -> Result<(), JobError> {
        self.enqueue(payload, Dispatch::now()).await.map(drop)
    }

    /// Inside an `atomic` block the job waits for the commit; its unique
    /// key is held from the enqueue, and freed by a rollback.
    async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        self.sink.enqueue(payload, opts).await
    }

    async fn cancel(&self, id: &JobId) -> Result<bool, JobError> {
        let dropped = lock(&self.sink.ledger).cancel(id);
        if dropped {
            // Its envelope is skipped when a worker reaches it.
            self.sink
                .pending
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(dropped)
    }
}

impl JobQueue for InMemoryJobQueue {
    async fn start(&self) {
        let mut slot = self.run.lock().await;
        if slot.is_some() {
            return; // already started
        }
        let (mut run, stop) = Running::new();
        let mut current = Vec::with_capacity(self.worker_count);
        for n in 0..self.worker_count {
            let job = CurrentJob::default();
            current.push(job.clone());
            let worker = InMemoryWorker {
                rx: self.rx.clone(),
                sink: self.sink.clone(),
                dead_letter: self.dead_letter.clone(),
                retries: self.retries.clone(),
                stop: stop.clone(),
                current: job,
            };
            run.spawn(n, worker_loop(worker));
        }
        *slot = Some(InMemoryRun { run, current });
    }

    async fn shutdown(&self) {
        let mut slot = self.run.lock().await;
        let Some(InMemoryRun { run, current }) = slot.take() else {
            return;
        };
        for n in run.stop(self.shutdown_grace).await {
            // Still counted in `pending`; back on the queue for the next
            // start, with the run spent as on the DB queue.
            if let Some(mut job) = current[n].lock().unwrap().take() {
                tracing::warn!(target: "rustango::jobs", job = job.name, "job aborted at shutdown; re-queued");
                lock(&self.sink.ledger).requeue(&job.id);
                job.attempt += 1;
                let _ = self.sink.tx.send(job);
            }
        }
        // Stop is set, so every parked retry re-queues now, due time kept.
        let mut timers = std::mem::take(&mut *self.retries.lock().unwrap());
        while timers.join_next().await.is_some() {}
    }

    async fn pending_count(&self) -> usize {
        self.sink.pending.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// `at` on the tokio clock; a past time is now.
fn instant_at(at: chrono::DateTime<chrono::Utc>) -> Result<tokio::time::Instant, JobError> {
    let wait = (at - chrono::Utc::now()).to_std().unwrap_or_default();
    tokio::time::Instant::now()
        .checked_add(wait)
        .ok_or_else(|| JobError::Queue(format!("run time {at} is too far ahead")))
}

/// Track the job in the ledger and queue it, unless its key is held.
fn submit(
    tx: &mpsc::UnboundedSender<JobEnvelope>,
    pending: &std::sync::atomic::AtomicUsize,
    ledger: &SharedLedger,
    envelope: JobEnvelope,
) -> Result<Enqueued, JobError> {
    let id = envelope.id.clone();
    if let Err(holder) = lock(ledger).admit(&envelope, false) {
        return Ok(Enqueued::Duplicate(holder));
    }
    enqueue(tx, pending, envelope).inspect_err(|_| lock(ledger).finish(&id))?;
    Ok(Enqueued::Queued(id))
}

/// Count the job pending and queue it.
fn enqueue(
    tx: &mpsc::UnboundedSender<JobEnvelope>,
    pending: &std::sync::atomic::AtomicUsize,
    envelope: JobEnvelope,
) -> Result<(), JobError> {
    pending.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // The queue owns the receiver, so this only fails mid-drop.
    tx.send(envelope).map_err(|e| {
        pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        JobError::Queue(e.to_string())
    })
}

struct InMemoryWorker {
    rx: Arc<Mutex<mpsc::UnboundedReceiver<JobEnvelope>>>,
    sink: Arc<MemorySink>,
    dead_letter: Arc<Mutex<Option<DeadLetterFn>>>,
    retries: Arc<std::sync::Mutex<JoinSet<()>>>,
    stop: StopSignal,
    current: CurrentJob,
}

async fn worker_loop(w: InMemoryWorker) {
    let InMemoryWorker {
        rx,
        sink,
        dead_letter,
        retries,
        mut stop,
        current,
    } = w;
    let MemorySink {
        tx,
        registry,
        pending,
        ledger,
    } = &*sink;
    loop {
        // Stop wins over a ready job; `recv` is cancel-safe.
        let envelope = tokio::select! {
            biased;
            () = stop.wait() => return,
            e = async { rx.lock().await.recv().await } => match e {
                Some(e) => e,
                None => return, // channel closed
            },
        };

        // Cancelled: `cancel` already counted it done.
        {
            let mut ledger = lock(ledger);
            if !ledger.live.contains_key(&envelope.id) {
                if let Some(limit) = &envelope.limit {
                    ledger.pass_seat(limit);
                }
                continue;
            }
        }
        // Before any await, so an abort from here on re-queues it.
        *current.lock().unwrap() = Some(envelope.clone());
        if let Some(until) = envelope
            .not_before
            .filter(|t| *t > tokio::time::Instant::now())
        {
            current.lock().unwrap().take();
            park(&retries, tx, stop.clone(), envelope, until);
            continue;
        }
        if attempts_spent(envelope.attempt, envelope.max_attempts) {
            // Aborted at shutdown on its last run: dead-letter, do not rerun.
            current.lock().unwrap().take();
            lock(ledger).finish(&envelope.id);
            pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let error = ABORTED_AT_SHUTDOWN.to_owned();
            let attempts = envelope.attempt;
            let entry = registry.lock().await.lookup(envelope.name);
            dead_letter_job(&dead_letter, entry.as_ref(), envelope, attempts, error).await;
            continue;
        }

        let handler = {
            let reg = registry.lock().await;
            reg.lookup(envelope.name)
        };

        let Some(entry) = handler else {
            current.lock().unwrap().take();
            lock(ledger).finish(&envelope.id);
            pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            // Memory is its only copy: hand it to the dead-letter callback.
            let attempts = envelope.attempt;
            let error = "no handler registered".to_owned();
            dead_letter_job(&dead_letter, None, envelope, attempts, error).await;
            continue;
        };

        // Cancelled since the check above, or its limit is full: it waits
        // in the ledger, under the same lock, until a seat frees.
        let started = {
            let mut ledger = lock(ledger);
            let started = ledger.start(&envelope.id);
            if matches!(started, Start::Full) {
                ledger.wait_for_seat(envelope.clone());
            }
            started
        };
        match started {
            Start::Run => {}
            Start::Cancelled | Start::Full => {
                current.lock().unwrap().take();
                continue;
            }
        }
        let payload = envelope.payload.clone();
        let ctx = JobCtx::new(
            envelope.id.clone(),
            envelope.attempt + 1,
            stop.clone(),
            Origin::Memory(sink.clone()),
        )
        .with_sender(envelope.context.trace());
        // Run the handler inside the context the caller had at
        // `dispatch`. Without this the job sees none of it — an audit
        // row written here would record `system` and lose the actor.
        let ran = envelope
            .context
            .clone()
            .install((entry.handler)(sealed::Stored::Memory(payload), ctx))
            .await;
        current.lock().unwrap().take();

        let runs = envelope.attempt + 1;
        match ran.next(runs, envelope.max_attempts) {
            Next::Done => {
                lock(ledger).finish(&envelope.id);
                pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            Next::Retry {
                wait: backoff,
                error,
            } => {
                tracing::debug!(target: "rustango::jobs", job = envelope.name, attempt = runs, error = entry.kept_error(&error), "job failed; retrying");
                lock(ledger).requeue(&envelope.id);
                let mut retry = envelope;
                retry.attempt = runs;
                // Still counted in `pending` while parked.
                let until = tokio::time::Instant::now() + backoff;
                park(&retries, tx, stop.clone(), retry, until);
            }
            Next::DeadLetter(error) => {
                // Count it done first: an abort in the callback must not leak `pending`.
                lock(ledger).finish(&envelope.id);
                pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                dead_letter_job(&dead_letter, Some(&entry), envelope, runs, error).await;
            }
        }
    }
}

/// Hold `job` until `until`, then queue it. A shutdown queues it at once
/// with `until` kept, so the next run parks it again.
fn park(
    retries: &std::sync::Mutex<JoinSet<()>>,
    tx: &mpsc::UnboundedSender<JobEnvelope>,
    mut stop: StopSignal,
    mut job: JobEnvelope,
    until: tokio::time::Instant,
) {
    job.not_before = Some(until);
    let tx = tx.clone();
    let mut timers = retries.lock().unwrap();
    while timers.try_join_next().is_some() {}
    timers.spawn(async move {
        tokio::select! {
            () = tokio::time::sleep_until(until) => {}
            () = stop.wait() => {}
        }
        let _ = tx.send(job);
    });
}

async fn dead_letter_job(
    dead_letter: &Mutex<Option<DeadLetterFn>>,
    entry: Option<&Registered>,
    job: JobEnvelope,
    attempts: u32,
    error: String,
) {
    let cb = dead_letter.lock().await.clone();
    if let Some(cb) = cb {
        let dl = match entry {
            Some(entry) => entry.dead_letter(job.payload, attempts, error),
            None => JobDeadLetter {
                name: job.name,
                payload: job.payload,
                attempts,
                error,
                #[cfg(feature = "tenancy")]
                tenant: None,
            },
        };
        // The callback sees who enqueued the job, as the job did.
        job.context.install(deliver_dead_letter(cb, dl)).await;
    } else {
        let error = match entry {
            Some(entry) => entry.kept_error(&error),
            None => error,
        };
        tracing::error!(target: "rustango::jobs", job = job.name, attempts, error, "job dead-lettered");
    }
}

/// Outbound webhook delivery — POSTs HMAC-signed JSON through the
/// background job queue, so retries with backoff come for free. See
/// [`webhook_delivery::WebhookSubscription`].
#[cfg(feature = "webhook-delivery")]
pub mod webhook_delivery;

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(feature = "jobs-postgres")]
    #[test]
    fn a_lease_outlives_a_heartbeat_that_waits_for_a_connection() {
        let (acquire, beat) = (Duration::from_secs(30), Duration::from_secs(10));
        assert_eq!(lease_floor(acquire, beat), Duration::from_secs(60));
    }

    /// One retry rule for both queues: retry until `max_attempts` runs, then dead-letter.
    #[test]
    fn next_retries_until_the_cap_then_dead_letters() {
        let ran = |result| Ran {
            result,
            retry_in: Duration::from_secs(3),
        };
        let retry = || ran(Err(JobError::Retryable("boom".into())));
        assert!(matches!(ran(Ok(())).next(1, 3), Next::Done));
        assert!(matches!(
            retry().next(2, 3),
            Next::Retry { wait, error } if wait == Duration::from_secs(3) && error == "boom"
        ));
        assert!(matches!(retry().next(3, 3), Next::DeadLetter(e) if e == "boom"));
        // A cap of 0 still allows the one run.
        assert!(matches!(retry().next(1, 0), Next::DeadLetter(_)));
        let fatal = ran(Err(JobError::Fatal("no".into()))).next(1, 3);
        assert!(matches!(fatal, Next::DeadLetter(e) if e == "fatal: no"));
        assert!(attempts_spent(3, 3) && !attempts_spent(2, 3) && attempts_spent(1, 0));
        // A busy or lost database is a retry, a broken query is not.
        let store = |e| ran(Err(JobError::Store(crate::sql::ExecError::Driver(e))));
        let busy = || store(sqlx::Error::PoolTimedOut);
        assert!(matches!(busy().next(1, 3), Next::Retry { .. }));
        assert!(matches!(busy().next(3, 3), Next::DeadLetter(_)));
        let away = store(sqlx::Error::Io(std::io::Error::other("reset")));
        assert!(matches!(away.next(1, 3), Next::Retry { .. }));
        let broken = store(sqlx::Error::ColumnNotFound("x".into()));
        assert!(matches!(broken.next(1, 3), Next::DeadLetter(_)));
    }

    /// Pins the documented 1s, 2s, 4s, 8s sequence.
    #[test]
    fn retry_backoff_starts_at_one_second_and_doubles() {
        // `failed_attempt` is 0-based: the run that just failed.
        let ms = |n| Increment::retry_backoff(n).as_millis();
        assert_eq!(ms(0), 1_000, "the first retry waits 1s, not 2s");
        assert_eq!(ms(1), 2_000);
        assert_eq!(ms(2), 4_000);
        assert_eq!(ms(3), 8_000);
    }

    /// The cap, and that it cannot overflow the shift.
    #[test]
    fn retry_backoff_caps_rather_than_overflowing() {
        let ms = |n| Increment::retry_backoff(n).as_millis();
        assert_eq!(ms(10), 1_024_000);
        assert_eq!(
            ms(u32::MAX),
            1_024_000,
            "a runaway attempt count must clamp, not shift past 63 and panic"
        );
    }

    /// A runaway hook is capped at a year, so no deadline overflows.
    #[tokio::test]
    async fn a_runaway_backoff_hook_is_capped_at_a_year() {
        #[derive(Serialize, Deserialize)]
        struct Forever;
        impl Job for Forever {
            const NAME: &'static str = "test:forever";
            fn retry_backoff(_: u32) -> Duration {
                Duration::MAX
            }
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }
        let mut reg = HandlerRegistry::default();
        reg.register::<Forever>();
        let handler = reg.lookup(Forever::NAME).unwrap().handler;
        let wait = handler(sealed::Stored::Memory(serde_json::Value::Null), first_run())
            .await
            .retry_in;
        assert_eq!(wait, Duration::from_secs(365 * 86_400));
        let _ = tokio::time::Instant::now() + wait;
        let _ = chrono::Utc::now() + chrono::Duration::from_std(wait).unwrap();
    }

    /// A job's own `retry_backoff` sets the wait before its retry.
    #[tokio::test]
    async fn a_jobs_backoff_hook_sets_the_retry_delay() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Serialize, Deserialize)]
        struct Quick;
        impl Job for Quick {
            const NAME: &'static str = "test:quick_backoff";
            const MAX_ATTEMPTS: u32 = 3;
            fn retry_backoff(_: u32) -> Duration {
                Duration::from_millis(10)
            }
            async fn run(&self) -> Result<(), JobError> {
                RUNS.fetch_add(1, Ordering::SeqCst);
                Err(JobError::Retryable("again".into()))
            }
        }
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<Quick>().await;
        q.start().await;
        q.dispatch(&Quick).await.unwrap();
        // The default 1s + 2s would take 3s.
        tokio::time::sleep(Duration::from_millis(500)).await;
        q.shutdown().await;
        assert_eq!(RUNS.load(Ordering::SeqCst), 3);
    }

    /// `register_with` hands the closure its run's context on the in-memory queue too.
    #[tokio::test]
    async fn in_memory_register_with_gets_the_runs_ctx() {
        static ATTEMPTS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        #[derive(Serialize, Deserialize)]
        struct Twice;
        impl Job for Twice {
            const NAME: &'static str = "test:ctx_closure";
            fn retry_backoff(_: u32) -> Duration {
                Duration::from_millis(5)
            }
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }
        let q = InMemoryJobQueue::with_workers(1);
        q.register_with(|_: Twice, ctx: JobCtx| async move {
            let attempt = ctx.attempt();
            ATTEMPTS.lock().unwrap().push(attempt);
            if attempt == 1 {
                Err(JobError::Retryable("once more".into()))
            } else {
                Ok(())
            }
        })
        .await;
        q.start().await;
        q.dispatch(&Twice).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        q.shutdown().await;
        assert_eq!(*ATTEMPTS.lock().unwrap(), [1, 2]);
    }

    /// Panicking `retry_delay` / `max_attempts` overrides fall back to the
    /// type's backoff and `MAX_ATTEMPTS`; the worker keeps running.
    #[tokio::test]
    async fn panicking_retry_hooks_fall_back_and_the_worker_survives() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Serialize, Deserialize)]
        struct Hooked;
        impl Job for Hooked {
            const NAME: &'static str = "test:panicking_hooks";
            const MAX_ATTEMPTS: u32 = 3;
            fn retry_backoff(_: u32) -> Duration {
                Duration::from_millis(7)
            }
            fn retry_delay(&self, _: u32) -> Duration {
                panic!("retry_delay hook")
            }
            fn max_attempts(&self) -> u32 {
                panic!("max_attempts hook")
            }
            async fn run(&self) -> Result<(), JobError> {
                RUNS.fetch_add(1, Ordering::SeqCst);
                Err(JobError::Retryable("again".into()))
            }
        }
        assert_eq!(max_attempts(&Hooked), 3);
        let mut reg = HandlerRegistry::default();
        reg.register::<Hooked>();
        let handler = reg.lookup(Hooked::NAME).unwrap().handler;
        let ran = handler(sealed::Stored::Memory(serde_json::Value::Null), first_run()).await;
        assert_eq!(ran.retry_in, Duration::from_millis(7));
        RUNS.store(0, Ordering::SeqCst);

        let q = InMemoryJobQueue::with_workers(1);
        q.register::<Hooked>().await;
        q.register::<Increment>().await;
        q.start().await;
        q.dispatch(&Hooked).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = COUNTER.load(Ordering::SeqCst);
        q.dispatch(&Increment).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        q.shutdown().await;
        assert_eq!(
            RUNS.load(Ordering::SeqCst),
            3,
            "retried on the type's backoff"
        );
        assert!(COUNTER.load(Ordering::SeqCst) > before, "the worker died");
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct Increment;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    impl Job for Increment {
        const NAME: &'static str = "test:increment";
        async fn run(&self) -> Result<(), JobError> {
            COUNTER.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct AlwaysFail {
        fatal: bool,
    }

    impl Job for AlwaysFail {
        const NAME: &'static str = "test:always_fail";
        const MAX_ATTEMPTS: u32 = 2;
        async fn run(&self) -> Result<(), JobError> {
            if self.fatal {
                Err(JobError::Fatal("dead now".into()))
            } else {
                Err(JobError::Retryable("transient".into()))
            }
        }
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct EventuallyOk {
        fail_n: u32,
        success_marker_id: u64,
    }

    static SUCCESSES: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

    impl Job for EventuallyOk {
        const NAME: &'static str = "test:eventually_ok";
        const MAX_ATTEMPTS: u32 = 5;
        async fn run(&self) -> Result<(), JobError> {
            let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            if (n as u32) < self.fail_n {
                Err(JobError::Retryable(format!("attempt {n}")))
            } else {
                SUCCESSES.lock().unwrap().push(self.success_marker_id);
                Ok(())
            }
        }
    }

    /// The job records what the enqueuer's context was.
    ///
    /// Before this, a job ran with no ambient context at all — an audit
    /// row written from one recorded `system`, so "who deleted this?"
    /// was a dead end whenever a job did it.
    ///
    #[tokio::test]
    async fn a_job_sees_the_context_of_whoever_enqueued_it() {
        use crate::orm::audit::{current_source, with_source, AuditSource};

        static SEEN: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

        #[derive(serde::Serialize, serde::Deserialize)]
        struct RecordSource;

        impl Job for RecordSource {
            const NAME: &'static str = "record_source";
            async fn run(&self) -> Result<(), JobError> {
                *SEEN.lock().unwrap() = Some(current_source().as_token());
                Ok(())
            }
        }

        let q = InMemoryJobQueue::with_workers(1);
        q.register::<RecordSource>().await;
        q.start().await;

        with_source(AuditSource::User { id: "99".into() }, async {
            q.dispatch(&RecordSource).await.unwrap();
        })
        .await;

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while SEEN.lock().unwrap().is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        q.shutdown().await;

        assert_eq!(
            SEEN.lock().unwrap().clone(),
            Some("user:99".to_owned()),
            "the job should see who enqueued it"
        );
    }

    /// A job enqueued by nobody in particular stays attributable to the
    /// system — it does not invent an actor.
    #[tokio::test]
    async fn a_job_enqueued_outside_any_scope_is_system() {
        use crate::orm::audit::current_source;

        static SEEN: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

        #[derive(serde::Serialize, serde::Deserialize)]
        struct RecordPlain;

        impl Job for RecordPlain {
            const NAME: &'static str = "record_plain";
            async fn run(&self) -> Result<(), JobError> {
                *SEEN.lock().unwrap() = Some(current_source().as_token());
                Ok(())
            }
        }

        let q = InMemoryJobQueue::with_workers(1);
        q.register::<RecordPlain>().await;
        q.start().await;
        q.dispatch(&RecordPlain).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while SEEN.lock().unwrap().is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        q.shutdown().await;

        assert_eq!(SEEN.lock().unwrap().clone(), Some("system".to_owned()));
    }

    #[tokio::test]
    async fn dispatch_runs_handler() {
        COUNTER.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(2);
        q.register::<Increment>().await;
        q.start().await;
        q.dispatch(&Increment).await.unwrap();
        // Wait briefly for worker
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(COUNTER.load(Ordering::SeqCst), 1);
        q.shutdown().await;
    }

    /// A dispatch inside `atomic` runs only after the commit, never on rollback.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_dispatch_in_a_block_waits_for_its_commit() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Serialize, Deserialize)]
        struct Once;
        impl Job for Once {
            const NAME: &'static str = "test:once_after_commit";
            async fn run(&self) -> Result<(), JobError> {
                RUNS.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let q = Arc::new(InMemoryJobQueue::with_workers(1));
        q.register::<Once>().await;
        q.start().await;
        let q2 = q.clone();
        let rolled: Result<(), _> = crate::sql::atomic(&pool, move |_tx| {
            Box::pin(async move {
                q2.dispatch(&Once).await.unwrap();
                Err(crate::sql::ExecError::AtomicAborted)
            })
        })
        .await;
        assert!(rolled.is_err());
        let q2 = q.clone();
        crate::sql::atomic(&pool, move |_tx| {
            Box::pin(async move {
                q2.dispatch(&Once).await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(RUNS.load(Ordering::SeqCst), 0, "ran before the commit");
                Ok::<_, crate::sql::ExecError>(())
            })
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            RUNS.load(Ordering::SeqCst),
            1,
            "the committed dispatch runs once"
        );
        q.shutdown().await;
    }

    #[tokio::test]
    async fn fatal_error_goes_to_dead_letter() {
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<AlwaysFail>().await;
        let captured: Arc<Mutex<Vec<JobDeadLetter>>> = Arc::new(Mutex::new(Vec::new()));
        let cap = captured.clone();
        q.on_dead_letter(move |dl| {
            let cap = cap.clone();
            async move {
                cap.lock().await.push(dl);
            }
        })
        .await;
        q.start().await;
        q.dispatch(&AlwaysFail { fatal: true }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(captured.lock().await.len(), 1);
        assert!(captured.lock().await[0].error.contains("dead now"));
        q.shutdown().await;
    }

    /// A callback that panics before it returns its future costs no worker.
    #[tokio::test]
    async fn a_dead_letter_callback_that_panics_at_once_keeps_the_worker() {
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<AlwaysFail>().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        q.on_dead_letter(move |_| {
            assert!(
                seen.fetch_add(1, Ordering::SeqCst) > 0,
                "the first call panics"
            );
            async {}
        })
        .await;
        q.start().await;
        for _ in 0..2 {
            q.dispatch(&AlwaysFail { fatal: true }).await.unwrap();
        }
        for _ in 0..200 {
            if calls.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the only worker died");
        q.shutdown().await;
    }

    /// The error of a sealed job can quote its payload: the log withholds it, as
    /// the database queue's does.
    #[cfg(all(feature = "_aead", feature = "runtime"))]
    #[tokio::test]
    async fn a_sealed_jobs_error_is_withheld_from_the_log() {
        #[derive(Serialize, Deserialize)]
        struct Reset;
        impl Job for Reset {
            const NAME: &'static str = "test:sealed_log";
            const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
            const MAX_ATTEMPTS: u32 = 2;
            fn retry_backoff(_: u32) -> Duration {
                Duration::ZERO
            }
            async fn run(&self) -> Result<(), JobError> {
                Err(JobError::Retryable("no mailbox alice@x.test".into()))
            }
        }
        let buf = crate::testkit::CaptureWriter::default();
        let log = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();
        let _log = tracing::subscriber::set_default(log);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<Reset>().await;
        q.start().await;
        q.dispatch(&Reset).await.unwrap();
        for _ in 0..200 {
            if buf.contents().contains("job dead-lettered") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let log = buf.contents();
        assert!(log.contains("job dead-lettered"), "{log}");
        assert!(log.contains("job failed; retrying"), "{log}");
        assert!(
            log.contains("withheld: ") && !log.contains("alice"),
            "{log}"
        );
        q.shutdown().await;
    }

    /// `MAX_ATTEMPTS = 0` runs once, then dead-letters its error.
    #[tokio::test]
    async fn zero_max_attempts_runs_once() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Serialize, Deserialize)]
        struct NoAttempts;
        impl Job for NoAttempts {
            const NAME: &'static str = "test:no_attempts";
            const MAX_ATTEMPTS: u32 = 0;
            async fn run(&self) -> Result<(), JobError> {
                RUNS.fetch_add(1, Ordering::SeqCst);
                Err(JobError::Retryable("again".into()))
            }
        }
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<NoAttempts>().await;
        let captured: Arc<std::sync::Mutex<Vec<JobDeadLetter>>> = Arc::default();
        let cap = captured.clone();
        q.on_dead_letter(move |dl| {
            cap.lock().unwrap().push(dl);
            async {}
        })
        .await;
        q.start().await;
        q.dispatch(&NoAttempts).await.unwrap();
        wait_until("the dead letter", || !captured.lock().unwrap().is_empty()).await;
        q.shutdown().await;
        assert_eq!(RUNS.load(Ordering::SeqCst), 1);
        let dl = captured.lock().unwrap();
        assert_eq!((dl[0].attempts, dl[0].error.as_str()), (1, "again"));
    }

    /// The dead-letter callback runs as the job's enqueuer.
    #[tokio::test]
    async fn dead_letter_callback_sees_the_enqueuer() {
        use crate::orm::audit::{current_source, with_source, AuditSource};
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<AlwaysFail>().await;
        let seen: Arc<Mutex<Option<String>>> = Arc::default();
        let s = seen.clone();
        q.on_dead_letter(move |_dl| {
            let s = s.clone();
            async move {
                *s.lock().await = Some(current_source().as_token());
            }
        })
        .await;
        q.start().await;
        with_source(AuditSource::User { id: "5".into() }, async {
            q.dispatch(&AlwaysFail { fatal: true }).await.unwrap();
        })
        .await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while seen.lock().await.is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        q.shutdown().await;
        assert_eq!(seen.lock().await.as_deref(), Some("user:5"));
    }

    #[tokio::test]
    async fn retryable_succeeds_eventually() {
        ATTEMPTS.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<EventuallyOk>().await;
        q.start().await;
        let marker = 12345;
        q.dispatch(&EventuallyOk {
            fail_n: 2,
            success_marker_id: marker,
        })
        .await
        .unwrap();
        // Backoff is ~1s then ~2s; 7s leaves plenty of room.
        tokio::time::sleep(Duration::from_millis(7000)).await;
        let succ = SUCCESSES.lock().unwrap();
        assert!(succ.contains(&marker), "expected marker, got {succ:?}");
        drop(succ);
        q.shutdown().await;
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct Panics;

    impl Job for Panics {
        const NAME: &'static str = "test:panics";
        const MAX_ATTEMPTS: u32 = 1;
        async fn run(&self) -> Result<(), JobError> {
            panic!("boom");
        }
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct AfterPanic;

    static AFTER_PANIC: AtomicUsize = AtomicUsize::new(0);

    impl Job for AfterPanic {
        const NAME: &'static str = "test:after_panic";
        async fn run(&self) -> Result<(), JobError> {
            AFTER_PANIC.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// The one worker survives a panic, and the panic is a failed run.
    #[tokio::test]
    async fn a_panicking_job_keeps_the_worker() {
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<Panics>().await;
        q.register::<AfterPanic>().await;
        let dead: Arc<Mutex<Vec<JobDeadLetter>>> = Arc::default();
        let d = dead.clone();
        q.on_dead_letter(move |dl| {
            let d = d.clone();
            async move { d.lock().await.push(dl) }
        })
        .await;
        q.start().await;
        q.dispatch(&Panics).await.unwrap();
        q.dispatch(&AfterPanic).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(AFTER_PANIC.load(Ordering::SeqCst), 1, "worker still runs");
        let dead = dead.lock().await;
        assert!(dead[0].error.contains("job panicked: boom"), "{dead:?}");
        assert_eq!(q.pending_count().await, 0);
        q.shutdown().await;
    }

    /// Nothing would run a job type with no handler, so dispatch refuses it.
    #[tokio::test]
    async fn an_unregistered_job_is_refused_at_dispatch() {
        #[derive(Serialize, Deserialize)]
        struct UnregisteredJob;

        impl Job for UnregisteredJob {
            const NAME: &'static str = "test:unregistered";
            async fn run(&self) -> Result<(), JobError> {
                Ok(())
            }
        }

        let q = InMemoryJobQueue::with_workers(1);
        q.start().await;
        let err = q.dispatch(&UnregisteredJob).await.unwrap_err();
        assert!(
            matches!(&err, JobError::Queue(m) if m.contains("test:unregistered")),
            "{err:?}"
        );
        assert_eq!(q.pending_count().await, 0);
        q.register::<UnregisteredJob>().await;
        q.dispatch(&UnregisteredJob).await.expect("registered now");
        q.shutdown().await;
    }

    #[tokio::test]
    async fn pending_count_tracks_in_flight() {
        let q = InMemoryJobQueue::with_workers(0); // no workers — jobs queue but don't run
        q.register::<Increment>().await;
        for _ in 0..3 {
            q.dispatch(&Increment).await.unwrap();
        }
        assert_eq!(q.pending_count().await, 3);
    }

    /// Sleeps `ms` on its first run, then counts a finish in `DRAINED`.
    #[derive(Serialize, Deserialize, Debug)]
    struct SlowOnce {
        ms: u64,
    }

    static DRAIN_RUNS: AtomicUsize = AtomicUsize::new(0);
    static DRAINED: AtomicUsize = AtomicUsize::new(0);

    impl Job for SlowOnce {
        const NAME: &'static str = "test:slow_once";
        async fn run(&self) -> Result<(), JobError> {
            if DRAIN_RUNS.fetch_add(1, Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(self.ms)).await;
            }
            DRAINED.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Fails retryably on its first run, then succeeds.
    #[derive(Serialize, Deserialize, Debug)]
    struct RetryOnce;

    static RETRY_RUNS: AtomicUsize = AtomicUsize::new(0);

    impl Job for RetryOnce {
        const NAME: &'static str = "test:retry_once";
        async fn run(&self) -> Result<(), JobError> {
            if RETRY_RUNS.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(JobError::Retryable("once".into()));
            }
            Ok(())
        }
    }

    async fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // The tests below share the statics above.
    static LIFECYCLE: Mutex<()> = Mutex::const_new(());

    /// Shutdown lets a running job finish instead of aborting it.
    #[tokio::test]
    async fn shutdown_drains_a_running_job() {
        let _g = LIFECYCLE.lock().await;
        DRAIN_RUNS.store(0, Ordering::SeqCst);
        DRAINED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<SlowOnce>().await;
        q.start().await;
        q.dispatch(&SlowOnce { ms: 300 }).await.unwrap();
        wait_until("the run to start", || {
            DRAIN_RUNS.load(Ordering::SeqCst) == 1
        })
        .await;
        q.shutdown().await;
        assert_eq!(DRAINED.load(Ordering::SeqCst), 1, "the job finished");
        assert_eq!(q.pending_count().await, 0);
    }

    /// A job past the grace period is aborted and re-queued.
    #[tokio::test]
    async fn a_job_past_the_grace_is_requeued() {
        let _g = LIFECYCLE.lock().await;
        DRAIN_RUNS.store(0, Ordering::SeqCst);
        DRAINED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1).shutdown_grace(Duration::from_millis(50));
        q.register::<SlowOnce>().await;
        q.start().await;
        q.dispatch(&SlowOnce { ms: 30_000 }).await.unwrap();
        wait_until("the run to start", || {
            DRAIN_RUNS.load(Ordering::SeqCst) == 1
        })
        .await;
        q.shutdown().await;
        assert_eq!(q.pending_count().await, 1, "aborted, not lost");
        q.start().await;
        wait_until("the rerun", || DRAINED.load(Ordering::SeqCst) == 1).await;
        wait_until("the count to settle", || {
            q.sink.pending.load(Ordering::SeqCst) == 0
        })
        .await;
        q.shutdown().await;
    }

    /// A retry parked in backoff survives shutdown and runs on restart.
    #[tokio::test]
    async fn a_parked_retry_survives_shutdown() {
        let _g = LIFECYCLE.lock().await;
        RETRY_RUNS.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<RetryOnce>().await;
        q.start().await;
        q.dispatch(&RetryOnce).await.unwrap();
        wait_until("the failed run", || RETRY_RUNS.load(Ordering::SeqCst) == 1).await;
        q.shutdown().await;
        assert_eq!(q.pending_count().await, 1, "the retry is still queued");
        q.start().await;
        wait_until("the retry", || RETRY_RUNS.load(Ordering::SeqCst) == 2).await;
        wait_until("the count to reach 0", || {
            q.sink.pending.load(Ordering::SeqCst) == 0
        })
        .await;
        q.shutdown().await;
    }

    /// `start` after `shutdown` runs jobs again.
    #[tokio::test]
    async fn start_after_shutdown_runs_jobs() {
        let _g = LIFECYCLE.lock().await;
        DRAIN_RUNS.store(1, Ordering::SeqCst); // skip the slow first run
        DRAINED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<SlowOnce>().await;
        q.start().await;
        q.shutdown().await;
        q.start().await;
        q.dispatch(&SlowOnce { ms: 0 }).await.unwrap();
        wait_until("the job after a restart", || {
            DRAINED.load(Ordering::SeqCst) == 1
        })
        .await;
        q.shutdown().await;
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct Marker;

    static MARKED: AtomicUsize = AtomicUsize::new(0);

    impl Job for Marker {
        const NAME: &'static str = "test:marker";
        async fn run(&self) -> Result<(), JobError> {
            MARKED.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A one-run job that hangs; counts its runs.
    #[derive(Serialize, Deserialize, Debug)]
    struct HangOnce;

    static HANG_RUNS: AtomicUsize = AtomicUsize::new(0);

    impl Job for HangOnce {
        const NAME: &'static str = "test:hang_once";
        const MAX_ATTEMPTS: u32 = 1;
        async fn run(&self) -> Result<(), JobError> {
            HANG_RUNS.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
    }

    /// A job dispatched while shutdown drains stays queued for the next start.
    #[tokio::test]
    async fn dispatch_during_drain_stays_queued() {
        let _g = LIFECYCLE.lock().await;
        DRAIN_RUNS.store(0, Ordering::SeqCst);
        MARKED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<SlowOnce>().await;
        q.register::<Marker>().await;
        q.start().await;
        q.dispatch(&SlowOnce { ms: 300 }).await.unwrap();
        wait_until("the run to start", || {
            DRAIN_RUNS.load(Ordering::SeqCst) == 1
        })
        .await;
        tokio::join!(q.shutdown(), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            q.dispatch(&Marker).await.unwrap();
        });
        assert_eq!(MARKED.load(Ordering::SeqCst), 0, "not run while stopping");
        assert_eq!(q.pending_count().await, 1);
        q.start().await;
        wait_until("the queued job", || MARKED.load(Ordering::SeqCst) == 1).await;
        q.shutdown().await;
    }

    /// A parked retry keeps its backoff across a restart.
    #[tokio::test]
    async fn a_parked_retry_keeps_its_backoff_across_restart() {
        let _g = LIFECYCLE.lock().await;
        RETRY_RUNS.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<RetryOnce>().await;
        q.start().await;
        q.dispatch(&RetryOnce).await.unwrap();
        wait_until("the failed run", || RETRY_RUNS.load(Ordering::SeqCst) == 1).await;
        q.shutdown().await;
        q.start().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            RETRY_RUNS.load(Ordering::SeqCst),
            1,
            "the 1s backoff still holds"
        );
        wait_until("the retry", || RETRY_RUNS.load(Ordering::SeqCst) == 2).await;
        q.shutdown().await;
    }

    /// An aborted run spends its attempt, as on the DB queue.
    #[tokio::test]
    async fn an_aborted_run_spends_its_attempt() {
        let _g = LIFECYCLE.lock().await;
        HANG_RUNS.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1).shutdown_grace(Duration::from_millis(50));
        q.register::<HangOnce>().await;
        let dead: Arc<Mutex<Vec<JobDeadLetter>>> = Arc::default();
        let d = dead.clone();
        q.on_dead_letter(move |dl| {
            let d = d.clone();
            async move { d.lock().await.push(dl) }
        })
        .await;
        q.start().await;
        q.dispatch(&HangOnce).await.unwrap();
        wait_until("the run to start", || HANG_RUNS.load(Ordering::SeqCst) == 1).await;
        q.shutdown().await;
        q.start().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while dead.lock().await.is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "no dead letter");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(HANG_RUNS.load(Ordering::SeqCst), 1, "not run again");
        assert_eq!(q.pending_count().await, 0);
        q.shutdown().await;
    }

    /// A first run's context, for calling a handler directly.
    fn first_run() -> JobCtx {
        let origin = Origin::Memory(InMemoryJobQueue::with_workers(0).sink);
        JobCtx::new(JobId("t".into()), 1, Running::<usize>::new().1, origin)
    }

    /// A run on the in-memory queue has no pool, and its follow-up goes to
    /// the same queue, which refuses a job type it has no handler for.
    #[tokio::test]
    async fn a_follow_up_runs_on_the_same_memory_queue() {
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<AfterPanic>().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        q.register_with(move |_: CtxProbe, ctx: JobCtx| {
            let tx = tx.clone();
            async move {
                #[cfg(feature = "jobs-postgres")]
                assert!(ctx.pool().is_none());
                let refused = ctx.enqueue(&Panics, Dispatch::now()).await;
                let later = Dispatch::after(Duration::from_secs(3600));
                let queued = ctx.enqueue(&AfterPanic, later).await;
                tx.send((refused, queued)).unwrap();
                Ok(())
            }
        })
        .await;
        q.start().await;
        q.dispatch(&CtxProbe { token: 0 }).await.unwrap();
        let (refused, queued) = rx.recv().await.unwrap();
        assert!(refused.unwrap_err().to_string().contains(Panics::NAME));
        assert!(q.cancel(queued.unwrap().id()).await.unwrap(), "not on it");
        q.shutdown().await;
    }

    /// A name is noted, so logged, once; a handler registered later takes
    /// it out again.
    #[cfg(feature = "jobs-postgres")]
    #[test]
    fn an_unhandled_name_is_noted_once_until_registered() {
        let mut reg = HandlerRegistry::default();
        let unhandled = reg.unhandled.clone();
        assert!(unhandled.skip().is_none(), "the usual pickup skips nothing");
        assert!(reg.lookup_or_skip(AfterPanic::NAME).is_none());
        assert!(reg.lookup_or_skip("other").is_none());
        assert!(!unhandled.note(AfterPanic::NAME), "noted already");
        assert_eq!(*unhandled.skip().unwrap(), [AfterPanic::NAME, "other"]);
        reg.register::<AfterPanic>();
        assert!(reg.lookup_or_skip(AfterPanic::NAME).is_some());
        assert_eq!(*unhandled.skip().unwrap(), ["other"]);
        unhandled.forget("other");
        assert!(unhandled.skip().is_none());
    }

    /// Every run's `(id, attempt)` per probe token.
    static CTX_SEEN: std::sync::Mutex<Vec<(u64, String, u32)>> = std::sync::Mutex::new(Vec::new());

    /// Records its context; fails its first run.
    #[derive(Serialize, Deserialize)]
    struct CtxProbe {
        token: u64,
    }

    impl Job for CtxProbe {
        const NAME: &'static str = "test:ctx_probe";
        fn retry_backoff(_: u32) -> Duration {
            Duration::from_millis(5)
        }
        async fn run(&self) -> Result<(), JobError> {
            Err(JobError::Fatal("the queue calls run_with".into()))
        }
        async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
            let id = ctx.id().as_str().to_owned();
            CTX_SEEN
                .lock()
                .unwrap()
                .push((self.token, id, ctx.attempt()));
            if ctx.attempt() == 1 {
                return Err(JobError::Retryable("once more".into()));
            }
            Ok(())
        }
    }

    fn ctx_seen(token: u64) -> Vec<(String, u32)> {
        let seen = CTX_SEEN.lock().unwrap();
        seen.iter()
            .filter(|(t, ..)| *t == token)
            .map(|(_, id, n)| (id.clone(), *n))
            .collect()
    }

    /// A retry sees the first run's id and the next attempt number.
    #[tokio::test]
    async fn a_retry_keeps_the_job_id_and_counts_the_attempt() {
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<CtxProbe>().await;
        q.start().await;
        q.dispatch(&CtxProbe { token: 1 }).await.unwrap();
        q.dispatch(&CtxProbe { token: 2 }).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while ctx_seen(1).len() < 2 || ctx_seen(2).len() < 2 {
            assert!(tokio::time::Instant::now() < deadline, "no retry");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        q.shutdown().await;
        let (one, two) = (ctx_seen(1), ctx_seen(2));
        assert_eq!(one[0].0, one[1].0, "same id on the retry");
        assert_eq!((one[0].1, one[1].1), (1, 2));
        assert_ne!(one[0].0, two[0].0, "each job has its own id");
    }

    /// The key carries the caller's scope, so two tenants' tables, whose
    /// first rows share an id, give different keys.
    #[test]
    fn the_idempotency_key_is_scoped() {
        let ctx = first_run();
        assert_eq!(ctx.idempotency_key("acme"), "acme:t");
        assert_ne!(ctx.idempotency_key("acme"), ctx.idempotency_key("globex"));
    }

    /// A row id alone repeats once a table is recreated; its enqueue time does not.
    #[cfg(feature = "jobs-postgres")]
    #[test]
    fn a_row_id_is_told_apart_by_its_enqueue_time() {
        let at = chrono::DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap();
        let later = at + chrono::Duration::microseconds(1);
        assert_eq!(JobId::of_row(1, Some(at)).as_str(), "1-1700000000123456");
        assert_ne!(JobId::of_row(1, Some(at)), JobId::of_row(1, Some(later)));
        assert_eq!(JobId::of_row(1, None).as_str(), "1");
    }

    static STOP_SEEN: AtomicUsize = AtomicUsize::new(0);

    /// Waits for the queue to stop, then finishes.
    #[derive(Serialize, Deserialize)]
    struct UntilStop;

    impl Job for UntilStop {
        const NAME: &'static str = "test:until_stop";
        async fn run(&self) -> Result<(), JobError> {
            Err(JobError::Fatal("the queue calls run_with".into()))
        }
        async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
            STOP_SEEN.fetch_add(1, Ordering::SeqCst);
            ctx.stopping().await;
            assert!(ctx.is_stopping());
            STOP_SEEN.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// `shutdown` reaches a running job, which then finishes within the grace.
    #[tokio::test]
    async fn shutdown_fires_a_running_jobs_stop_signal() {
        let q = InMemoryJobQueue::with_workers(1).shutdown_grace(Duration::from_secs(10));
        q.register::<UntilStop>().await;
        q.start().await;
        q.dispatch(&UntilStop).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while STOP_SEEN.load(Ordering::SeqCst) == 0 {
            assert!(tokio::time::Instant::now() < deadline, "never ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let began = std::time::Instant::now();
        q.shutdown().await;
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "waited out the grace"
        );
        assert_eq!(
            STOP_SEEN.load(Ordering::SeqCst),
            2,
            "finished on the signal"
        );
        assert_eq!(q.pending_count().await, 0, "done, not re-queued");
    }

    static RUN_ONLY: AtomicUsize = AtomicUsize::new(0);

    /// A job written before `run_with`.
    #[derive(Serialize, Deserialize)]
    struct RunOnly;

    impl Job for RunOnly {
        const NAME: &'static str = "test:run_only";
        async fn run(&self) -> Result<(), JobError> {
            RUN_ONLY.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// The default `run_with` runs a job that implements only `run`.
    #[tokio::test]
    async fn a_job_with_only_run_still_runs() {
        RunOnly.run_with(&first_run()).await.unwrap();
        assert_eq!(RUN_ONLY.load(Ordering::SeqCst), 1);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<RunOnly>().await;
        q.start().await;
        q.dispatch(&RunOnly).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while RUN_ONLY.load(Ordering::SeqCst) < 2 {
            assert!(tokio::time::Instant::now() < deadline, "never ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        q.shutdown().await;
    }

    /// A delayed job waits for its time, then runs.
    #[tokio::test]
    async fn a_delayed_job_waits_for_its_time() {
        let _g = LIFECYCLE.lock().await;
        MARKED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<Marker>().await;
        q.start().await;
        let queued = q
            .enqueue(&Marker, Dispatch::after(Duration::from_millis(400)))
            .await
            .unwrap();
        assert!(matches!(queued, Enqueued::Queued(_)));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(MARKED.load(Ordering::SeqCst), 0, "ran before its time");
        wait_until("the delayed run", || MARKED.load(Ordering::SeqCst) == 1).await;
        q.shutdown().await;
    }

    /// A cancelled job never runs and leaves the pending count.
    #[tokio::test]
    async fn a_cancelled_job_never_runs() {
        let _g = LIFECYCLE.lock().await;
        MARKED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<Marker>().await;
        q.start().await;
        let when = chrono::Utc::now() + chrono::Duration::milliseconds(200);
        let id = q.dispatch_at(&Marker, when).await.unwrap();
        let stored: JobId = id.to_string().parse().unwrap();
        assert!(q.cancel(&stored).await.unwrap());
        assert!(!q.cancel(&id).await.unwrap(), "cancelled twice");
        assert_eq!(q.pending_count().await, 0);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(MARKED.load(Ordering::SeqCst), 0, "a cancelled job ran");
        q.shutdown().await;
    }

    /// A running job is not cancelled.
    #[tokio::test]
    async fn a_running_job_is_not_cancelled() {
        let _g = LIFECYCLE.lock().await;
        DRAIN_RUNS.store(0, Ordering::SeqCst);
        DRAINED.store(0, Ordering::SeqCst);
        let q = InMemoryJobQueue::with_workers(1);
        q.register::<SlowOnce>().await;
        q.start().await;
        let id = q
            .enqueue(&SlowOnce { ms: 300 }, Dispatch::now())
            .await
            .unwrap();
        wait_until("the run to start", || {
            DRAIN_RUNS.load(Ordering::SeqCst) == 1
        })
        .await;
        assert!(!q.cancel(id.id()).await.unwrap());
        wait_until("the run to finish", || DRAINED.load(Ordering::SeqCst) == 1).await;
        q.shutdown().await;
    }

    /// A unique key holds while its job is queued, per job type; a
    /// cancel frees it.
    #[tokio::test]
    async fn a_unique_key_holds_while_queued() {
        let q = InMemoryJobQueue::with_workers(0);
        q.register::<Increment>().await;
        q.register::<Marker>().await;
        let key = UniqueKey::new("k").unwrap();
        let first = q
            .enqueue(&Increment, Dispatch::now().unique(key.clone()))
            .await
            .unwrap();
        let again = q
            .enqueue(&Increment, Dispatch::now().unique(key.clone()))
            .await
            .unwrap();
        assert_eq!(again, Enqueued::Duplicate(first.id().clone()));
        let other = q
            .enqueue(&Marker, Dispatch::now().unique(key.clone()))
            .await
            .unwrap();
        assert!(!other.is_duplicate(), "another job type shares the key");
        assert_eq!(q.pending_count().await, 2);
        assert!(q.cancel(first.id()).await.unwrap());
        let freed = q
            .enqueue(&Increment, Dispatch::now().unique(key))
            .await
            .unwrap();
        assert!(matches!(&freed, Enqueued::Queued(id) if id != first.id()));
    }

    #[test]
    fn a_unique_key_has_bounds() {
        assert!(UniqueKey::new("").is_err());
        assert!(UniqueKey::new("é".repeat(UniqueKey::MAX_CHARS)).is_ok());
        assert!(UniqueKey::new("a".repeat(UniqueKey::MAX_CHARS + 1)).is_err());
    }

    /// A row id parses back from its text; another queue's id does not.
    #[cfg(feature = "jobs-postgres")]
    #[test]
    fn a_row_id_parses_back() {
        let at = chrono::DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap();
        let id: JobId = JobId::of_row(7, Some(at)).to_string().parse().unwrap();
        assert_eq!(id.row_key(), Some((7, Some(at))));
        assert_eq!(JobId::of_row(7, None).row_key(), Some((7, None)));
        let uuid: JobId = uuid::Uuid::new_v4().to_string().parse().unwrap();
        assert_eq!(uuid.row_key(), None);
    }

    /// `inmemory_from_settings` uses `concurrency` when it is set.
    #[cfg(feature = "config")]
    #[test]
    fn inmemory_from_settings_uses_configured_concurrency() {
        let mut s = crate::config::JobsSettings::default();
        s.concurrency = Some(8);
        let q = inmemory_from_settings(&s);
        assert_eq!(q.worker_count, 8);
    }

    #[cfg(feature = "config")]
    #[test]
    fn inmemory_from_settings_starts_at_least_one_worker() {
        let mut s = crate::config::JobsSettings::default();
        s.concurrency = Some(0);
        assert_eq!(inmemory_from_settings(&s).worker_count, 1);
    }

    #[cfg(feature = "config")]
    #[test]
    fn inmemory_from_settings_defaults_to_four_workers() {
        let s = crate::config::JobsSettings::default();
        let q = inmemory_from_settings(&s);
        assert_eq!(q.worker_count, 4);
    }
    /// The in-memory queue runs at most a limit's `max` with one key at once.
    #[tokio::test]
    async fn in_memory_queue_honours_a_key_limit() {
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        static DONE: AtomicUsize = AtomicUsize::new(0);
        #[derive(Serialize, Deserialize)]
        struct Busy;
        impl Job for Busy {
            const NAME: &'static str = "test:busy_limited";
            async fn run(&self) -> Result<(), JobError> {
                let now = NOW.fetch_add(1, Ordering::SeqCst) + 1;
                MOST.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                NOW.fetch_sub(1, Ordering::SeqCst);
                DONE.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let q = InMemoryJobQueue::with_workers(4);
        q.register::<Busy>().await;
        q.start().await;
        let limit = JobLimit::new("k", std::num::NonZeroU32::new(2).unwrap()).unwrap();
        for _ in 0..6 {
            q.enqueue(&Busy, Dispatch::now().limit(limit.clone()))
                .await
                .unwrap();
        }
        let started = std::time::Instant::now();
        while DONE.load(Ordering::SeqCst) < 6 && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        q.shutdown().await;
        assert_eq!(DONE.load(Ordering::SeqCst), 6);
        assert_eq!(MOST.load(Ordering::SeqCst), 2);
    }

    /// A job waiting on a full limit starts the moment the seat frees, and
    /// waiters start in the order they came.
    #[tokio::test(start_paused = true)]
    async fn in_memory_waiter_starts_when_the_seat_frees() {
        static LOG: std::sync::Mutex<Vec<(u32, tokio::time::Instant, bool)>> =
            std::sync::Mutex::new(Vec::new());
        #[derive(Serialize, Deserialize)]
        struct Seat(u32);
        impl Job for Seat {
            const NAME: &'static str = "test:seat";
            async fn run(&self) -> Result<(), JobError> {
                LOG.lock()
                    .unwrap()
                    .push((self.0, tokio::time::Instant::now(), true));
                tokio::time::sleep(Duration::from_millis(1001)).await;
                LOG.lock()
                    .unwrap()
                    .push((self.0, tokio::time::Instant::now(), false));
                Ok(())
            }
        }
        let q = InMemoryJobQueue::with_workers(4);
        q.register::<Seat>().await;
        q.start().await;
        let limit = JobLimit::new("seat", std::num::NonZeroU32::MIN).unwrap();
        for n in 0..4 {
            q.enqueue(&Seat(n), Dispatch::now().limit(limit.clone()))
                .await
                .unwrap();
        }
        while q.pending_count().await > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        q.shutdown().await;
        let log = LOG.lock().unwrap().clone();
        let order: Vec<u32> = log.iter().filter(|e| e.2).map(|e| e.0).collect();
        assert_eq!(order, vec![0, 1, 2, 3], "{log:?}");
        for pair in log.windows(2).filter(|w| !w[0].2 && w[1].2) {
            assert_eq!(pair[0].1, pair[1].1, "a waiter started late: {log:?}");
        }
    }

    /// A waiter cancelled before its seat frees does not take the seat's
    /// wake with it: the next waiter still starts.
    #[tokio::test(start_paused = true)]
    async fn in_memory_cancelled_waiter_passes_the_seat_on() {
        static RAN: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        #[derive(Serialize, Deserialize)]
        struct Turn(u32);
        impl Job for Turn {
            const NAME: &'static str = "test:turn";
            async fn run(&self) -> Result<(), JobError> {
                RAN.lock().unwrap().push(self.0);
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(())
            }
        }
        let q = InMemoryJobQueue::with_workers(4);
        q.register::<Turn>().await;
        q.start().await;
        let limit = JobLimit::new("turn", std::num::NonZeroU32::MIN).unwrap();
        let mut ids = Vec::new();
        for n in 0..3 {
            let opts = Dispatch::now().limit(limit.clone());
            ids.push(q.enqueue(&Turn(n), opts).await.unwrap().into_id());
        }
        // 0 runs, 1 and 2 wait for its seat.
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(q.cancel(&ids[1]).await.unwrap());
        let started = tokio::time::Instant::now();
        while q.pending_count().await > 0 && started.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        q.shutdown().await;
        assert_eq!(*RAN.lock().unwrap(), vec![0, 2]);
    }

    #[test]
    fn queue_names_are_one_plain_word() {
        assert!(QueueName::new("emails").is_ok());
        assert!(QueueName::new("a.b:c-d_1").is_ok());
        for bad in ["", "Emails", "a b", "é", &"x".repeat(65)] {
            assert!(
                matches!(
                    QueueName::new(bad),
                    Err(JobError::Invalid {
                        what: "queue name",
                        ..
                    })
                ),
                "{bad:?}"
            );
        }
        let max = JobLimit::MAX + 1;
        assert!(matches!(
            JobLimit::new("k", std::num::NonZeroU32::new(max).unwrap()),
            Err(JobError::Invalid {
                what: "job limit",
                ..
            })
        ));
        assert!(matches!(
            JobLimit::new(" k", std::num::NonZeroU32::MIN),
            Err(JobError::Invalid {
                what: "limit key",
                ..
            })
        ));
    }
}
