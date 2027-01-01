//! What `init()` alone makes of jobs and the cache in a process of its own: its
//! filter, its sampler, and nothing private at the collector.

#![cfg(all(unix, feature = "sqlite"))]

#[allow(dead_code)]
mod common;

use std::env;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use common::{ask, attribute, App, Collector};
use rustango::cache::{self, InMemoryCache};
use rustango::jobs::{
    InMemoryJobQueue, Job, JobCtx, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
};
use rustango_telemetry::{task, Setup};
use serde::{Deserialize, Serialize};

/// Requests and links of a chain: at one half, all or none is no accident.
const MANY: u32 = 48;

static RAN: AtomicU32 = AtomicU32::new(0);

#[derive(Serialize, Deserialize)]
struct Planted {
    text: String,
}

impl Job for Planted {
    const NAME: &'static str = "planted";
    async fn run(&self) -> Result<(), JobError> {
        RAN.fetch_add(1, Ordering::SeqCst);
        Err(JobError::Fatal(self.text.clone()))
    }
}

/// Sends the next one itself, as a clock does.
#[derive(Serialize, Deserialize)]
struct Chain {
    left: u32,
}

impl Job for Chain {
    const NAME: &'static str = "chain";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        if self.left > 1 {
            let left = self.left - 1;
            ctx.enqueue(&Chain { left }, rustango::jobs::Dispatch::now())
                .await?;
        }
        RAN.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// The app. `TEL_CHILD` is what it does, `TEL_SETUP` its span filter.
#[test]
#[ignore = "the cases below start it as a child process"]
fn child() {
    let Ok(what) = env::var("TEL_CHILD") else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut setup = Setup::new();
        if let Ok(filter) = env::var("TEL_SETUP") {
            setup = setup.spans(filter);
        }
        let _telemetry = setup.init().unwrap();
        let queue = Arc::new(InMemoryJobQueue::new());
        queue.register::<Planted>().await;
        queue.register::<Chain>().await;
        queue.start().await;
        let jobs = match what.as_str() {
            "tour" => tour(&queue).await,
            "requests" => requests(&queue).await,
            "chain" => {
                queue.dispatch(&Chain { left: MANY }).await.unwrap();
                MANY
            }
            other => panic!("{other}"),
        };
        while RAN.load(Ordering::SeqCst) < jobs {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        queue.shutdown().await;
    });
}

async fn tour(queue: &InMemoryJobQueue) -> u32 {
    let cache = cache::observed(Arc::new(InMemoryCache::new()));
    task("tour", async {
        cache.set("zzkey", "zzvalue", None).await.unwrap();
        let text = "zztext".to_owned();
        queue.dispatch(&Planted { text }).await.unwrap();
    })
    .await;
    1
}

async fn requests(queue: &Arc<InMemoryJobQueue>) -> u32 {
    let queue = Arc::clone(queue);
    let send = move || {
        let queue = Arc::clone(&queue);
        async move {
            let text = String::new();
            queue.dispatch(&Planted { text }).await.unwrap();
        }
    };
    let api = Router::new().route("/send", get(send));
    for _ in 0..MANY {
        ask(api.clone(), "/send").await;
    }
    MANY
}

#[test]
fn the_spans_arrive_without_what_they_must_not_hold() {
    let collector = Collector::start();
    let ended = App::new(&collector.url).run("tour");
    assert!(ended.ok, "{}", ended.err);
    let (tour, set) = (collector.span("tour"), collector.span("cache.set"));
    assert_eq!(set.parent_span_id, tour.span_id);
    assert_eq!(attribute(&set, "cache.bytes").unwrap(), "7");
    let run = collector.span("process planted");
    assert!(run.parent_span_id.is_empty());
    assert_ne!(run.trace_id, tour.trace_id);
    assert_eq!(run.links[0].span_id, tour.span_id);
    assert_eq!(run.links[0].trace_id, tour.trace_id);
    assert_eq!(attribute(&run, "error.type").unwrap(), "fatal");
    for planted in ["zzkey", "zzvalue", "zztext"] {
        assert!(!collector.has(planted), "{planted}");
    }
}

/// The recipe of the guide for an app with too many cache spans.
#[test]
fn one_part_can_be_switched_off() {
    let collector = Collector::start();
    let ended = App::new(&collector.url)
        .with("TEL_SETUP", "info,rustango_telemetry::cache=off")
        .run("tour");
    assert!(ended.ok, "{}", ended.err);
    let names: Vec<_> = collector.spans().into_iter().map(|s| s.name).collect();
    assert!(names.contains(&"tour".to_owned()), "{names:?}");
    assert!(!names.contains(&"cache.set".to_owned()), "{names:?}");
}

/// One trace in two is kept.
fn half(what: &str) -> Collector {
    let collector = Collector::start();
    let ended = App::new(&collector.url)
        .with("OTEL_TRACES_SAMPLER", "parentbased_traceidratio")
        .with("OTEL_TRACES_SAMPLER_ARG", "0.5")
        .run(what);
    assert!(ended.ok, "{}", ended.err);
    collector
}

/// Else a link could lead to a trace nobody kept, or a kept one to nothing.
#[test]
fn a_run_is_kept_when_its_request_is() {
    let collector = half("requests");
    let spans = collector.spans();
    let of = |name: &'static str| spans.iter().filter(move |s| s.name == name);
    let mut kept: Vec<_> = of("GET /send").map(|s| s.trace_id.clone()).collect();
    assert!((1..MANY as usize).contains(&kept.len()), "{}", kept.len());
    let runs = of("process planted");
    let mut linked: Vec<_> = runs.map(|s| s.links[0].trace_id.clone()).collect();
    kept.sort();
    linked.sort();
    assert_eq!(linked, kept);
}

/// A clock is one endless chain: each run decides for itself, or it would be in
/// the traces always or never.
#[test]
fn a_chain_of_jobs_is_not_kept_or_lost_as_a_whole() {
    let runs = half("chain").spans();
    assert!((1..MANY as usize).contains(&runs.len()), "{}", runs.len());
    assert!(runs.iter().all(|s| s.name == "process chain"));
}
