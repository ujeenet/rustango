//! The job queue of the database an admin works on.

use std::sync::Arc;

use rustango::jobs::{Dispatch, Job, JobSink as _};
use rustango::sql::{atomic, ExecError};

use super::*;

pub(super) enum Queue {
    One(Arc<rustango::jobs::DatabaseJobQueue>),
    #[cfg(feature = "tenancy")]
    Tenant(Box<rustango::jobs::TenantQueue>),
}

/// Why a job was not queued.
pub(super) enum Stuck {
    Database(DynModelError),
    Queue(String),
}

impl From<ExecError> for Stuck {
    fn from(e: ExecError) -> Self {
        Self::Database(e.into())
    }
}

impl Queue {
    /// The app's own queue comes first: it wakes a worker at once. Wrapped in
    /// another type it is not found, and what [`Console::jobs`] was given for
    /// the admin's database stands in.
    pub(super) fn of(page: &Page) -> Option<Self> {
        let known = &page.parts.extensions;
        #[cfg(feature = "tenancy")]
        if page.ctx.is_tenant_admin() {
            let queue = known.get::<rustango::jobs::TenantJobs>()?.on(&page.ctx);
            queue.tenant()?;
            return Some(Self::Tenant(Box::new(queue)));
        }
        let own = known.get::<Arc<rustango::jobs::DatabaseJobQueue>>();
        let queue = own.cloned();
        queue
            .or_else(|| page.console.workers.on(page.pool()))
            .map(Self::One)
    }

    async fn push(&self, job: &impl Job) -> Result<(), String> {
        let pushed = match self {
            Self::One(queue) => queue.enqueue(job, Dispatch::now()).await,
            #[cfg(feature = "tenancy")]
            Self::Tenant(queue) => queue.enqueue(job, Dispatch::now()).await,
        };
        pushed.map(drop).map_err(|e| e.to_string())
    }
}

impl Page {
    /// Queue `job` together with the note `first` writes; `false` from it
    /// means that no job is needed any more.
    pub(super) async fn queue<F, Fut>(
        &self,
        queue: Queue,
        job: impl Job,
        first: F,
    ) -> Result<(), Response>
    where
        F: FnOnce(Pool) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<bool, DynModelError>> + Send + 'static,
    {
        let pool = self.pool().clone();
        let queued = atomic(self.pool(), move |_tx| {
            Box::pin(async move {
                if first(pool).await.map_err(Stuck::Database)? {
                    queue.push(&job).await.map_err(Stuck::Queue)?;
                }
                Ok::<_, Stuck>(())
            })
        });
        queued.await.map_err(|e| match e {
            Stuck::Database(e) => self.refused(&e),
            Stuck::Queue(e) => {
                tracing::error!(target: "rustango::dynmodels", error = %e, "a job of the console");
                let why = "The work could not be queued. Is `Console::jobs` called for the queue \
                           of this app? The log has the reason.";
                alert(&self.ctx, StatusCode::SERVICE_UNAVAILABLE, why)
            }
        })
    }
}
