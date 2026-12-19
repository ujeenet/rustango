//! A job that queues its own successor: the clock a schedule needs. Each
//! run raises an epoch, does its work and queues the next clock in one
//! `atomic` block, so a period happens once however many clocks, retries
//! or workers there are.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "jobs-postgres",
    feature = "testkit"
))]

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustango::core::SqlValue;
use rustango::jobs::pg::PgJobQueue;
use rustango::jobs::{Dispatch, Job, JobCtx, JobError, JobQueue, JobRegistry, JobSink, UniqueKey};
use rustango::sql::{raw_execute_pool, raw_query_pool, ExecError, Pool};
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};

async fn setup(pool: &Pool) {
    for table in [
        "rustango_jobs",
        "rustango_jobs_failed",
        "clock_epoch",
        "clock_fire",
    ] {
        rustango::testkit::matrix::drop_table(pool, table).await;
    }
    PgJobQueue::ensure_table(pool).await.unwrap();
    for sql in [
        "CREATE TABLE clock_epoch (epoch BIGINT NOT NULL)",
        "CREATE TABLE clock_fire (epoch BIGINT NOT NULL)",
        "INSERT INTO clock_epoch VALUES (0)",
    ] {
        raw_execute_pool(sql, vec![], pool).await.unwrap();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Mode {
    /// Each clock has a key of its own.
    Epochs,
    /// Every clock has the same key.
    OneKey,
    /// As `Epochs`; the first run of each clock fails after its writes.
    FailOnce,
}

#[derive(Clone, Serialize, Deserialize)]
struct Clock {
    epoch: i64,
    /// The epoch at which the chain stops.
    end: i64,
    mode: Mode,
}

impl Clock {
    fn key(&self) -> UniqueKey {
        UniqueKey::new(match self.mode {
            Mode::OneKey => "clock".to_owned(),
            _ => format!("clock:{}", self.epoch),
        })
        .unwrap()
    }
}

impl Job for Clock {
    const NAME: &'static str = "clock_chain:clock";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(50)
    }
    async fn run(&self) -> Result<(), JobError> {
        unreachable!("registered with a closure")
    }
}

/// The store's error, or the queue's as one, so the block rolls back.
fn as_exec(e: JobError) -> ExecError {
    match e {
        JobError::Store(e) => e,
        e => ExecError::Driver(rustango::sql::sqlx::Error::Protocol(e.to_string())),
    }
}

async fn tick(
    pool: &Pool,
    queue: Arc<PgJobQueue>,
    clock: Clock,
    fail: bool,
) -> Result<(), ExecError> {
    let on = pool.clone();
    rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            let mark = on.dialect().placeholder(1);
            let epoch = || vec![SqlValue::I64(clock.epoch)];
            let claim = format!("UPDATE clock_epoch SET epoch = epoch + 1 WHERE epoch = {mark}");
            if raw_execute_pool(&claim, epoch(), &on).await? == 0 {
                return Ok(());
            }
            let fire = format!("INSERT INTO clock_fire VALUES ({mark})");
            raw_execute_pool(&fire, epoch(), &on).await?;
            let next = Clock {
                epoch: clock.epoch + 1,
                ..clock
            };
            if next.epoch < next.end {
                let when = Dispatch::after(Duration::from_millis(100)).unique(next.key());
                queue.enqueue(&next, when).await.map_err(as_exec)?;
            }
            if fail {
                return Err(as_exec(JobError::Retryable("injected".into())));
            }
            Ok(())
        })
    })
    .await
}

/// A started queue whose clock handler can reach the queue itself.
async fn queue(pool: &Pool, workers: usize) -> Arc<PgJobQueue> {
    let queue = Arc::new(
        PgJobQueue::with_workers(pool.clone(), workers).poll_interval(Duration::from_millis(25)),
    );
    let own = Arc::new(OnceLock::new());
    let failed = Arc::new(Mutex::new(HashSet::new()));
    let (on, me) = (pool.clone(), own.clone());
    queue
        .register_with(move |clock: Clock, _ctx: JobCtx| {
            let (on, me, failed) = (on.clone(), me.clone(), failed.clone());
            async move {
                let queue: Arc<PgJobQueue> = Arc::clone(me.get().expect("set before start"));
                let fail =
                    clock.mode == Mode::FailOnce && failed.lock().unwrap().insert(clock.epoch);
                tick(&on, queue, clock, fail)
                    .await
                    .map_err(|e| JobError::Retryable(e.to_string()))
            }
        })
        .await;
    let _ = own.set(queue.clone());
    queue
}

async fn count(pool: &Pool, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let rows: Vec<(i64,)> = raw_query_pool(&sql, vec![], pool).await.unwrap();
    rows[0].0
}

async fn fires(pool: &Pool) -> Vec<i64> {
    let sql = "SELECT epoch FROM clock_fire ORDER BY epoch";
    let rows: Vec<(i64,)> = raw_query_pool(sql, vec![], pool).await.unwrap();
    rows.into_iter().map(|r| r.0).collect()
}

/// Wait until no job is queued or running, then stop the queue. The next
/// clock commits with the run that made it, so an empty table is the end.
async fn drained(pool: &Pool, queue: &PgJobQueue) {
    let until = Instant::now() + Duration::from_secs(30);
    while count(pool, "rustango_jobs").await > 0 {
        assert!(Instant::now() < until, "jobs left: {:?}", fires(pool).await);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    queue.shutdown().await;
    assert_eq!(count(pool, "rustango_jobs_failed").await, 0, "dead letters");
}

async fn chain(pool: &Pool, mode: Mode) -> Vec<i64> {
    let queue = queue(pool, 2).await;
    let first = Clock {
        epoch: 0,
        end: 3,
        mode,
    };
    let opts = Dispatch::now().unique(first.key());
    queue.enqueue(&first, opts).await.unwrap();
    queue.start().await;
    drained(pool, &queue).await;
    fires(pool).await
}

async fn three_periods_run_in_a_row(pool: &Pool) {
    assert_eq!(chain(pool, Mode::Epochs).await, [0, 1, 2]);
}

/// Why the key holds the epoch: a running job still holds its own key, so
/// a successor with the same one is dropped as a duplicate.
async fn one_shared_key_ends_the_chain(pool: &Pool) {
    assert_eq!(chain(pool, Mode::OneKey).await, [0]);
}

async fn a_failed_run_leaves_nothing_and_is_run_again(pool: &Pool) {
    assert_eq!(chain(pool, Mode::FailOnce).await, [0, 1, 2]);
}

/// Two clocks with the same epoch, on two queues: one of them fires.
async fn racing_clocks_fire_each_period_once(pool: &Pool) {
    const ROUNDS: i64 = 30;
    let (a, b) = (queue(pool, 2).await, queue(pool, 2).await);
    a.start().await;
    b.start().await;
    for epoch in 0..ROUNDS {
        let clock = Clock {
            epoch,
            end: 0,
            mode: Mode::Epochs,
        };
        let (x, y) = tokio::join!(
            a.enqueue(&clock, Dispatch::now()),
            b.enqueue(&clock, Dispatch::now())
        );
        x.unwrap();
        y.unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while count(pool, "rustango_jobs").await > 0 {
            assert!(Instant::now() < until, "round {epoch} did not end");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    drained(pool, &a).await;
    b.shutdown().await;
    assert_eq!(fires(pool).await, (0..ROUNDS).collect::<Vec<_>>());
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        three_periods_run_in_a_row,
        one_shared_key_ends_the_chain,
        a_failed_run_leaves_nothing_and_is_run_again,
        racing_clocks_fire_each_period_once,
    ],
}
