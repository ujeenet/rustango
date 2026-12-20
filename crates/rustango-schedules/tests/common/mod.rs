//! Jobs and reads the suites share.
#![allow(dead_code)]

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rustango::core::SqlValue;
use rustango::jobs::{Job, JobError};
use rustango::sql::{raw_execute_pool, raw_query_pool, FetcherPool as _, Pool};
use rustango_schedules::{ClockRow, ScheduleRow};
use serde::{Deserialize, Serialize};

/// Does nothing; tests count its rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ping {
    pub n: i64,
}

impl Job for Ping {
    const NAME: &'static str = "sched_test:ping";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

pub const CLOCK: &str = "sched:clock";

pub fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// How many jobs named `name` the queue holds.
pub async fn jobs(pool: &Pool, name: &str) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM rustango_jobs WHERE name = {}",
        pool.dialect().placeholder(1)
    );
    let rows: Vec<(i64,)> = raw_query_pool(&sql, vec![SqlValue::String(name.into())], pool)
        .await
        .unwrap();
    rows[0].0
}

/// How many clocks wait with the key of `epoch`.
pub async fn clocks_of(pool: &Pool, epoch: i64) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM rustango_jobs WHERE unique_key = {}",
        pool.dialect().placeholder(1)
    );
    let key = SqlValue::String(format!("{CLOCK}:{epoch}"));
    let rows: Vec<(i64,)> = raw_query_pool(&sql, vec![key], pool).await.unwrap();
    rows[0].0
}

/// Make every waiting clock due, so a test need not wait for its time.
pub async fn make_clocks_due(pool: &Pool) {
    let d = pool.dialect();
    let sql = format!(
        "UPDATE rustango_jobs SET run_at = {} WHERE name = {} AND locked_at IS NULL",
        d.placeholder(1),
        d.placeholder(2)
    );
    let binds = vec![
        SqlValue::DateTime(Utc::now() - chrono::Duration::seconds(5)),
        SqlValue::String(CLOCK.into()),
    ];
    // The worker may hold the same rows: MySQL then undoes one side.
    for _ in 0..5 {
        match raw_execute_pool(&sql, binds.clone(), pool).await {
            Err(e) if e.to_string().contains("Deadlock") => continue,
            done => {
                done.unwrap();
                return;
            }
        }
    }
    panic!("make_clocks_due: deadlocked five times");
}

pub async fn run_sql(pool: &Pool, sql: &str) {
    raw_execute_pool(sql, vec![], pool).await.unwrap();
}

pub async fn row(pool: &Pool, key: &str) -> ScheduleRow {
    let rows: Vec<ScheduleRow> = ScheduleRow::objects()
        .filter("key", key)
        .fetch(pool)
        .await
        .unwrap();
    rows.into_iter()
        .next()
        .unwrap_or_else(|| panic!("no schedule `{key}`"))
}

pub async fn epoch(pool: &Pool) -> i64 {
    let rows: Vec<ClockRow> = ClockRow::objects().fetch(pool).await.unwrap();
    assert_eq!(rows.len(), 1, "one clock row");
    rows[0].epoch
}

/// Poll until `done`, for at most 30 seconds.
pub async fn until<F, Fut>(what: &str, done: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let end = Instant::now() + Duration::from_secs(30);
    while !done().await {
        assert!(Instant::now() < end, "still waiting: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
