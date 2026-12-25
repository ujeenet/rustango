//! The wrappers' spans leave through `init()`: its own filter and cleaning are
//! not in the way, and what they must not hold does not reach the collector.

#![cfg(all(unix, feature = "sqlite", feature = "jobs", feature = "cache"))]

#[allow(dead_code)]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{attribute, App, Collector};
use rustango::cache::InMemoryCache;
use rustango::jobs::{
    InMemoryJobQueue, Job, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
};
use rustango_telemetry::{task, traced_cache, traced_queue, Setup};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Planted {
    text: String,
}

impl Job for Planted {
    const NAME: &'static str = "planted";
    async fn run(&self) -> Result<(), JobError> {
        async {}.await;
        Err(JobError::Fatal(self.text.clone()))
    }
}

/// The app. `TEL_CHILD` is its command line, `TEL_SETUP` its span filter.
#[test]
#[ignore = "the case below starts it as a child process"]
fn child() {
    if std::env::var_os("TEL_CHILD").is_none() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut setup = Setup::new();
        if let Ok(filter) = std::env::var("TEL_SETUP") {
            setup = setup.spans(filter);
        }
        let _telemetry = setup.init().unwrap();
        let queue = traced_queue(InMemoryJobQueue::new());
        queue.register::<Planted>().await;
        queue.start().await;
        let cache = traced_cache(Arc::new(InMemoryCache::new()));
        task("tour", async {
            cache.set("zzkey", "zzvalue", None).await.unwrap();
            let text = "zztext".to_owned();
            queue.dispatch(&Planted { text }).await.unwrap();
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        queue.shutdown().await;
    });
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
