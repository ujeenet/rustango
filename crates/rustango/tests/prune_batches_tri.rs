//! `prune` in batches: a model's stale rows go N at a time, by primary key,
//! and a stop or an error keeps and reports the batches done.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use std::num::NonZeroU32;
use std::ops::ControlFlow;

use rustango::orm::prunable::{prune_all, prune_each_batch, Prunable, PruneOptions};
use rustango::prelude::*;
use rustango::query::QuerySet;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model};

const ITEM: &str = "prune_batch_item";
const CAPPED: &str = "prune_batch_capped";
#[cfg(all(feature = "manage", unix))]
const STOPPED: &str = "prune_batch_stopped";

/// Stale below 100.
#[derive(Model, Debug, Clone)]
#[rustango(table = "prune_batch_item", app = "prune_batch")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub age: i64,
}

impl Prunable for Item {
    fn prune_queryset() -> QuerySet<Self> {
        Item::objects().filter("age__lt", 100_i64)
    }
}
rustango::register_prunable!(Item);

/// Text keys, and an impl with its own order and limit: the 5 oldest.
#[derive(Model, Debug, Clone)]
#[rustango(table = "prune_batch_capped", app = "prune_batch")]
pub struct Capped {
    #[rustango(primary_key, max_length = 32)]
    pub key: String,
    pub age: i64,
}

impl Prunable for Capped {
    fn prune_queryset() -> QuerySet<Self> {
        Capped::objects().order_by_desc("age").limit(5)
    }
}
rustango::register_prunable!(Capped);

/// Keeps its item from being deleted.
#[derive(Model, Debug, Clone)]
#[rustango(table = "prune_batch_pin", app = "prune_batch")]
pub struct Pin {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(fk = "prune_batch_item", on = "id")]
    pub item: i64,
}

/// Its run is sent SIGTERM as it starts.
#[derive(Model, Debug, Clone)]
#[rustango(table = "prune_batch_stopped", app = "prune_batch")]
pub struct Stopped {
    #[rustango(primary_key)]
    pub id: i64,
}

impl Prunable for Stopped {
    fn prune_queryset() -> QuerySet<Self> {
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status();
        assert!(sent.expect("kill").success());
        // Time for it to arrive before the first batch ends.
        std::thread::sleep(std::time::Duration::from_millis(300));
        Stopped::objects()
    }
}
rustango::register_prunable!(Stopped);

/// The model of `docs/manage.md`, section `prune`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "visit", app = "prune_batch")]
pub struct Visit {
    #[rustango(primary_key)]
    pub id: i64,
    pub seen_at: chrono::DateTime<chrono::Utc>,
}

impl Prunable for Visit {
    fn prune_queryset() -> QuerySet<Self> {
        let month_ago = chrono::Utc::now() - chrono::Duration::days(30);
        Visit::objects().filter("seen_at__lt", month_ago)
    }
}
rustango::register_prunable!(Visit);

async fn setup(pool: &Pool) {
    // First, or its foreign key holds the items' table.
    rustango::testkit::matrix::drop_table(pool, "prune_batch_pin").await;
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    rustango::testkit::matrix::fresh_table::<Capped>(pool).await;
    rustango::testkit::matrix::fresh_table::<Stopped>(pool).await;
    // Seven stale, two fresh, mixed.
    for age in [1, 200, 2, 3, 4, 300, 5, 6, 7] {
        let mut item = Item {
            id: Auto::default(),
            age,
        };
        item.insert(pool).await.expect("insert");
    }
}

fn batches(table: &str, size: u32) -> PruneOptions {
    PruneOptions::default()
        .with_only(vec![table.into()])
        .with_batch(NonZeroU32::new(size))
}

/// Prune `table` and return the totals heard after each batch, and the report's.
async fn heard(pool: &Pool, opts: &PruneOptions, stop_at: u64) -> (Vec<u64>, u64) {
    let mut totals = Vec::new();
    let reports = prune_each_batch(pool, opts, |r| {
        totals.push(r.rows);
        if r.rows >= stop_at {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await
    .expect("prune");
    assert_eq!(reports.len(), 1);
    (totals, reports[0].rows)
}

async fn ages(pool: &Pool) -> Vec<i64> {
    let rows = Item::objects().order_by_asc("id").fetch(pool).await;
    rows.expect("items").iter().map(|i| i.age).collect()
}

async fn every_stale_row_goes_a_batch_at_a_time(pool: &Pool) {
    let (totals, rows) = heard(pool, &batches(ITEM, 3), u64::MAX).await;
    assert_eq!((totals, rows), (vec![3, 6, 7], 7));
    assert_eq!(ages(pool).await, [200, 300]);
    // Nothing left: no batch, no rows.
    let (totals, rows) = heard(pool, &batches(ITEM, 3), u64::MAX).await;
    assert_eq!((totals, rows), (vec![], 0));
}

async fn an_exact_multiple_and_no_batch_size_end_too(pool: &Pool) {
    let (totals, rows) = heard(pool, &batches(ITEM, 7), u64::MAX).await;
    assert_eq!((totals, rows), (vec![7], 7));
    setup(pool).await;
    let reports = prune_all(pool, &batches(ITEM, 0)).await.unwrap();
    assert_eq!(reports[0].rows, 7, "no size: one statement");
    assert_eq!(ages(pool).await, [200, 300]);
}

async fn a_break_keeps_and_reports_the_batches_done(pool: &Pool) {
    let (totals, rows) = heard(pool, &batches(ITEM, 2), 4).await;
    assert_eq!((totals, rows), (vec![2, 4], 4));
    // By primary key: the first four stale rows went.
    assert_eq!(ages(pool).await, [200, 300, 5, 6, 7]);
}

async fn the_impls_own_order_and_limit_hold_for_the_whole_run(pool: &Pool) {
    for age in 0..8 {
        let c = Capped {
            key: format!("k{age}"),
            age,
        };
        c.insert(pool).await.expect("insert");
    }
    let (totals, rows) = heard(pool, &batches(CAPPED, 2), u64::MAX).await;
    assert_eq!((totals, rows), (vec![2, 4, 5], 5));
    let left = Capped::objects().order_by_asc("age").fetch(pool).await;
    let left: Vec<i64> = left.unwrap().iter().map(|c| c.age).collect();
    assert_eq!(left, [0, 1, 2], "the oldest five went");
}

async fn the_docs_example_prunes_old_visits(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Visit>(pool).await;
    for (id, days) in [(1, 1), (2, 31), (3, 90)] {
        let seen_at = chrono::Utc::now() - chrono::Duration::days(days);
        Visit { id, seen_at }.insert(pool).await.expect("insert");
    }
    let opts = batches("visit", 5000);
    assert_eq!(prune_all(pool, &opts).await.unwrap()[0].rows, 2);
    assert_eq!(Visit::objects().count(pool).await.unwrap(), 1);
}

#[cfg(feature = "manage")]
async fn verb(pool: &Pool, args: &[&str]) -> Result<String, String> {
    run_verb(pool, args).await.map_err(|e| e.to_string())
}

#[cfg(feature = "manage")]
async fn run_verb(pool: &Pool, args: &[&str]) -> Result<String, rustango::migrate::MigrateError> {
    let dir = tempfile::tempdir().unwrap();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let mut out = Vec::new();
    rustango::manage::migrate::run_with_writer(pool, dir.path(), args, &mut out).await?;
    Ok(String::from_utf8(out).unwrap())
}

#[cfg(feature = "manage")]
async fn the_verb_takes_a_batch_size(pool: &Pool) {
    for bad in ["0", "-1", "many"] {
        let e = verb(pool, &["prune", "--model", ITEM, "--batch", bad])
            .await
            .expect_err(bad);
        assert!(e.contains("--batch expects a number of rows from 1"), "{e}");
    }
    assert_eq!(ages(pool).await.len(), 9, "a refused size deleted rows");
    let out = verb(pool, &["prune", "--model", ITEM, "--batch", "3"])
        .await
        .expect("prune");
    assert!(out.contains("prune: deleted 7 row(s):"), "{out}");
}

/// SIGTERM ends it after the running batch, with the total and an error.
#[cfg(all(feature = "manage", unix))]
async fn a_signal_stops_after_the_running_batch(pool: &Pool) {
    for id in 0..9 {
        let row = Stopped { id };
        row.insert(pool).await.expect("insert");
    }
    let e = verb(pool, &["prune", "--model", STOPPED, "--batch", "1"])
        .await
        .expect_err("stopped");
    let left = Stopped::objects().count(pool).await.unwrap();
    let want = format!("prune: stopped, {} row(s) deleted", 9 - left);
    assert!(left > 0 && e.contains(&want), "{left} left: {e}");
}

/// A child row without a cascade makes the third batch fail.
#[cfg(feature = "manage")]
async fn an_error_tells_what_was_deleted_before(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Pin>(pool).await;
    let fifth = Item::objects().filter("age", 5_i64).fetch(pool).await;
    let item = *fifth.unwrap()[0].id.get().unwrap();
    Pin { id: 1, item }.insert(pool).await.expect("pin");
    let e = run_verb(pool, &["prune", "--model", ITEM, "--batch", "2"])
        .await
        .expect_err("the pinned row");
    // The database failed, nobody refused: exit 1, which a Job runs again.
    assert_eq!(rustango::migrate::MigrateExit::of(&e).code(), 1, "{e}");
    let e = e.to_string();
    assert!(e.contains("(4 row(s) were deleted before)"), "{e}");
    assert_eq!(ages(pool).await, [200, 300, 5, 6, 7]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        every_stale_row_goes_a_batch_at_a_time,
        an_exact_multiple_and_no_batch_size_end_too,
        a_break_keeps_and_reports_the_batches_done,
        the_impls_own_order_and_limit_hold_for_the_whole_run,
        the_docs_example_prunes_old_visits,
    ],
}

/// A typo in `--except` must not delete what it meant to keep.
#[cfg(feature = "manage")]
async fn the_verb_refuses_a_table_it_does_not_know(pool: &Pool) {
    let before = ages(pool).await;
    for flag in ["--model", "--except"] {
        let e = verb(pool, &["prune", flag, "prune_batch_itm"])
            .await
            .expect_err(flag);
        assert!(e.contains("prune_batch_itm"), "{e}");
    }
    assert_eq!(ages(pool).await, before);
}

#[cfg(feature = "manage")]
mod verb_cases {
    use super::*;

    tri_dialect_test! {
        setup: setup,
        scenarios: [
            the_verb_takes_a_batch_size,
            the_verb_refuses_a_table_it_does_not_know,
            an_error_tells_what_was_deleted_before,
        ],
    }
}

#[cfg(all(feature = "manage", unix))]
mod signal_cases {
    use super::*;

    tri_dialect_test! {
        setup: setup,
        scenarios: [a_signal_stops_after_the_running_batch],
    }
}
