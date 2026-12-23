//! The database a set of schedules lives in, with the queue its jobs go to.

use std::sync::Arc;

use rustango::jobs::{DatabaseJobQueue, Dispatch, Enqueued, Job, JobCtx, JobError, JobSink};
use rustango::sql::Pool;

use crate::Error;

/// One database and its job queue: an app's, or one tenant's. Jobs queued
/// through it in an `atomic` block on its pool commit with the block.
///
/// There is none for the in-memory queue: schedules need a database.
#[derive(Clone)]
pub struct Home {
    pool: Pool,
    tenant_id: Option<i64>,
    queue: Queue,
}

#[derive(Clone)]
enum Queue {
    Database(Arc<DatabaseJobQueue>),
    Run(JobCtx),
    #[cfg(feature = "tenancy")]
    Tenant(Arc<rustango::jobs::TenantQueue>),
    #[cfg(feature = "tenancy")]
    Ready(rustango::jobs::TenantReady),
}

impl Home {
    /// Where the job of `ctx` runs.
    ///
    /// # Errors
    /// [`Error::NoDatabase`] on the in-memory queue.
    pub fn of_run(ctx: &JobCtx) -> Result<Self, Error> {
        #[cfg(feature = "tenancy")]
        let tenant_id = ctx.tenant().map(|t| t.slug().org_id);
        #[cfg(not(feature = "tenancy"))]
        let tenant_id = None;
        Ok(Self {
            pool: ctx.pool().ok_or(Error::NoDatabase)?.clone(),
            tenant_id,
            queue: Queue::Run(ctx.clone()),
        })
    }

    /// The tenant a ready hook runs for.
    #[cfg(feature = "tenancy")]
    pub(crate) fn of_ready(ready: &rustango::jobs::TenantReady) -> Self {
        Self {
            pool: ready.pool().clone(),
            tenant_id: Some(ready.tenant().slug().org_id),
            queue: Queue::Ready(ready.clone()),
        }
    }

    /// The database.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The tenant's id in the registry; `None` for an app's one database.
    pub(crate) fn tenant_id(&self) -> Option<i64> {
        self.tenant_id
    }
}

#[cfg(feature = "admin")]
impl Home {
    /// Where `queue` puts its jobs, kept after the app gave `queue` away or
    /// wrapped it in a type of its own. It takes every job, as a server that
    /// only serves does, and the workers find one at their next poll.
    pub(crate) async fn beside(queue: &DatabaseJobQueue) -> Result<Self, crate::Error> {
        let mut own =
            DatabaseJobQueue::with_workers(queue.pool().clone(), 0).allow_unregistered_dispatch();
        if let Some(name) = crate::clock::queue_name(queue).await? {
            own = own.queue_name(name);
        }
        Ok(Arc::new(own).into())
    }
}

impl From<Arc<DatabaseJobQueue>> for Home {
    fn from(queue: Arc<DatabaseJobQueue>) -> Self {
        Self {
            pool: queue.pool().clone(),
            tenant_id: None,
            queue: Queue::Database(queue),
        }
    }
}

#[cfg(feature = "tenancy")]
impl From<rustango::jobs::TenantQueue> for Home {
    fn from(queue: rustango::jobs::TenantQueue) -> Self {
        Self {
            pool: queue.pool().clone(),
            tenant_id: queue.tenant().map(|t| t.org_id),
            queue: Queue::Tenant(Arc::new(queue)),
        }
    }
}

impl JobSink for Home {
    async fn dispatch<T: Job>(&self, payload: &T) -> Result<(), JobError> {
        self.enqueue(payload, Dispatch::now()).await.map(drop)
    }

    async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        match &self.queue {
            Queue::Database(q) => q.enqueue(payload, opts).await,
            Queue::Run(ctx) => ctx.enqueue(payload, opts).await,
            #[cfg(feature = "tenancy")]
            Queue::Tenant(q) => q.enqueue(payload, opts).await,
            #[cfg(feature = "tenancy")]
            Queue::Ready(r) => r.enqueue(payload, opts).await,
        }
    }
}
