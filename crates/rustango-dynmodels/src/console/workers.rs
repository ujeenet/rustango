//! The queue that [`Console::jobs`] was given, for an app that hands its
//! admin the queue wrapped in a type this crate cannot name.

use std::any::Any;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use rustango::__dynmodels::{self as seam, Cell};
use rustango::core::{FieldSchema, FieldType, ModelSchema};
use rustango::jobs::{DatabaseJobQueue, Dispatch, JobError, JobRegistry, JobSink as _, UniqueKey};
use rustango::sql::Pool;

use super::uploads::ImportRows;
use crate::query::Unbound;

/// One queue for each database, by its [`Pool::scope_key`].
#[derive(Clone, Default)]
pub(super) struct Workers(Arc<Mutex<Vec<(u64, Arc<DatabaseJobQueue>)>>>);

impl Workers {
    /// Keep a way to `queue`. A tenant's queue is found by its request.
    pub(super) async fn keep(&self, queue: &impl JobRegistry) {
        let given: &dyn Any = queue;
        let Some(queue) = given.downcast_ref::<DatabaseJobQueue>() else {
            return;
        };
        match beside(queue).await {
            Ok(own) => {
                let database = queue.pool().scope_key();
                let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                all.retain(|(of, _)| *of != database);
                all.push((database, Arc::new(own)));
            }
            Err(e) => {
                tracing::warn!(target: "rustango::dynmodels", error = %e, "the admin needs the job queue as an `Extension`");
            }
        }
    }

    /// The one of the database `pool` leads to, never another one's.
    pub(super) fn on(&self, pool: &Pool) -> Option<Arc<DatabaseJobQueue>> {
        let database = pool.scope_key();
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let found = all.iter().find(|(of, _)| *of == database);
        found.map(|(_, queue)| Arc::clone(queue))
    }
}

/// Where `queue` puts its jobs: it runs none itself, and the workers find one
/// at their next poll.
async fn beside(queue: &DatabaseJobQueue) -> Result<DatabaseJobQueue, JobError> {
    let pool = queue.pool().clone();
    let own = DatabaseJobQueue::with_workers(pool, 0).allow_unregistered_dispatch();
    Ok(match name_of(queue).await? {
        Some(name) => own.queue_name(name),
        None => own,
    })
}

/// The name of `queue`, which only its rows tell: read off a job that is not
/// due and of no upload, so one left behind by a crash does nothing.
async fn name_of(queue: &DatabaseJobQueue) -> Result<Option<String>, JobError> {
    let due = chrono::Utc::now() + chrono::Duration::days(1);
    let nanos = due.timestamp_nanos_opt().unwrap_or_default();
    let key = format!("dyn:name:{}:{nanos}", std::process::id());
    let probe = Dispatch::at(due).unique(UniqueKey::new(key.clone())?);
    let sent = queue.enqueue(&ImportRows { upload: -1 }, probe).await?;
    let name = stored_name(&key, queue.pool()).await;
    queue.cancel(sent.id()).await?;
    name.map_err(|e| JobError::Queue(e.to_string()))
}

async fn stored_name(key: &str, pool: &Pool) -> Result<Option<String>, crate::DynModelError> {
    /// Rustango's own table of jobs, as little as is read here.
    static JOBS: LazyLock<ModelSchema> = LazyLock::new(|| {
        static FIELDS: LazyLock<[FieldSchema; 2]> = LazyLock::new(|| {
            ["queue_name", "unique_key"].map(|name| {
                let mut f = FieldSchema::new(name, name, FieldType::String);
                f.nullable = true;
                f
            })
        });
        let mut jobs = ModelSchema::new("Job", "rustango_jobs");
        jobs.fields = &*FIELDS;
        jobs
    });
    let find = seam::queryset::<Unbound>(&JOBS).filter("unique_key", key);
    let cells = [Cell::of(&JOBS.fields[0])];
    let pin = seam::TenantPin::of(pool);
    let run = pin.on(pool).expect("a pool's own pin");
    let rows = run.rows(&find.compile()?, &cells).await?;
    let name = rows.first().and_then(|r| r["queue_name"].as_str());
    Ok(name.map(str::to_owned))
}
