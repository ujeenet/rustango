//! The jobs a schedule may start, by name.

use std::future::Future;
use std::pin::Pin;

use rustango::jobs::{Dispatch, Job, JobError, JobId, JobSink as _, PayloadCodec};
use rustango::sql::ExecError;

use crate::home::Home;

/// Why a task did not start. Only `Store` is worth a retry.
pub(crate) enum NotStarted {
    Payload(String),
    /// The queue has no handler for the job.
    Refused(String),
    Store(ExecError),
}

type Starting = Pin<Box<dyn Future<Output = Result<JobId, NotStarted>> + Send>>;

/// One job type, with its payload left as JSON.
#[derive(Clone, Copy)]
pub(crate) struct Task {
    check: fn(&str) -> Result<(), String>,
    start: fn(Home, String) -> Starting,
}

impl Task {
    pub(crate) fn of<T: Job>() -> Self {
        const {
            assert!(
                matches!(T::PAYLOAD, PayloadCodec::Plain),
                "a schedule keeps its payload as plain text, so a sealed job cannot be a task"
            );
        }
        Self {
            check: |json| decode::<T>(json).map(drop),
            start: |home, json| Box::pin(start::<T>(home, json)),
        }
    }

    /// Whether the job reads `payload`.
    pub(crate) fn check(&self, payload: &str) -> Result<(), String> {
        (self.check)(payload)
    }

    pub(crate) async fn start(&self, home: &Home, payload: &str) -> Result<JobId, NotStarted> {
        (self.start)(home.clone(), payload.to_owned()).await
    }
}

fn decode<T: Job>(json: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

async fn start<T: Job>(home: Home, json: String) -> Result<JobId, NotStarted> {
    let job: T = decode(&json).map_err(NotStarted::Payload)?;
    match home.enqueue(&job, Dispatch::now()).await {
        Ok(queued) => Ok(queued.into_id()),
        Err(JobError::Queue(why)) => Err(NotStarted::Refused(why)),
        Err(e) => Err(NotStarted::Store(crate::error::store(e))),
    }
}
