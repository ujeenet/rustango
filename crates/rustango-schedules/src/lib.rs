//! Interval and cron schedules for rustango jobs, kept in the database.
//!
//! Code says **what** may run, the stored rows say **when**. One waiting job
//! per database, the clock, starts what is due and queues its successor in
//! one transaction, so a period starts once however many servers run.
//!
//! ```no_run
//! use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry as _};
//! use rustango_schedules::{Schedule, Schedules};
//!
//! #[derive(serde::Serialize, serde::Deserialize)]
//! struct SendDigest { top: u32 }
//!
//! impl Job for SendDigest {
//!     const NAME: &'static str = "send_digest";
//!     async fn run(&self) -> Result<(), JobError> { Ok(()) }
//! }
//!
//! async fn queue(pool: rustango::sql::Pool) -> Result<DatabaseJobQueue, rustango_schedules::Error> {
//!     let queue = DatabaseJobQueue::new(pool);
//!     queue.register::<SendDigest>().await;
//!     Schedules::new()
//!         .task::<SendDigest>()
//!         .seed(
//!             "nightly-digest",
//!             Schedule::cron("0 3 * * *").zone("Europe/Berlin"),
//!             &SendDigest { top: 10 },
//!         )
//!         .install(&queue)
//!         .await?;
//!     Ok(queue)
//! }
//! ```
//!
//! With the `admin` feature the admin gets pages for them: what runs when, what
//! failed, and, by permission, add, change, switch, run now.
//!
//! The tables come with `manage schedules sync`, which writes the crate's
//! engine v2 migrations into the project. Commit them, then migrate.

mod clock;
mod command;
mod edit;
mod error;
mod home;
mod models;
#[cfg(feature = "admin")]
mod pages;
pub mod schedule;
mod task;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rustango::jobs::{DatabaseJobQueue, Job, JobCtx, JobError, JobRegistry};

pub use clock::Tick;
pub use command::{sync_migrations, MIGRATIONS};
pub use edit::Draft;
pub use error::Error;
pub use home::Home;
pub use models::{ClockRow, Kind, Outcome, ScheduleRow, ScheduleRun};
pub use schedule::{next_after, Schedule, ScheduleError, When};

use clock::Clock;
use edit::Seed;
use task::Task;

/// The jobs a schedule may start, and the schedules the code declares.
#[derive(Clone, Default)]
pub struct Schedules {
    declared: Arc<Declared>,
    /// When this process last deleted old runs, per tenant id.
    cleaned: Arc<Mutex<HashMap<Option<i64>, Instant>>>,
}

/// How long runs stay unless the app says otherwise.
const KEEP_RUNS: Duration = Duration::from_secs(90 * 86_400);

/// What the code declares, shared with the clock's handler.
#[derive(Clone, Default)]
pub(crate) struct Declared {
    tasks: BTreeMap<&'static str, Task>,
    pub(crate) seeds: Vec<Seed>,
    /// [`Schedules::keep_runs`]; `None` for the default.
    keep_runs: Option<Duration>,
    /// The first mistake in the declarations, told by `install`.
    mistake: Option<String>,
}

impl Declared {
    pub(crate) fn task(&self, name: &str) -> Option<&Task> {
        self.tasks.get(name)
    }

    /// Every seed runs: a listed task that reads its payload, at a time that comes.
    fn check(&self, now: DateTime<Utc>) -> Result<(), Error> {
        if let Some(why) = &self.mistake {
            return Err(Error::Setup(why.clone()));
        }
        for seed in &self.seeds {
            seed.draft.check(self, now)?;
        }
        Ok(())
    }
}

impl Schedules {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Let a schedule start job `T`. The app still registers `T` on its queue.
    ///
    /// A sealed job does not compile: its payload would be stored as plain text.
    #[must_use]
    pub fn task<T: Job>(mut self) -> Self {
        let declared = Arc::make_mut(&mut self.declared);
        declared.tasks.insert(T::NAME, Task::of::<T>());
        self
    }

    /// Declare a schedule under a fixed `key`. Its row follows the code until
    /// someone edits it; it can be switched off, not deleted.
    #[must_use]
    pub fn seed<T: Job>(mut self, key: impl Into<String>, schedule: Schedule, payload: &T) -> Self {
        let declared = Arc::make_mut(&mut self.declared);
        let key = key.into();
        match serde_json::to_string(payload) {
            Ok(_) if declared.seeds.iter().any(|s| s.draft.key == key) => {
                declared.mistake(format!("two seeds have the key `{key}`"));
            }
            Ok(json) => declared.seeds.push(Seed {
                draft: Draft::new(key, T::NAME, json, schedule),
                renamed_from: Vec::new(),
            }),
            Err(e) => declared.mistake(format!("the payload of seed `{key}`: {e}")),
        }
        self
    }

    /// The key the last seed had before: its row is kept under the new one.
    #[must_use]
    pub fn renamed_from(mut self, old: impl Into<String>) -> Self {
        let declared = Arc::make_mut(&mut self.declared);
        match declared.seeds.last_mut() {
            Some(seed) => seed.renamed_from.push(old.into()),
            None => declared.mistake("`renamed_from` comes after the seed it renames".to_owned()),
        }
        self
    }

    /// How long the record of each due time stays: when it was due, and what
    /// became of it. Default: 90 days. The clock deletes older ones.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// let schedules = rustango_schedules::Schedules::new()
    ///     .keep_runs(Duration::from_secs(30 * 86_400));
    /// ```
    #[must_use]
    pub fn keep_runs(mut self, age: Duration) -> Self {
        Arc::make_mut(&mut self.declared).keep_runs = Some(age);
        self
    }

    /// Run the schedules of an app's one database on `queue`: register the
    /// clock, write the seeds and start the clock if none waits. Call it in
    /// `Cli::jobs`, where the database is migrated.
    ///
    /// The in-memory queue has no database, so it does not fit here. Pass the
    /// queue itself, not a wrapper around it; the app may wrap it before or after.
    ///
    /// # Errors
    /// A seed that cannot run, or [`Error::Store`] when the tables are missing.
    pub async fn install(&self, queue: &DatabaseJobQueue) -> Result<(), Error> {
        let now = Utc::now();
        self.register(queue, now).await?;
        self.write_seeds(queue.pool(), None, now).await?;
        clock::queue_clock(queue.pool(), queue, clock::epoch(queue.pool()).await?, now).await?;
        #[cfg(feature = "admin")]
        pages::offer_app(self, Home::beside(queue).await?);
        Ok(())
    }

    /// [`Self::install`] for every tenant of `jobs`, also one created later:
    /// each gets its seeds and its clock once its tables are ready. Call it
    /// before `jobs` start. Nothing here writes the registry.
    ///
    /// # Errors
    /// A seed that cannot run.
    #[cfg(feature = "tenancy")]
    pub async fn install_tenant(&self, jobs: &rustango::jobs::TenantJobs) -> Result<(), Error> {
        self.register(jobs, Utc::now()).await?;
        #[cfg(feature = "admin")]
        pages::offer_tenants(self);
        let schedules = self.clone();
        jobs.on_tenant_ready(move |ready| {
            let schedules = schedules.clone();
            async move {
                schedules
                    .sync(&Home::of_ready(&ready), Utc::now())
                    .await
                    .map_err(|e| JobError::Retryable(e.to_string()))
            }
        });
        Ok(())
    }

    async fn register(&self, on: &impl JobRegistry, now: DateTime<Utc>) -> Result<(), Error> {
        self.declared.check(now)?;
        let schedules = self.clone();
        on.register_with(move |clock: Clock, ctx: JobCtx| {
            let schedules = schedules.clone();
            async move {
                let now = Utc::now().max(clock.due);
                let tick = async {
                    schedules
                        .clock(&Home::of_run(&ctx)?, clock.epoch, now)
                        .await
                };
                tick.await
                    .map(drop)
                    .map_err(|e| JobError::Retryable(e.to_string()))
            }
        })
        .await;
        Ok(())
    }

    /// Write the seeds and start the clock if none waits: what
    /// [`Self::install`] does for a database, at a time you pass.
    ///
    /// # Errors
    /// [`Error::Store`].
    pub async fn sync(&self, home: &Home, now: DateTime<Utc>) -> Result<(), Error> {
        self.write_seeds(home.pool(), home.tenant_id(), now).await?;
        self.repair(home, now).await
    }

    /// Queue a clock if none waits or runs, such as after its job was deleted.
    ///
    /// # Errors
    /// [`Error::Store`].
    pub async fn repair(&self, home: &Home, now: DateTime<Utc>) -> Result<(), Error> {
        let epoch = clock::epoch(home.pool()).await?;
        clock::queue_clock(home.pool(), home, epoch, now).await?;
        Ok(())
    }

    /// Run the clock that holds `epoch`, at `now`: start every due schedule
    /// and queue the next clock, or change nothing. Old runs are deleted
    /// after it, at most once an hour. The workers call it.
    ///
    /// # Errors
    /// [`Error::Store`]; the whole run is rolled back.
    pub async fn clock(&self, home: &Home, epoch: i64, now: DateTime<Utc>) -> Result<Tick, Error> {
        let tick = clock::tick(&self.declared, home, epoch, now).await?;
        if tick != Tick::Stale {
            self.clean_up(home, now).await;
        }
        Ok(tick)
    }

    /// Delete old runs when an hour has passed since the last time. A
    /// failure is logged: it never stops the clock.
    async fn clean_up(&self, home: &Home, now: DateTime<Utc>) {
        let cleaned = || self.cleaned.lock().unwrap_or_else(PoisonError::into_inner);
        let tenant = home.tenant_id();
        let recent = |at: &Instant| at.elapsed() < Duration::from_secs(3600);
        if cleaned().get(&tenant).is_some_and(recent) {
            return;
        }
        let keep = self.declared.keep_runs.unwrap_or(KEEP_RUNS);
        let age = chrono::Duration::from_std(keep).ok();
        let Some(cutoff) = age.and_then(|age| now.checked_sub_signed(age)) else {
            return;
        };
        match clock::delete_runs(home.pool(), cutoff).await {
            Ok(false) => {
                cleaned().insert(tenant, Instant::now());
            }
            // Old rows are left: the next clock goes on.
            Ok(true) => {}
            Err(e) => tracing::warn!(
                target: "rustango::schedules", error = %e, "deleting old schedule runs failed"
            ),
        }
    }
}

#[cfg(feature = "admin")]
impl Schedules {
    /// The jobs a schedule may start, by name.
    fn tasks(&self) -> Vec<&str> {
        self.declared.tasks.keys().copied().collect()
    }

    fn lists(&self, task: &str) -> bool {
        self.declared.task(task).is_some()
    }

    /// Whether the code has a seed with this key.
    fn declares(&self, key: &str) -> bool {
        self.declared.seeds.iter().any(|s| s.draft.key == key)
    }
}

impl Declared {
    fn mistake(&mut self, why: String) {
        self.mistake.get_or_insert(why);
    }
}
