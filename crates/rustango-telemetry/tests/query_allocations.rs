//! A query that is not sent allocates nothing here: with the query spans off, and
//! in a request that is not recorded. What sqlx does for its line is not counted.

#![cfg(feature = "sqlite")]

use std::env;
use std::process::Command;
use std::time::Duration;

use rustango_telemetry::Setup;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static GLOBAL: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

/// The fewest in a few rounds of 100 lines: the sending threads allocate too.
fn allocations() -> usize {
    let elapsed = Duration::from_micros(300);
    let round = |_| {
        let region = Region::new(GLOBAL);
        for _ in 0..100 {
            tracing::debug!(
                target: "sqlx::query",
                summary = "SELECT \"id\" FROM \"posts\"", db.statement = "",
                rows_affected = 0_u64, rows_returned = 20_u64,
                ?elapsed, elapsed_secs = elapsed.as_secs_f64()
            );
        }
        region.change().allocations
    };
    (0..5).map(round).min().unwrap()
}

/// The logs are global, so each case is a process of its own.
#[test]
#[ignore = "the case below starts it as a child process"]
fn child() {
    let Ok(case) = env::var("CASE") else {
        return;
    };
    let _telemetry = Setup::new().query_spans(case != "off").init().unwrap();
    let count = tracing::info_span!("page").in_scope(allocations);
    println!("{case}: {count} allocations");
}

#[test]
fn a_query_that_is_not_sent_allocates_nothing() {
    for (case, sampler, is_free) in [
        ("off", "always_on", true),
        ("not-recorded", "always_off", true),
        // The control: the count sees what a span costs.
        ("recorded", "always_on", false),
    ] {
        let done = Command::new(env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env("CASE", case)
            .env("RUST_LOG", "warn")
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")
            .env("OTEL_METRICS_EXPORTER", "none")
            .env("OTEL_TRACES_SAMPLER", sampler)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout);
        assert!(done.status.success(), "{said}");
        let none = said.contains(&format!("{case}: 0 allocations"));
        assert_eq!(none, is_free, "{said}");
    }
}
