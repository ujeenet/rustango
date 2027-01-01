//! The app's job queue and mailer from `Cli::jobs` and `Cli::mailer`:
//! started on the serving pool once it is migrated, handed to handlers
//! as extensions, stopped after the drain.

#[cfg(feature = "jobs")]
use crate::jobs::JobsInit;
#[cfg(all(feature = "jobs", feature = "scheduler"))]
use crate::scheduler::Scheduler;
use std::future::Future;
use std::pin::Pin;
#[cfg(feature = "jobs")]
use std::sync::Arc;

use axum::Router;

type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Layer = Box<dyn FnOnce(Router) -> Router + Send>;
type Stop = Box<dyn FnOnce() -> BoxFut<()> + Send>;

/// `Cli::jobs`' builder, erased over the queue type.
#[cfg(feature = "jobs")]
pub(crate) type BuildQueue =
    Box<dyn FnOnce(JobsInit) -> BoxFut<Result<StartedQueue, crate::jobs::JobsInitError>> + Send>;

/// `Cli::scheduler`'s builder; `run-workers` and `runserver` start what it returns.
#[cfg(all(feature = "jobs", feature = "scheduler"))]
pub(crate) type BuildScheduler = Box<dyn FnOnce(&JobsInit) -> Scheduler + Send>;

/// A started queue: its `Extension<Arc<Q>>` and its `shutdown`.
#[cfg(feature = "jobs")]
pub(crate) struct StartedQueue {
    layer: Layer,
    stop: Stop,
}

/// Build `build`'s queue, start it, and keep one `Arc` for handlers and shutdown.
#[cfg(feature = "jobs")]
pub(crate) fn erase_queue<Q, F, Fut>(build: F) -> BuildQueue
where
    Q: crate::jobs::JobQueue + 'static,
    F: FnOnce(JobsInit) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Q, crate::jobs::JobsInitError>> + Send + 'static,
{
    Box::new(move |init| {
        Box::pin(async move {
            let queue = Arc::new(build(init).await?);
            queue.start().await;
            let handle = Arc::clone(&queue);
            Ok(StartedQueue {
                layer: Box::new(move |r: Router| r.layer(axum::Extension(handle))),
                stop: Box::new(move || Box::pin(async move { queue.shutdown().await })),
            })
        })
    })
}

/// What `Cli` starts on the serving pool once boot has migrated it.
pub(crate) struct AppServices {
    #[cfg(feature = "jobs")]
    pub(crate) queue: Option<BuildQueue>,
    #[cfg(all(feature = "jobs", feature = "scheduler"))]
    pub(crate) scheduler: Option<BuildScheduler>,
    #[cfg(feature = "email")]
    pub(crate) mailer: Option<crate::email::BoxedMailer>,
    #[cfg(feature = "config")]
    pub(crate) settings: Option<crate::config::Settings>,
    pub(crate) tier: crate::env::Tier,
}

impl AppServices {
    /// Whether a queue or scheduler is set: what `run-workers` runs.
    pub(crate) fn has_workers(&self) -> bool {
        #[cfg(feature = "jobs")]
        if self.queue.is_some() {
            return true;
        }
        #[cfg(all(feature = "jobs", feature = "scheduler"))]
        if self.scheduler.is_some() {
            return true;
        }
        false
    }

    /// Build and start the queue on `pool`; the returned services layer
    /// the app and stop it.
    pub(crate) async fn start(self, pool: crate::sql::Pool) -> Result<RunningServices, BoxError> {
        #[cfg(feature = "jobs")]
        let init = {
            let init = JobsInit::new(pool, self.tier);
            #[cfg(feature = "email")]
            let init = init.with_mailer(self.mailer.clone());
            #[cfg(feature = "config")]
            let init = init.with_settings(self.settings);
            init
        };
        // Built before the queue takes `init`, started after the queue is up.
        #[cfg(all(feature = "jobs", feature = "scheduler"))]
        let scheduler = self.scheduler.map(|build| build(&init));
        #[cfg(feature = "jobs")]
        let started = match self.queue {
            Some(build) => Some(build(init).await?),
            None => None,
        };
        #[cfg(not(feature = "jobs"))]
        let _ = (pool, self.tier);
        #[cfg(all(feature = "config", not(feature = "jobs")))]
        let _ = self.settings;
        #[allow(unused_mut)]
        let mut layers: Vec<Layer> = Vec::new();
        #[allow(unused_mut)]
        let mut stop = None;
        #[cfg(feature = "jobs")]
        if let Some(q) = started {
            layers.push(q.layer);
            stop = Some(q.stop);
        }
        #[cfg(all(feature = "jobs", feature = "scheduler"))]
        let scheduler = scheduler.map(Scheduler::start);
        #[cfg(feature = "email")]
        if let Some(m) = self.mailer {
            layers.push(Box::new(move |r: Router| r.layer(axum::Extension(m))));
        }
        Ok(RunningServices {
            layers,
            stop,
            #[cfg(all(feature = "jobs", feature = "scheduler"))]
            scheduler,
        })
    }
}

/// Started services: their extensions, then their stop after the drain.
pub(crate) struct RunningServices {
    layers: Vec<Layer>,
    stop: Option<Stop>,
    #[cfg(all(feature = "jobs", feature = "scheduler"))]
    scheduler: Option<crate::scheduler::Handle>,
}

impl RunningServices {
    /// Hand `app`'s handlers the queue and mailer.
    pub(crate) fn layer(&mut self, app: Router) -> Router {
        std::mem::take(&mut self.layers)
            .into_iter()
            .fold(app, |app, layer| layer(app))
    }

    /// Stop the scheduler, then the queue, if they run.
    pub(crate) async fn stop(self) {
        #[cfg(all(feature = "jobs", feature = "scheduler"))]
        if let Some(scheduler) = self.scheduler {
            tracing::info!(target: "rustango::shutdown", "stopping the scheduler");
            scheduler.shutdown().await;
        }
        if let Some(stop) = self.stop {
            tracing::info!(target: "rustango::shutdown", "stopping the job queue");
            stop().await;
        }
    }
}
