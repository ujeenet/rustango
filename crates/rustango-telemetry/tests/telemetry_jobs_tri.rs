//! After `init()`, on each backend: a job sent in a request obeys the block it
//! is sent in, its unique key, its time and a cancel, and has its link beside
//! the payload.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::Utc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use opentelemetry::trace::{
    FutureExt as _, SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState,
};
use opentelemetry::Context;
use rustango::jobs::{
    DatabaseJobQueue, Dispatch, Job, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
    UniqueKey,
};
use rustango::sql::sqlx::types::Json;
use rustango::sql::{atomic, raw_query_pool, ExecError, Pool};
use rustango::testkit::matrix::drop_table;
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};
use serde_json::Value;

type Queue = Arc<DatabaseJobQueue>;

static RAN: Mutex<Vec<i64>> = Mutex::new(Vec::new());

/// Refuses a key it does not know, so nothing of ours may be in its payload.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    n: i64,
}

impl Job for Note {
    const NAME: &'static str = "telemetry_test:note";
    async fn run(&self) -> Result<(), JobError> {
        RAN.lock().unwrap().push(self.n);
        Ok(())
    }
}

async fn setup(pool: &Pool) {
    static ON: OnceLock<rustango_telemetry::Telemetry> = OnceLock::new();
    ON.get_or_init(|| rustango_telemetry::init().unwrap());
    for table in ["rustango_jobs", "rustango_jobs_failed", "rustango_job_runs"] {
        drop_table(pool, table).await;
    }
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    RAN.lock().unwrap().clear();
}

async fn queue(pool: &Pool) -> Queue {
    let queue =
        DatabaseJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(25));
    queue.register::<Note>().await;
    Arc::new(queue)
}

const REQUEST: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

/// The span of a request, without an SDK.
fn request() -> Context {
    Context::new().with_remote_span_context(SpanContext::new(
        TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap(),
        SpanId::from_hex("00f067aa0ba902b7").unwrap(),
        TraceFlags::SAMPLED,
        true,
        TraceState::default(),
    ))
}

/// The `n` of each waiting job, in order. Each one has the link.
async fn waiting(pool: &Pool) -> Vec<i64> {
    let sql = "SELECT payload, context FROM rustango_jobs ORDER BY id";
    let rows: Vec<(Json<Value>, Json<Value>)> = raw_query_pool(sql, vec![], pool).await.unwrap();
    let read = |(Json(payload), Json(context)): (Json<Value>, Json<Value>)| {
        assert_eq!(payload.as_object().unwrap().len(), 1, "{payload}");
        let link = context["trace"].as_str().unwrap_or_default();
        assert!(link.starts_with(REQUEST), "{context}");
        payload["n"].as_i64().unwrap()
    };
    rows.into_iter().map(read).collect()
}

/// Start the workers, wait until the table is empty, stop them.
async fn run_all(pool: &Pool, queue: &Queue) -> Vec<i64> {
    queue.start().await;
    for _ in 0..1000 {
        if queue.pending_count().await == 0 && waiting(pool).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    queue.shutdown().await;
    assert_eq!(waiting(pool).await, [0_i64; 0], "every job ran");
    RAN.lock().unwrap().clone()
}

/// Sent in a block, a job is there when the block commits, and only then.
async fn a_job_follows_its_block(pool: &Pool) {
    let queue = queue(pool).await;
    for (n, commit) in [(1, false), (2, true)] {
        let on = Arc::clone(&queue);
        let done: Result<(), ExecError> = atomic(pool, move |_tx| {
            Box::pin(async move {
                on.dispatch(&Note { n }).await.unwrap();
                if commit {
                    Ok(())
                } else {
                    Err(rustango::sql::sqlx::Error::RowNotFound.into())
                }
            })
        })
        .with_context(request())
        .await;
        assert_eq!(done.is_ok(), commit);
    }
    assert_eq!(waiting(pool).await, [2]);
    assert_eq!(run_all(pool, &queue).await, [2]);
}

/// A second job with the key of a waiting one is not stored.
async fn a_unique_key_holds(pool: &Pool) {
    let queue = queue(pool).await;
    let send = |n| {
        let opts = Dispatch::now().unique(UniqueKey::new("one-note").unwrap());
        let queue = Arc::clone(&queue);
        async move { queue.enqueue(&Note { n }, opts).await.unwrap() }.with_context(request())
    };
    let first = send(1).await;
    let second = send(2).await;
    assert!(second.is_duplicate());
    assert_eq!(first.into_id(), second.into_id());
    assert_eq!(waiting(pool).await, [1]);
    assert_eq!(run_all(pool, &queue).await, [1]);
}

/// A delayed job waits for its time, and a cancelled one never runs.
async fn a_delay_and_a_cancel_hold(pool: &Pool) {
    let queue = queue(pool).await;
    let soon = Utc::now() + chrono::Duration::seconds(2);
    let later = soon + chrono::Duration::hours(1);
    let cancelled = async {
        queue.dispatch_at(&Note { n: 1 }, soon).await.unwrap();
        queue.dispatch_at(&Note { n: 2 }, later).await.unwrap()
    }
    .with_context(request())
    .await;
    assert_eq!(waiting(pool).await, [1, 2]);
    assert!(queue.cancel(&cancelled).await.unwrap());
    assert!(!queue.cancel(&cancelled).await.unwrap(), "it is gone");
    assert_eq!(waiting(pool).await, [1]);
    assert_eq!(run_all(pool, &queue).await, [1]);
    assert!(Utc::now() >= soon, "it ran before its time");
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        a_job_follows_its_block,
        a_unique_key_holds,
        a_delay_and_a_cancel_hold,
    ],
}
