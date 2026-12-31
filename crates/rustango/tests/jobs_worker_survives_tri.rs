//! A panicking job does not kill its worker and counts as a run;
//! a long job is not run twice by a reclaim, and a worker that lost its
//! lease does not finish the row for the worker that holds it now.
//! A queue restarts after `shutdown`. A job runs with
//! its enqueuer's audit source and timezone.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "jobs-postgres",
    feature = "testkit"
))]

use rustango::prelude::*;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustango::core::SqlValue;
use rustango::jobs::pg::PgJobQueue;
use rustango::jobs::{
    Dispatch, Enqueued, Job, JobCtx, JobDeadLetter, JobError, JobId, JobLimit, JobQueue,
    JobRegistry, JobSink, JobState, RunHistory, UniqueKey,
};
use rustango::sql::{DialectKind, Pool};
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};

#[cfg(all(feature = "postgres", feature = "tenancy"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs").await;
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
    PgJobQueue::ensure_table(pool)
        .await
        .expect("ensure rustango_jobs");
}

/// On SQLite a pool of its own with a short acquire timeout: a reclaim waits
/// at least that long, and the shared pool's 30 s outlast these tests. Keep
/// the directory: it holds the database file.
async fn short_wait(pool: &Pool) -> (Pool, Option<tempfile::TempDir>) {
    if pool.dialect().kind() != DialectKind::Sqlite {
        return (pool.clone(), None);
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}", dir.path().join("jobs.db").display());
    let own = Pool::connect_with_timeout(&url, Duration::from_secs(1))
        .await
        .expect("sqlite pool");
    setup(&own).await;
    (own, Some(dir))
}

/// Per-token `(started, finished)` run counts; tokens keep the three
/// backends' arms apart when they share a process.
fn runs() -> &'static Mutex<HashMap<String, (u32, u32)>> {
    static R: OnceLock<Mutex<HashMap<String, (u32, u32)>>> = OnceLock::new();
    R.get_or_init(Mutex::default)
}

fn start(token: &str) -> u32 {
    let mut r = runs().lock().unwrap();
    let e = r.entry(token.to_owned()).or_default();
    e.0 += 1;
    e.0
}

fn finish(token: &str) {
    runs()
        .lock()
        .unwrap()
        .entry(token.to_owned())
        .or_default()
        .1 += 1;
}

fn counts(token: &str) -> (u32, u32) {
    runs()
        .lock()
        .unwrap()
        .get(token)
        .copied()
        .unwrap_or_default()
}

fn token(pool: &Pool, name: &str) -> String {
    format!("{}:{name}", pool.dialect().name())
}

#[derive(Serialize, Deserialize)]
struct Boom {
    token: String,
}

impl Job for Boom {
    const NAME: &'static str = "tri1843:boom";
    const MAX_ATTEMPTS: u32 = 1;
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        panic!("boom");
    }
}

#[derive(Serialize, Deserialize)]
struct Tick {
    token: String,
}

impl Job for Tick {
    const NAME: &'static str = "tri1843:tick";
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        finish(&self.token);
        Ok(())
    }
}

/// Sleeps `first_ms` on its first run and `later_ms` after that.
#[derive(Serialize, Deserialize)]
struct Slow {
    token: String,
    first_ms: u64,
    later_ms: u64,
}

impl Job for Slow {
    const NAME: &'static str = "tri1843:slow";
    async fn run(&self) -> Result<(), JobError> {
        let n = start(&self.token);
        let ms = if n == 1 { self.first_ms } else { self.later_ms };
        tokio::time::sleep(Duration::from_millis(ms)).await;
        finish(&self.token);
        Ok(())
    }
}

/// Fails fatally on its first run (after `first_ms`), succeeds after.
#[derive(Serialize, Deserialize)]
struct FailFirst {
    token: String,
    first_ms: u64,
}

impl Job for FailFirst {
    const NAME: &'static str = "tri1843:fail_first";
    async fn run(&self) -> Result<(), JobError> {
        let n = start(&self.token);
        if n == 1 {
            tokio::time::sleep(Duration::from_millis(self.first_ms)).await;
        }
        finish(&self.token);
        if n == 1 {
            Err(JobError::Fatal("first run".into()))
        } else {
            Ok(())
        }
    }
}

/// Never registered: no worker here can run it.
#[derive(Serialize, Deserialize)]
struct Orphan;

impl Job for Orphan {
    const NAME: &'static str = "tri1843:orphan";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// `MAX_ATTEMPTS = 0` must still run once.
#[derive(Serialize, Deserialize)]
struct NoAttempts {
    token: String,
}

impl Job for NoAttempts {
    const NAME: &'static str = "tri2333:no_attempts";
    const MAX_ATTEMPTS: u32 = 0;
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        Err(JobError::Retryable("again".into()))
    }
}

/// Waits an hour before its retry.
#[derive(Serialize, Deserialize)]
struct SlowRetry {
    token: String,
}

impl Job for SlowRetry {
    const NAME: &'static str = "tri2332:slow_retry";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_secs(3600)
    }
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        Err(JobError::Retryable("later".into()))
    }
}

/// Fails with an error longer than MySQL's 64 KiB `TEXT`, in multi-byte chars.
#[derive(Serialize, Deserialize)]
struct LongError {
    token: String,
}

impl Job for LongError {
    const NAME: &'static str = "tri:long_error";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_secs(3600)
    }
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        Err(JobError::Retryable("é".repeat(50_000)))
    }
}

/// Takes its attempt cap and retry wait from its payload.
#[derive(Serialize, Deserialize)]
struct PerJob {
    token: String,
    attempts: u32,
    wait_secs: u64,
}

impl Job for PerJob {
    const NAME: &'static str = "tri:per_job_retry";
    fn max_attempts(&self) -> u32 {
        self.attempts
    }
    fn retry_delay(&self, _: u32) -> Duration {
        Duration::from_secs(self.wait_secs)
    }
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        Err(JobError::Retryable("later".into()))
    }
}

async fn queue(pool: &Pool, workers: usize, heartbeat: Duration) -> PgJobQueue {
    let q = PgJobQueue::with_workers(pool.clone(), workers)
        .poll_interval(Duration::from_millis(20))
        .heartbeat_interval(heartbeat);
    q.register::<Boom>().await;
    q.register::<Tick>().await;
    q.register::<Slow>().await;
    q.register::<FailFirst>().await;
    q.register::<NoAttempts>().await;
    q.register::<SlowRetry>().await;
    q.register::<LongError>().await;
    q.register::<PerJob>().await;
    q
}

/// Rows due after `at_least` from now.
async fn rows_due_after(pool: &Pool, at_least: chrono::Duration) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM rustango_jobs WHERE run_at > {}",
        pool.dialect().placeholder(1)
    );
    let later = chrono::Utc::now() + at_least;
    let rows: Vec<(i64,)> =
        rustango::sql::raw_query_pool(&sql, vec![SqlValue::DateTime(later)], pool)
            .await
            .expect("run_at");
    rows[0].0
}

/// Run once, then wait until the retry is scheduled.
async fn wait_for_the_retry(pool: &Pool, tok: &str) {
    wait_for("the first run", || counts(tok).0 == 1).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while the_row(pool).await.1 {
        assert!(Instant::now() < deadline, "retry never scheduled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A job's payload sets the stored attempt cap and its retry time.
async fn a_jobs_payload_sets_its_cap_and_wait(pool: &Pool) {
    let tok = token(pool, "per_job");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let job = PerJob {
        token: tok.clone(),
        attempts: 7,
        wait_secs: 7200,
    };
    q.dispatch(&job).await.unwrap();
    let rows: Vec<(i32,)> =
        rustango::sql::raw_query_pool("SELECT max_attempts FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("max_attempts");
    assert_eq!(rows[0].0, 7);
    q.start().await;
    wait_for_the_retry(pool, &tok).await;
    q.shutdown().await;
    assert_eq!(
        rows_due_after(pool, chrono::Duration::minutes(100)).await,
        1,
        "retry not two hours out"
    );
}

/// A webhook's `Retry-After` sets its retry time on a database queue,
/// capped two minutes after dispatch.
async fn a_retry_after_sets_a_webhooks_retry_time(pool: &Pool) {
    #[cfg(feature = "webhook-delivery")]
    {
        use rustango::jobs::webhook_delivery::WebhookSubscription;
        let hits = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let h = hits.clone();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(move || {
                h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "3000")],
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let q = queue(pool, 1, Duration::from_secs(60)).await;
        WebhookSubscription::register(&q).await;
        WebhookSubscription::new(url, "s")
            .allow_private_targets(true)
            .dispatch(&q, "ping", &serde_json::json!({}))
            .await
            .unwrap();
        q.start().await;
        wait_for("the delivery", || {
            hits.load(std::sync::atomic::Ordering::SeqCst) == 1
        })
        .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while the_row(pool).await.1 {
            assert!(Instant::now() < deadline, "retry never scheduled");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        q.shutdown().await;
        srv.abort();
        // Honoured, but only up to two minutes after dispatch.
        assert_eq!(
            rows_due_after(pool, chrono::Duration::seconds(60)).await,
            1,
            "Retry-After not honoured"
        );
        assert_eq!(
            rows_due_after(pool, chrono::Duration::minutes(3)).await,
            0,
            "Retry-After not capped"
        );
    }
    #[cfg(not(feature = "webhook-delivery"))]
    let _ = pool;
}

/// A retry's error over 64 KiB is stored cut on a char boundary, not lost.
async fn a_long_error_is_stored_cut(pool: &Pool) {
    let tok = token(pool, "long_error");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.dispatch(&LongError { token: tok.clone() }).await.unwrap();
    q.start().await;
    wait_for("the first run", || counts(&tok).0 == 1).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while the_row(pool).await.1 {
        assert!(Instant::now() < deadline, "retry never scheduled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    q.shutdown().await;
    let rows: Vec<(Option<String>,)> =
        rustango::sql::raw_query_pool("SELECT last_error FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("last_error");
    let stored = rows[0].0.clone().expect("last_error stored");
    assert!(stored.len() <= 65_535, "{} bytes", stored.len());
    assert!(
        stored.len() > 60_000,
        "cut too short: {} bytes",
        stored.len()
    );
    assert!(stored.chars().all(|c| c == 'é'), "cut inside a char");
}

async fn a_jobs_backoff_hook_sets_its_retry_time(pool: &Pool) {
    let tok = token(pool, "slow_retry");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.dispatch(&SlowRetry { token: tok.clone() }).await.unwrap();
    q.start().await;
    wait_for("the first run", || counts(&tok).0 == 1).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while the_row(pool).await.1 {
        assert!(Instant::now() < deadline, "retry never scheduled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    q.shutdown().await;
    let sql = format!(
        "SELECT COUNT(*) FROM rustango_jobs WHERE run_at > {}",
        pool.dialect().placeholder(1)
    );
    let later = chrono::Utc::now() + chrono::Duration::minutes(50);
    let rows: Vec<(i64,)> =
        rustango::sql::raw_query_pool(&sql, vec![SqlValue::DateTime(later)], pool)
            .await
            .expect("run_at");
    assert_eq!(rows[0].0, 1, "retry not an hour out");
}

/// A database queue sends with the mailer it was registered with, not
/// the process-wide fallback.
async fn a_db_queue_sends_with_its_registered_mailer(pool: &Pool) {
    #[cfg(feature = "email")]
    {
        use rustango::email::jobs::{dispatch_email, register_email_job, EmailJobConfig};
        use rustango::email::{Email, InMemoryMailer};
        let (mine, other) = (
            Arc::new(InMemoryMailer::new()),
            Arc::new(InMemoryMailer::new()),
        );
        let q = queue(pool, 1, Duration::from_secs(60)).await;
        register_email_job(&q, EmailJobConfig::new(mine.clone())).await;
        // Another queue overwrites the process-wide fallback.
        let mem = rustango::jobs::InMemoryJobQueue::with_workers(1);
        register_email_job(&mem, EmailJobConfig::new(other.clone())).await;
        let email = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("s")
            .body("b");
        dispatch_email(&q, &email).await.unwrap();
        q.start().await;
        wait_for("the send", || mine.count() + other.count() > 0).await;
        q.shutdown().await;
        assert_eq!(
            (mine.count(), other.count()),
            (1, 0),
            "sent by the fallback"
        );
    }
    #[cfg(not(feature = "email"))]
    let _ = pool;
}

async fn zero_max_attempts_runs_once(pool: &Pool) {
    let tok = token(pool, "zero");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let dead = dead_letters(&q).await;
    q.dispatch(&NoAttempts { token: tok.clone() })
        .await
        .unwrap();
    let rows: Vec<(i32,)> =
        rustango::sql::raw_query_pool("SELECT max_attempts FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("max_attempts");
    assert_eq!(rows[0].0, 1, "stored as one run");
    // A row may still hold 0.
    rustango::sql::raw_execute_pool(
        "UPDATE rustango_jobs SET max_attempts = 0",
        Vec::new(),
        pool,
    )
    .await
    .expect("old row");
    q.start().await;
    wait_for("the dead letter", || !dead.lock().unwrap().is_empty()).await;
    q.shutdown().await;
    assert_eq!(counts(&tok).0, 1, "ran once, no retry");
    let dl = dead.lock().unwrap();
    assert_eq!(dl[0].attempts, 1);
    assert_eq!(dl[0].error, "again");
}

/// `(attempt, locked)` of the only row.
async fn the_row(pool: &Pool) -> (i32, bool) {
    let rows: Vec<(i32, i64)> = rustango::sql::raw_query_pool(
        "SELECT attempt, COUNT(locked_by) FROM rustango_jobs GROUP BY attempt",
        Vec::new(),
        pool,
    )
    .await
    .expect("row");
    (rows[0].0, rows[0].1 == 1)
}

/// Wait until the row reads `want` (attempt, locked).
async fn wait_row(pool: &Pool, want: (i32, bool)) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let got = the_row(pool).await;
        if got == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {want:?}, row is {got:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn dead_letters(q: &PgJobQueue) -> Arc<Mutex<Vec<JobDeadLetter>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    q.on_dead_letter(move |dl| {
        s.lock().unwrap().push(dl);
        async {}
    })
    .await;
    seen
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn job_rows(pool: &Pool) -> i64 {
    let rows: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT COUNT(*) FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("count");
    rows[0].0
}

async fn a_panicking_job_keeps_the_worker(pool: &Pool) {
    let (boom, tick) = (token(pool, "boom"), token(pool, "tick"));
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let dead = dead_letters(&q).await;
    q.dispatch(&Boom {
        token: boom.clone(),
    })
    .await
    .unwrap();
    q.dispatch(&Tick {
        token: tick.clone(),
    })
    .await
    .unwrap();
    q.start().await;

    wait_for("the next job on the same worker", || counts(&tick).1 == 1).await;
    wait_for("the dead letter", || !dead.lock().unwrap().is_empty()).await;
    q.shutdown().await;
    assert_eq!(counts(&boom).0, 1, "the panic counted as its one run");
    let dl = dead.lock().unwrap();
    assert!(dl[0].error.contains("panicked"), "{:?}", dl[0].error);
    assert_eq!(job_rows(pool).await, 0);
}

async fn attempt_counts_at_pickup(pool: &Pool) {
    let slow = token(pool, "pickup");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.dispatch(&Slow {
        token: slow.clone(),
        first_ms: 1500,
        later_ms: 0,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the run to start", || counts(&slow).0 == 1).await;
    let rows: Vec<(i32,)> =
        rustango::sql::raw_query_pool("SELECT attempt FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("attempt");
    assert_eq!(rows[0].0, 1, "a crash mid-run still counts the run");
    q.shutdown().await;
}

async fn a_row_out_of_attempts_is_dead_lettered_not_run(pool: &Pool) {
    // What a crashed worker leaves behind once reclaimed: every attempt spent.
    let boom = token(pool, "spent");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let dead = dead_letters(&q).await;
    q.dispatch(&Boom {
        token: boom.clone(),
    })
    .await
    .unwrap();
    rustango::sql::raw_execute_pool("UPDATE rustango_jobs SET attempt = 1", Vec::new(), pool)
        .await
        .expect("spend the attempts");
    q.start().await;
    wait_for("the dead letter", || !dead.lock().unwrap().is_empty()).await;
    q.shutdown().await;
    assert_eq!(counts(&boom).0, 0, "not run again");
    assert_eq!(job_rows(pool).await, 0);
    // The refused pickup is not a run.
    assert_eq!(failed_rows(pool).await[0].1, 1, "attempts in the dead row");
    assert_eq!(dead.lock().unwrap()[0].attempts, 1, "the callback's count");
}

/// A job dispatched in a rolled-back `atomic` block is rolled back with it.
async fn a_dispatch_rolls_back_with_its_atomic_block(pool: &Pool) {
    let q = Arc::new(queue(pool, 1, Duration::from_secs(60)).await);
    let tok = token(pool, "rolled-back");
    let res = rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            q.dispatch(&Tick { token: tok }).await.expect("dispatch");
            Err::<(), _>(rustango::sql::ExecError::AtomicAborted)
        })
    })
    .await;
    assert!(res.is_err());
    assert_eq!(job_rows(pool).await, 0, "the job outlived the rollback");
}

/// A dispatch after a write in the same block joins it, so SQLite's
/// write lock does not make it wait.
async fn a_dispatch_after_a_write_commits_with_its_block(pool: &Pool) {
    let q = Arc::new(queue(pool, 1, Duration::from_secs(60)).await);
    let tok = token(pool, "joined");
    rustango::sql::atomic(pool, move |tx| {
        Box::pin(async move {
            rustango::sql::raw_execute_tx(
                "UPDATE rustango_jobs SET attempt = attempt",
                Vec::new(),
                &mut *tx.lock().await?,
            )
            .await?;
            q.dispatch(&Tick { token: tok }).await.expect("dispatch");
            Ok::<_, rustango::sql::ExecError>(())
        })
    })
    .await
    .expect("commit");
    assert_eq!(job_rows(pool).await, 1);
}

/// What an older release queued under `Tick`'s name.
#[derive(Serialize, Deserialize)]
struct OldTick {
    legacy: u32,
}

impl Job for OldTick {
    const NAME: &'static str = "tri1843:tick";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// A payload this build cannot decode is retried, not dead-lettered at once:
/// during a rolling deploy another version may still read it.
async fn an_undecodable_payload_is_retried(pool: &Pool) {
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let dead = dead_letters(&q).await;
    q.dispatch(&OldTick { legacy: 1 }).await.unwrap();
    q.start().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while job_rows(pool).await == 1 && the_row(pool).await != (1, false) {
        assert!(Instant::now() < deadline, "timed out waiting for the run");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    q.shutdown().await;
    assert!(dead.lock().unwrap().is_empty(), "dead-lettered at once");
    assert_eq!(job_rows(pool).await, 1, "the row is kept for a retry");
}

/// A job dispatched in an `atomic` block wakes an idle worker once the
/// block commits, not before; the poll is too slow to pick it up.
async fn a_dispatch_in_a_block_wakes_the_worker_after_commit(pool: &Pool) {
    let q =
        Arc::new(PgJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_secs(600)));
    q.register::<Tick>().await;
    q.start().await;
    // Let the worker finish its first, empty claim and go idle.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let tok = token(pool, "woken");
    let (q2, t2) = (q.clone(), tok.clone());
    rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            q2.dispatch(&Tick { token: t2.clone() })
                .await
                .expect("dispatch");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(counts(&t2).0, 0, "the job ran before its block committed");
            Ok::<_, rustango::sql::ExecError>(())
        })
    })
    .await
    .expect("commit");
    wait_for("the woken worker", || counts(&tok).1 == 1).await;
    q.shutdown().await;
}

/// A dispatch whose innermost block is on another pool waits for the
/// queue pool's block: that inner commit does not make the job visible.
async fn a_dispatch_under_another_pools_block_wakes_after_its_own_commit(pool: &Pool) {
    use rustango::testkit::matrix::Backend;
    let backend = [Backend::Postgres, Backend::MySql, Backend::Sqlite]
        .into_iter()
        .find(|b| b.kind() == pool.dialect().kind())
        .unwrap();
    let other = backend.pool().await.expect("a second pool");
    let q =
        Arc::new(PgJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_secs(600)));
    q.register::<Tick>().await;
    q.start().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let tok = token(pool, "woken-outer");
    let (q2, t2) = (q.clone(), tok.clone());
    rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            rustango::sql::atomic(&other.clone(), move |_| {
                Box::pin(async move {
                    q2.dispatch(&Tick { token: t2 }).await.expect("dispatch");
                    Ok::<_, rustango::sql::ExecError>(())
                })
            })
            .await?;
            // The worker woken now would find nothing and sleep out the poll.
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok::<_, rustango::sql::ExecError>(())
        })
    })
    .await
    .expect("commit");
    wait_for("the woken worker", || counts(&tok).1 == 1).await;
    q.shutdown().await;
}

async fn a_heartbeat_keeps_a_long_job_leased(pool: &Pool) {
    let slow = token(pool, "heartbeat");
    let q = queue(pool, 2, Duration::from_millis(100)).await;
    q.dispatch(&Slow {
        token: slow.clone(),
        first_ms: 1500,
        later_ms: 1500,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the run to start", || counts(&slow).0 == 1).await;
    // A reclaim sweep far shorter than the job, but longer than the heartbeat.
    while counts(&slow).1 == 0 {
        PgJobQueue::reclaim_stuck_jobs(pool, Duration::from_millis(500))
            .await
            .expect("reclaim");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    q.shutdown().await;
    assert_eq!(counts(&slow).0, 1, "ran once");
}

/// A reclaim sweep beside busy heartbeats never fails on a lock cycle.
async fn a_reclaim_beside_heartbeats_does_not_fail(pool: &Pool) {
    let tok = token(pool, "reclaim_storm");
    // Beats far shorter than the threshold, as the reclaim floor demands.
    let q = queue(pool, 3, Duration::from_millis(50)).await;
    for _ in 0..3 {
        q.dispatch(&Slow {
            token: tok.clone(),
            first_ms: 3000,
            later_ms: 3000,
        })
        .await
        .unwrap();
    }
    q.start().await;
    wait_for("the runs to start", || counts(&tok).0 == 3).await;
    let mut sweeps = 0;
    while counts(&tok).1 < 3 {
        PgJobQueue::reclaim_stuck_jobs(pool, Duration::from_secs(3))
            .await
            .unwrap_or_else(|e| panic!("sweep {sweeps} failed: {e}"));
        sweeps += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    q.shutdown().await;
    assert_eq!(counts(&tok).0, 3, "each ran once");
}

async fn a_lost_lease_does_not_finish_the_new_holders_row(pool: &Pool) {
    let slow = token(pool, "lease");
    let q = queue(pool, 2, Duration::from_secs(60)).await;
    q.dispatch(&Slow {
        token: slow.clone(),
        first_ms: 600,
        later_ms: 4000,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the first run", || counts(&slow).0 == 1).await;
    let reclaimed = PgJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO)
        .await
        .expect("reclaim");
    assert_eq!(reclaimed, 1);
    wait_for("the second run", || counts(&slow).0 == 2).await;
    wait_for("the first run to finish", || counts(&slow).1 == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let d = pool.dialect();
    let sql = format!(
        "SELECT COUNT(*) FROM rustango_jobs WHERE locked_by IS NOT NULL AND attempt = {}",
        d.placeholder(1)
    );
    let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, vec![SqlValue::I32(2)], pool)
        .await
        .expect("row");
    assert_eq!(rows[0].0, 1, "still leased to the second run");
    q.shutdown().await;
}

/// A row this queue has no handler for goes straight back, unlocked and
/// uncharged, and is not picked again; the jobs behind it run.
async fn a_job_without_a_handler_spends_no_attempts(pool: &Pool) {
    let tok = token(pool, "behind-orphan");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    // Enqueued by a producer whose worker runs elsewhere.
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&Orphan)
        .await
        .unwrap();
    q.dispatch(&Tick { token: tok.clone() }).await.unwrap();
    q.start().await;
    wait_for("the job behind it", || counts(&tok).1 == 1).await;
    wait_row(pool, (0, false)).await;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(the_row(pool).await, (0, false), "picked again");
    }
    q.shutdown().await;
}

/// Two names that differ only in case, which MySQL's collation compares as
/// equal; a queue may know one and not the other.
#[derive(Serialize, Deserialize)]
struct Lower;
#[derive(Serialize, Deserialize)]
struct Upper;

impl Job for Lower {
    const NAME: &'static str = "tri1843:case";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

impl Job for Upper {
    const NAME: &'static str = "tri1843:CASE";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Rows handed back reach a queue with the handler at once, first run
/// first, and this queue too once it registers one. Two unknown names on a
/// named queue, so every bind of the pickup has its place.
async fn a_job_without_a_handler_is_left_to_a_queue_with_one(pool: &Pool) {
    let named = |workers| {
        PgJobQueue::with_workers(pool.clone(), workers)
            .queue_name("shared")
            .poll_interval(Duration::from_millis(20))
    };
    let ran: Arc<Mutex<Vec<(&str, u32)>>> = Arc::default();
    let note = |who: &'static str| {
        let ran = ran.clone();
        move |ctx: &JobCtx| ran.lock().unwrap().push((who, ctx.attempt()))
    };
    let producer = named(0).allow_unregistered_dispatch();
    producer.dispatch(&Orphan).await.unwrap();
    producer.dispatch(&Lower).await.unwrap();
    let (old, new) = (named(1), named(1));
    let seen = note("old:upper");
    old.register_with(move |_: Upper, ctx: JobCtx| {
        seen(&ctx);
        async { Ok(()) }
    })
    .await;
    old.start().await;
    // Runs only after both unknown rows were picked and handed back.
    producer.dispatch(&Upper).await.unwrap();
    wait_for("the known job", || ran.lock().unwrap().len() == 1).await;
    wait_row(pool, (0, false)).await;
    // Now with both names left out: the same letters in another case still run.
    producer.dispatch(&Upper).await.unwrap();
    wait_for("the known job again", || ran.lock().unwrap().len() == 2).await;

    let seen = note("new:orphan");
    new.register_with(move |_: Orphan, ctx: JobCtx| {
        seen(&ctx);
        async { Ok(()) }
    })
    .await;
    new.start().await;
    wait_for("the queue with the handler", || {
        ran.lock().unwrap().contains(&("new:orphan", 1))
    })
    .await;
    let seen = note("old:lower");
    old.register_with(move |_: Lower, ctx: JobCtx| {
        seen(&ctx);
        async { Ok(()) }
    })
    .await;
    wait_for("the handler registered later", || {
        ran.lock().unwrap().contains(&("old:lower", 1))
    })
    .await;
    old.shutdown().await;
    new.shutdown().await;
    assert_eq!(job_rows(pool).await, 0);
}

/// A queue refuses a job type it has no handler for, unless it is a
/// producer that opted out; the refused one leaves no row.
async fn an_unregistered_dispatch_is_refused_unless_allowed(pool: &Pool) {
    let q = PgJobQueue::with_workers(pool.clone(), 0);
    let err = q.dispatch(&Orphan).await.unwrap_err();
    assert!(
        matches!(&err, JobError::Queue(m) if m.contains(Orphan::NAME)),
        "{err:?}"
    );
    assert_eq!(job_rows(pool).await, 0, "a refused dispatch wrote a row");
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&Orphan)
        .await
        .expect("a producer may enqueue for another process");
    assert_eq!(job_rows(pool).await, 1);
}

async fn a_lost_lease_fires_no_dead_letter(pool: &Pool) {
    let tok = token(pool, "lost_dl");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let dead = dead_letters(&q).await;
    q.dispatch(&FailFirst {
        token: tok.clone(),
        first_ms: 600,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the first run", || counts(&tok).0 == 1).await;
    PgJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO)
        .await
        .expect("reclaim");
    wait_for("the rerun to finish", || counts(&tok).1 == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    q.shutdown().await;
    assert!(
        dead.lock().unwrap().is_empty(),
        "the lost run is not dead-lettered"
    );
    assert_eq!(job_rows(pool).await, 0, "the rerun finished it");
}

async fn shutdown_releases_an_aborted_job(pool: &Pool) {
    let tok = token(pool, "abort");
    let q = queue(pool, 1, Duration::from_secs(60))
        .await
        .shutdown_grace(Duration::from_millis(200));
    q.dispatch(&Slow {
        token: tok.clone(),
        first_ms: 30_000,
        later_ms: 0,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the run to start", || counts(&tok).0 == 1).await;
    let began = Instant::now();
    q.shutdown().await;
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "shutdown_grace bounds the wait: {:?}",
        began.elapsed()
    );
    assert_eq!(
        the_row(pool).await,
        (1, false),
        "unlocked for the next worker"
    );
}

/// A row a killed worker left locked runs again while the queue
/// runs; before, only a sweep at exit freed it.
async fn a_dead_workers_row_is_reclaimed_while_running(pool: &Pool) {
    let (own, _dir) = short_wait(pool).await;
    let pool = &own;
    let tick = token(pool, "dead_worker");
    let q = queue(pool, 1, Duration::from_millis(20))
        .await
        .reclaim_stuck_after(Duration::from_millis(200));
    q.dispatch(&Tick {
        token: tick.clone(),
    })
    .await
    .unwrap();
    let sql = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'dead:w0'",
        pool.dialect().placeholder(1)
    );
    rustango::sql::raw_execute_pool(&sql, vec![SqlValue::DateTime(chrono::Utc::now())], pool)
        .await
        .expect("lock as a dead worker");
    q.start().await;
    wait_for("the reclaimed job", || counts(&tick).1 == 1).await;
    q.shutdown().await;
}

/// The first sweep runs at `start`: the next one is a minute away.
async fn a_dead_workers_row_is_reclaimed_at_boot(pool: &Pool) {
    let tick = token(pool, "boot_reclaim");
    let q = queue(pool, 1, Duration::from_millis(20))
        .await
        .reclaim_stuck_after(Duration::from_secs(3600));
    q.dispatch(&Tick {
        token: tick.clone(),
    })
    .await
    .unwrap();
    let sql = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'dead:w0'",
        pool.dialect().placeholder(1)
    );
    let two_hours_ago = chrono::Utc::now() - chrono::Duration::hours(2);
    rustango::sql::raw_execute_pool(&sql, vec![SqlValue::DateTime(two_hours_ago)], pool)
        .await
        .expect("lock as a dead worker");
    q.start().await;
    wait_for("the job reclaimed at boot", || counts(&tick).1 == 1).await;
    q.shutdown().await;
}

/// A queue reclaims by default; `no_reclaim` leaves a stale row locked.
async fn a_default_queue_reclaims_a_stale_row(pool: &Pool) {
    let sql = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'dead:w0'",
        pool.dialect().placeholder(1)
    );
    let stale = || {
        vec![SqlValue::DateTime(
            chrono::Utc::now() - chrono::Duration::hours(1),
        )]
    };
    let tick = token(pool, "default_reclaim");
    let q = queue(pool, 1, Duration::from_secs(10)).await.no_reclaim();
    q.dispatch(&Tick {
        token: tick.clone(),
    })
    .await
    .unwrap();
    rustango::sql::raw_execute_pool(&sql, stale(), pool)
        .await
        .expect("lock as a dead worker");
    q.start().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    q.shutdown().await;
    assert_eq!(counts(&tick).1, 0, "reclaimed with no_reclaim");

    let q = queue(pool, 1, Duration::from_secs(10)).await;
    q.start().await;
    wait_for("the job reclaimed by default", || counts(&tick).1 == 1).await;
    q.shutdown().await;
}

/// A queue with a short heartbeat sweeps only its own rows: a row another
/// queue on the table holds stays locked, named or unnamed.
async fn a_sweep_leaves_another_queues_rows_alone(pool: &Pool) {
    let lock = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'other:w0'",
        pool.dialect().placeholder(1)
    );
    for (sweeper, holder) in [(None, Some("b")), (Some("a"), None)] {
        rustango::sql::raw_execute_pool("DELETE FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("clear");
        let mut other = queue(pool, 1, Duration::from_secs(60)).await;
        if let Some(name) = holder {
            other = other.queue_name(name);
        }
        other
            .dispatch(&Tick {
                token: token(pool, "other_queue"),
            })
            .await
            .unwrap();
        rustango::sql::raw_execute_pool(&lock, vec![SqlValue::DateTime(chrono::Utc::now())], pool)
            .await
            .expect("lock as the other queue");
        let mut q = queue(pool, 1, Duration::from_millis(10))
            .await
            .reclaim_stuck_after(Duration::from_millis(50));
        if let Some(name) = sweeper {
            q = q.queue_name(name);
        }
        q.start().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        q.shutdown().await;
        let locked: Vec<(i64,)> = rustango::sql::raw_query_pool(
            "SELECT COUNT(locked_by) FROM rustango_jobs",
            Vec::new(),
            pool,
        )
        .await
        .expect("count");
        assert_eq!(locked[0].0, 1, "{sweeper:?} reclaimed a row of {holder:?}");
    }
}

/// A dead worker's limit seat in a queue nobody runs any more is freed, so
/// the key's next job runs; a seat two minutes old may be live and is kept.
async fn a_dead_seat_of_a_dropped_queue_is_freed(pool: &Pool) {
    let limit = || Dispatch::now().limit(JobLimit::new("smtp", NonZeroU32::MIN).unwrap());
    let lock = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'dead:w0'",
        pool.dialect().placeholder(1)
    );
    for (minutes, freed) in [(60, true), (2, false)] {
        rustango::sql::raw_execute_pool("DELETE FROM rustango_jobs", Vec::new(), pool)
            .await
            .expect("clear");
        let dropped = queue(pool, 1, Duration::from_secs(10)).await;
        let held = Tick {
            token: token(pool, "dropped_queue"),
        };
        let dropped = dropped.queue_name("before");
        dropped.enqueue(&held, limit()).await.unwrap();
        let since = chrono::Utc::now() - chrono::Duration::minutes(minutes);
        rustango::sql::raw_execute_pool(&lock, vec![SqlValue::DateTime(since)], pool)
            .await
            .expect("lock as a dead worker");
        let next = token(pool, &format!("renamed_queue_{minutes}"));
        let q = queue(pool, 1, Duration::from_millis(10))
            .await
            .reclaim_stuck_after(Duration::from_millis(50))
            .queue_name("after");
        let tick = Tick {
            token: next.clone(),
        };
        q.enqueue(&tick, limit()).await.unwrap();
        q.start().await;
        if freed {
            wait_for("the job behind a dead seat", || counts(&next).1 == 1).await;
        } else {
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert_eq!(counts(&next).1, 0, "a live seat was taken away");
        }
        q.shutdown().await;
    }
}

/// Runs once at most, so a lost claim that spent its attempt shows.
#[derive(Serialize, Deserialize)]
struct Once {
    token: String,
}

impl Job for Once {
    const NAME: &'static str = "tri:once";
    const MAX_ATTEMPTS: u32 = 1;
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        finish(&self.token);
        Ok(())
    }
}

/// Workers whose claims wait on a silent database run new jobs once it is
/// back, without a restart.
async fn a_silent_database_does_not_keep_the_workers(pool: &Pool) {
    let Some((link, far)) = silent_link::to(pool).await else {
        return;
    };
    // One connection per worker, so each claim meets the silence on an open one.
    let mut warm = Vec::new();
    for _ in 0..4 {
        warm.push(far.acquire().await.expect("a connection"));
    }
    drop(warm);
    let q = queue(&far, 4, Duration::from_secs(10)).await;
    q.start().await;
    let before = token(pool, "before_silence");
    let tick = |token: &str| Tick {
        token: token.to_owned(),
    };
    let near = queue(pool, 1, Duration::from_secs(10)).await;
    near.dispatch(&tick(&before)).await.unwrap();
    wait_for("a job over the link", || counts(&before).1 == 1).await;

    link.go_silent();
    // Every worker is in a claim by now.
    tokio::time::sleep(Duration::from_secs(1)).await;
    link.come_back();
    let after = token(pool, "after_silence");
    near.dispatch(&tick(&after)).await.unwrap();
    wait_long("a job after the silence", || counts(&after).1 == 1).await;
    q.shutdown().await;
    assert_eq!(counts(&after), (1, 1), "ran once");
}

/// A claim that took the job but whose answer got lost gives it back with its
/// attempt, long before a reclaim.
async fn a_claim_without_an_answer_is_given_back(pool: &Pool) {
    let Some((link, far)) = silent_link::to(pool).await else {
        return;
    };
    let q = queue(&far, 1, Duration::from_secs(10)).await;
    q.register::<Once>().await;
    let near = queue(pool, 1, Duration::from_secs(10)).await;
    near.register::<Once>().await;
    let once = token(pool, "unanswered_claim");
    // MySQL sends the row before its commit: there the commit's answer goes.
    link.lose_the_claim_of(&once, pool.dialect().kind() == DialectKind::Mysql);
    near.dispatch(&Once {
        token: once.clone(),
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the lost answer", || link.lost()).await;
    let held: Vec<(i64,)> = rustango::sql::raw_query_pool(
        "SELECT COUNT(*) FROM rustango_jobs WHERE locked_at IS NOT NULL",
        Vec::new(),
        pool,
    )
    .await
    .expect("held");
    assert_eq!(held[0].0, 1, "the claim landed");
    assert_eq!(counts(&once).0, 0, "no worker knows of it");
    wait_long("the job given back", || counts(&once).1 == 1).await;
    q.shutdown().await;
    assert_eq!(counts(&once), (1, 1), "ran once");
    assert_eq!(job_rows(pool).await, 0, "and is done");
}

/// [`wait_for`], past a claim's time limit.
async fn wait_long(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A TCP link to the test database that can go silent and stay open.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, unused_imports)
)]
mod silent_link {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use rustango::sql::Pool;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    #[derive(Default)]
    struct Lose {
        token: Vec<u8>,
        next_answer: bool,
        done: bool,
    }

    pub struct Link {
        silent: watch::Sender<bool>,
        lose: Arc<Mutex<Option<Lose>>>,
    }

    impl Link {
        /// Nothing passes any more; open connections stay so for good.
        pub fn go_silent(&self) {
            self.silent.send_replace(true);
        }

        /// New connections pass again.
        pub fn come_back(&self) {
            self.silent.send_replace(false);
        }

        /// Lose the answer that holds `token`, or the one after it, and all
        /// later ones on that connection. Once.
        pub fn lose_the_claim_of(&self, token: &str, next_answer: bool) {
            *self.lose.lock().unwrap() = Some(Lose {
                token: token.as_bytes().to_vec(),
                next_answer,
                done: false,
            });
        }

        pub fn lost(&self) -> bool {
            self.lose.lock().unwrap().as_ref().is_some_and(|l| l.done)
        }
    }

    /// SQLite has no link that could go silent.
    #[cfg(not(any(feature = "postgres", feature = "mysql")))]
    pub async fn to(_: &Pool) -> Option<(Link, Pool)> {
        None
    }

    /// A link to `pool`'s database, without TLS as it reads the answers, and a
    /// pool over it; `None` on SQLite.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub async fn to(pool: &Pool) -> Option<(Link, Pool)> {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let wait = Duration::from_secs(1);
        let (server, far) = match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => {
                let to = (*p.connect_options()).clone();
                let server = (to.get_host().to_owned(), to.get_port());
                let options = rustango::sql::PgPoolOptions::new().acquire_timeout(wait);
                let far = options.connect_lazy_with(
                    to.ssl_mode(sqlx::postgres::PgSslMode::Disable)
                        .host("127.0.0.1")
                        .port(port),
                );
                (server, Pool::Postgres(far))
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => {
                let to = (*p.connect_options()).clone();
                let server = (to.get_host().to_owned(), to.get_port());
                let options = rustango::sql::MySqlPoolOptions::new().acquire_timeout(wait);
                let far = options.connect_lazy_with(
                    to.ssl_mode(sqlx::mysql::MySqlSslMode::Disabled)
                        .host("127.0.0.1")
                        .port(port),
                );
                (server, Pool::Mysql(far))
            }
            #[allow(unreachable_patterns)]
            _ => return None,
        };
        let (silent, seen) = watch::channel(false);
        let lose = Arc::new(Mutex::new(None));
        let link = Link {
            silent,
            lose: Arc::clone(&lose),
        };
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect((server.0.as_str(), server.1));
                let (seen, lose) = (seen.clone(), Arc::clone(&lose));
                let server = server.await.expect("the test database");
                tokio::spawn(connection(client, server, seen, lose));
            }
        });
        Some((link, far))
    }

    async fn connection(
        mut client: TcpStream,
        mut server: TcpStream,
        mut silent: watch::Receiver<bool>,
        lose: Arc<Mutex<Option<Lose>>>,
    ) {
        let (from_client, to_client) = client.split();
        let (from_server, to_server) = server.split();
        let (mut found, mut lost) = (false, false);
        let answers = |answer: &[u8]| {
            lost = lost || loses(&lose, answer, &mut found);
            !lost
        };
        tokio::select! {
            // The client left: the server sees it too.
            () = pass(from_client, to_server, |_| true) => return,
            () = pass(from_server, to_client, answers) => return,
            _ = silent.wait_for(|silent| *silent) => {}
        }
        // Open, and nobody reads or writes it again.
        std::future::pending::<()>().await;
    }

    /// Whether `answer` is the one to lose; `found` once the token was seen.
    fn loses(lose: &Mutex<Option<Lose>>, answer: &[u8], found: &mut bool) -> bool {
        let mut lose = lose.lock().unwrap();
        let Some(lose) = lose.as_mut().filter(|l| !l.done) else {
            return false;
        };
        let here = answer.windows(lose.token.len()).any(|w| w == lose.token);
        lose.done = *found || (here && !lose.next_answer);
        *found |= here;
        lose.done
    }

    async fn pass(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        mut passes: impl FnMut(&[u8]) -> bool,
    ) {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = from.read(&mut buffer).await {
            if passes(&buffer[..n]) && to.write_all(&buffer[..n]).await.is_err() {
                return;
            }
        }
    }
}

/// A threshold of five heartbeats leaves a live long job alone.
async fn the_sweep_does_not_reclaim_a_live_job(pool: &Pool) {
    let slow = token(pool, "sweep_live");
    let q = queue(pool, 2, Duration::from_millis(100))
        .await
        .reclaim_stuck_after(Duration::from_millis(500));
    q.dispatch(&Slow {
        token: slow.clone(),
        first_ms: 1200,
        later_ms: 1200,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the run to finish", || counts(&slow).1 == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    q.shutdown().await;
    assert_eq!(counts(&slow).0, 1, "ran once");
}

/// `start` after `shutdown` runs jobs again.
async fn start_after_shutdown_runs_jobs(pool: &Pool) {
    let tick = token(pool, "restart");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.start().await;
    q.shutdown().await;
    q.start().await;
    q.dispatch(&Tick {
        token: tick.clone(),
    })
    .await
    .unwrap();
    wait_for("the job after a restart", || counts(&tick).1 == 1).await;
    q.shutdown().await;
}

/// A queue dropped without `shutdown` stops its workers instead of
/// spinning on the closed stop signal.
async fn a_dropped_queue_stops_its_workers(pool: &Pool) {
    let tick = token(pool, "dropped");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.start().await;
    drop(q);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let idle = queue(pool, 0, Duration::from_secs(60)).await;
    idle.dispatch(&Tick {
        token: tick.clone(),
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(counts(&tick), (0, 0), "no worker left to run it");
    assert_eq!(the_row(pool).await, (0, false), "nor to lock it");
}

/// Every run's `(id, attempt)` per token.
fn ctx_runs() -> &'static Mutex<HashMap<String, Vec<(String, u32)>>> {
    static R: OnceLock<Mutex<HashMap<String, Vec<(String, u32)>>>> = OnceLock::new();
    R.get_or_init(Mutex::default)
}

fn ctx_seen(token: &str) -> Vec<(String, u32)> {
    ctx_runs()
        .lock()
        .unwrap()
        .get(token)
        .cloned()
        .unwrap_or_default()
}

/// Records its context; fails its first run.
#[derive(Serialize, Deserialize)]
struct CtxProbe {
    token: String,
}

impl Job for CtxProbe {
    const NAME: &'static str = "tri:ctx_probe";
    fn retry_backoff(_: u32) -> Duration {
        Duration::ZERO
    }
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let run = (ctx.id().to_string(), ctx.attempt());
        ctx_runs()
            .lock()
            .unwrap()
            .entry(self.token.clone())
            .or_default()
            .push(run);
        if ctx.attempt() == 1 {
            return Err(JobError::Retryable("once more".into()));
        }
        Ok(())
    }
}

/// A retry sees the first run's job id and the next attempt number.
async fn a_retry_keeps_the_job_id_and_counts_the_attempt(pool: &Pool) {
    let (a, b) = (token(pool, "ctx_a"), token(pool, "ctx_b"));
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<CtxProbe>().await;
    q.dispatch(&CtxProbe { token: a.clone() }).await.unwrap();
    q.dispatch(&CtxProbe { token: b.clone() }).await.unwrap();
    q.start().await;
    wait_for("both retries", || {
        ctx_seen(&a).len() == 2 && ctx_seen(&b).len() == 2
    })
    .await;
    q.shutdown().await;
    let (a, b) = (ctx_seen(&a), ctx_seen(&b));
    assert_eq!(a[0].0, a[1].0, "same id on the retry");
    assert_eq!((a[0].1, a[1].1), (1, 2));
    assert_ne!(a[0].0, b[0].0, "each job has its own id");
    assert_eq!(job_rows(pool).await, 0);
}

/// `(id, idempotency key)` of each tenant's run, per token.
fn keys() -> &'static Mutex<HashMap<String, (String, String)>> {
    static K: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
    K.get_or_init(Mutex::default)
}

/// Records its id and its key under `tenant`.
#[derive(Serialize, Deserialize)]
struct KeyProbe {
    token: String,
    tenant: String,
}

impl Job for KeyProbe {
    const NAME: &'static str = "tri:key_probe";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let seen = (ctx.id().to_string(), ctx.idempotency_key(&self.tenant));
        keys().lock().unwrap().insert(self.token.clone(), seen);
        Ok(())
    }
}

/// The first job on a fresh table, as a new tenant's queue runs it.
async fn first_job_on_a_fresh_table(pool: &Pool, tenant: &str) -> (String, String) {
    setup(pool).await;
    let tok = token(pool, &format!("key_{tenant}"));
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<KeyProbe>().await;
    let job = KeyProbe {
        token: tok.clone(),
        tenant: tenant.to_owned(),
    };
    q.dispatch(&job).await.unwrap();
    q.start().await;
    wait_for("the key probe", || {
        keys().lock().unwrap().contains_key(&tok)
    })
    .await;
    q.shutdown().await;
    let seen = keys().lock().unwrap()[&tok].clone();
    seen
}

/// Two tenants' first jobs share a row id but not an id or a key.
async fn two_tenants_first_jobs_get_different_keys(pool: &Pool) {
    let (a_id, a_key) = first_job_on_a_fresh_table(pool, "acme").await;
    let (b_id, b_key) = first_job_on_a_fresh_table(pool, "globex").await;
    let row = |id: &str| id.split('-').next().unwrap().to_owned();
    assert_eq!(row(&a_id), row(&b_id), "both are row 1 of a fresh table");
    assert_ne!(a_id, b_id, "a recreated table does not repeat an id");
    assert_ne!(a_key, b_key);
    assert!(a_key.starts_with("acme:"), "{a_key}");
}

/// Waits for the queue to stop, then finishes.
#[derive(Serialize, Deserialize)]
struct UntilStop {
    token: String,
}

impl Job for UntilStop {
    const NAME: &'static str = "tri:until_stop";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        start(&self.token);
        ctx.stopping().await;
        if ctx.is_stopping() {
            finish(&self.token);
        }
        Ok(())
    }
}

/// A named rendezvous between a job and its test.
fn barrier(token: &str, name: &str) -> Arc<tokio::sync::Barrier> {
    static B: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Barrier>>>> = OnceLock::new();
    let mut b = B.get_or_init(Mutex::default).lock().unwrap();
    b.entry(format!("{token}:{name}"))
        .or_insert_with(|| Arc::new(tokio::sync::Barrier::new(2)))
        .clone()
}

/// `(is_stopping, lease_lost)` once `stopping()` resolved, per token.
fn lease_seen() -> &'static Mutex<HashMap<String, (bool, bool)>> {
    static S: OnceLock<Mutex<HashMap<String, (bool, bool)>>> = OnceLock::new();
    S.get_or_init(Mutex::default)
}

/// On its first run, waits for `stopping()` (or ten seconds) and records why.
#[derive(Serialize, Deserialize)]
struct UntilLeaseLost {
    token: String,
}

impl Job for UntilLeaseLost {
    const NAME: &'static str = "tri:until_lease_lost";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        if start(&self.token) > 1 {
            return Ok(());
        }
        barrier(&self.token, "started").wait().await;
        let _ = tokio::time::timeout(Duration::from_secs(10), ctx.stopping()).await;
        let seen = (ctx.is_stopping(), ctx.lease_lost());
        lease_seen()
            .lock()
            .unwrap()
            .insert(self.token.clone(), seen);
        barrier(&self.token, "done").wait().await;
        Ok(())
    }
}

/// A run whose row another worker took is told through `stopping()`.
async fn a_lost_lease_fires_the_stop_signal(pool: &Pool) {
    let tok = token(pool, "lease_stop");
    let q = queue(pool, 1, Duration::from_millis(20)).await;
    q.register::<UntilLeaseLost>().await;
    q.dispatch(&UntilLeaseLost { token: tok.clone() })
        .await
        .unwrap();
    q.start().await;
    let wait = |name: &'static str| {
        let b = barrier(&tok, name);
        async move { tokio::time::timeout(Duration::from_secs(15), b.wait()).await }
    };
    let started = wait("started").await;
    // Handed to another worker, as a sweep then a pickup would: the beats
    // cannot refresh it back, whatever the clocks say.
    let taken = match started {
        Ok(_) => {
            let d = pool.dialect();
            let sql = format!(
                "UPDATE rustango_jobs SET locked_by = 'another-worker' WHERE locked_by IS NOT NULL \
                 AND name = {}",
                d.placeholder(1)
            );
            let name = SqlValue::String(UntilLeaseLost::NAME.to_owned());
            rustango::sql::raw_execute_pool(&sql, vec![name], pool).await
        }
        Err(_) => Ok(0),
    };
    // Asserted only once the job is released, so a failure never hangs.
    let done = wait("done").await;
    q.shutdown().await;
    assert!(started.is_ok(), "the job never started");
    assert_eq!(taken.expect("take the lease"), 1, "rows taken");
    assert!(done.is_ok(), "the job never saw the lease go");
    let seen = lease_seen().lock().unwrap()[&tok];
    assert_eq!(seen, (true, true), "(is_stopping, lease_lost)");
}

/// `shutdown` reaches a running job, which then finishes within the grace.
async fn shutdown_fires_a_running_jobs_stop_signal(pool: &Pool) {
    let tok = token(pool, "until_stop");
    let q = queue(pool, 1, Duration::from_secs(60))
        .await
        .shutdown_grace(Duration::from_secs(10));
    q.register::<UntilStop>().await;
    q.dispatch(&UntilStop { token: tok.clone() }).await.unwrap();
    q.start().await;
    wait_for("the run to start", || counts(&tok).0 == 1).await;
    let began = Instant::now();
    q.shutdown().await;
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "waited out the grace"
    );
    assert_eq!(counts(&tok), (1, 1), "finished on the signal");
    assert_eq!(job_rows(pool).await, 0, "done, not handed back");
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "jobs1229_note", app = "jobs1229", audit(track = "title"))]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
}

/// Pool and seen UTC offset per token: a payload cannot carry a pool.
type NotePools = Mutex<HashMap<String, (Pool, Option<i32>)>>;

fn note_pools() -> &'static NotePools {
    static P: OnceLock<NotePools> = OnceLock::new();
    P.get_or_init(Mutex::default)
}

/// Writes one audited note titled `token`.
#[derive(Serialize, Deserialize)]
struct WriteNote {
    token: String,
}

impl Job for WriteNote {
    const NAME: &'static str = "tri1229:write_note";
    async fn run(&self) -> Result<(), JobError> {
        let offset = rustango::i18n::timezone::current_offset().local_minus_utc();
        let pool = {
            let mut p = note_pools().lock().unwrap();
            let e = p.get_mut(&self.token).expect("pool");
            e.1 = Some(offset);
            e.0.clone()
        };
        let mut note = Note {
            id: rustango::sql::Auto::default(),
            title: self.token.clone(),
        };
        note.insert(&pool)
            .await
            .map_err(|e| JobError::Fatal(e.to_string()))
    }
}

async fn note_setup(pool: &Pool) {
    use rustango::orm::audit::{self, AuditLog};
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
    AuditLog::delete_where("entity_table", "jobs1229_note", pool)
        .await
        .expect("clear audit rows");
}

/// Dispatch a `WriteNote` as `user` in UTC+3, or with no scope at all.
async fn dispatch_note(q: &PgJobQueue, pool: &Pool, tok: &str, user: Option<&str>) {
    use rustango::orm::audit::{with_source, AuditSource};
    note_pools()
        .lock()
        .unwrap()
        .insert(tok.to_owned(), (pool.clone(), None));
    let job = WriteNote {
        token: tok.to_owned(),
    };
    match user {
        Some(id) => {
            let three_h = chrono::FixedOffset::east_opt(3 * 3600).unwrap();
            let source = AuditSource::User { id: id.into() };
            with_source(source, async {
                rustango::i18n::timezone::with_offset(three_h, q.dispatch(&job)).await
            })
            .await
        }
        None => q.dispatch(&job).await,
    }
    .unwrap();
}

/// The audit source and UTC offset the job for `tok` ran with.
async fn ran_as(pool: &Pool, tok: &str) -> (String, i32) {
    use rustango::sql::FetcherPool as _;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for {tok}");
        let notes = Note::objects()
            .filter("title", tok)
            .fetch(pool)
            .await
            .expect("fetch");
        if let Some(note) = notes.first() {
            let pk = note.id.get().expect("pk").to_string();
            let rows = rustango::orm::audit::fetch_for_entity(pool, "jobs1229_note", &pk)
                .await
                .expect("audit rows");
            if let Some(e) = rows.first() {
                let offset = note_pools().lock().unwrap()[tok].1.expect("offset");
                return (e.source.clone(), offset);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A `PgJobQueue` job runs with its enqueuer's audit source and
/// timezone; one enqueued outside any scope stays `system` in UTC.
async fn a_database_job_runs_as_its_enqueuer(pool: &Pool) {
    note_setup(pool).await;
    let (by_user, by_nobody) = (token(pool, "ctx_user"), token(pool, "ctx_nobody"));
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<WriteNote>().await;
    q.start().await;
    dispatch_note(&q, pool, &by_user, Some("42")).await;
    dispatch_note(&q, pool, &by_nobody, None).await;
    let user = ran_as(pool, &by_user).await;
    let nobody = ran_as(pool, &by_nobody).await;
    q.shutdown().await;
    assert_eq!(user, ("user:42".to_owned(), 3 * 3600));
    assert_eq!(nobody, ("system".to_owned(), 0));
}

/// A table without `context` still runs jobs, as `system`;
/// `ensure_table` adds the column and the context then crosses.
async fn an_older_table_gets_the_column_from_ensure_table(pool: &Pool) {
    note_setup(pool).await;
    rustango::sql::raw_execute_pool(
        "ALTER TABLE rustango_jobs DROP COLUMN context",
        Vec::new(),
        pool,
    )
    .await
    .expect("drop the column");
    let (before, after) = (token(pool, "ctx_old"), token(pool, "ctx_ensured"));

    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<WriteNote>().await;
    q.start().await;
    dispatch_note(&q, pool, &before, Some("7")).await;
    let old = ran_as(pool, &before).await;
    q.shutdown().await;
    assert_eq!(old.0, "system", "no column, no context");

    PgJobQueue::ensure_table(pool).await.expect("ensure");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<WriteNote>().await;
    q.start().await;
    dispatch_note(&q, pool, &after, Some("7")).await;
    let ensured = ran_as(pool, &after).await;
    q.shutdown().await;
    assert_eq!(ensured.0, "user:7");
}

/// A `context` column of another type is not used: the job
/// still runs, as `system`, and dispatch does not fail.
async fn a_wrong_typed_context_column_runs_as_system(pool: &Pool) {
    note_setup(pool).await;
    // One connection: another SQLite connection may still parse against
    // the schema from before the DROP.
    let mut tx = rustango::sql::transaction_pool(pool).await.expect("tx");
    for sql in [
        "ALTER TABLE rustango_jobs DROP COLUMN context",
        "ALTER TABLE rustango_jobs ADD COLUMN context INTEGER",
    ] {
        rustango::sql::raw_execute_tx(sql, Vec::new(), &mut tx)
            .await
            .expect(sql);
    }
    tx.commit().await.expect("commit");
    let tok = token(pool, "ctx_wrong_type");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<WriteNote>().await;
    q.start().await;
    dispatch_note(&q, pool, &tok, Some("7")).await;
    let ran = ran_as(pool, &tok).await;
    q.shutdown().await;
    assert_eq!(ran.0, "system");
}

/// Re-running `ensure_table` on a current table takes no
/// lock: a no-op `ADD COLUMN` on PG would wait behind any reader.
async fn ensure_table_does_not_wait_behind_a_reader(pool: &Pool) {
    // A SQLite transaction holds the database's write lock.
    if pool.dialect().kind() == DialectKind::Sqlite {
        return;
    }
    let mut reader = rustango::sql::transaction_pool(pool).await.expect("tx");
    rustango::sql::raw_execute_tx(
        "SELECT COUNT(*) FROM rustango_jobs",
        Vec::new(),
        &mut reader,
    )
    .await
    .expect("read");
    let ensured =
        tokio::time::timeout(Duration::from_secs(3), PgJobQueue::ensure_table(pool)).await;
    reader.rollback().await.expect("rollback");
    ensured
        .expect("ensure_table waited for the reader")
        .expect("ensure");
}

/// A second boot's `ensure_table` does not queue behind an open write: on
/// Postgres `CREATE INDEX IF NOT EXISTS` takes a SHARE lock before it looks.
async fn ensure_table_does_not_wait_behind_a_writer(pool: &Pool) {
    let mut writer = rustango::sql::transaction_pool(pool).await.expect("tx");
    rustango::sql::raw_execute_tx(
        "INSERT INTO rustango_jobs (name, payload, max_attempts) VALUES ('w', '{}', 1)",
        Vec::new(),
        &mut writer,
    )
    .await
    .expect("write");
    let ensured =
        tokio::time::timeout(Duration::from_secs(3), PgJobQueue::ensure_table(pool)).await;
    writer.rollback().await.expect("rollback");
    ensured
        .expect("ensure_table waited for the writer")
        .expect("ensure");
}

/// A job a tenant-A user dispatched records `system` on a write
/// made outside `with_tenant(A)`: the target tenant is unknown there.
async fn a_tenant_bound_job_outside_with_tenant_is_system(pool: &Pool) {
    #[cfg(not(feature = "tenancy"))]
    let _ = pool;
    #[cfg(feature = "tenancy")]
    {
        use rustango::orm::audit::{with_tenant_source, AuditSource};
        note_setup(pool).await;
        let tok = token(pool, "ctx_tenant_a");
        note_pools()
            .lock()
            .unwrap()
            .insert(tok.clone(), (pool.clone(), None));
        let q = queue(pool, 1, Duration::from_secs(60)).await;
        q.register::<WriteNote>().await;
        q.start().await;
        let user = AuditSource::User { id: "42".into() };
        with_tenant_source(user, "a".into(), async {
            q.dispatch(&WriteNote { token: tok.clone() }).await.unwrap();
        })
        .await;
        let ran = ran_as(pool, &tok).await;
        q.shutdown().await;
        assert_eq!(ran.0, "system");
    }
}

#[derive(Serialize, Deserialize)]
struct Routed {
    token: String,
    meant_for: String,
}

impl Job for Routed {
    const NAME: &'static str = "tri1843:routed";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("registered per queue".into()))
    }
}

/// `(token, meant_for, ran_on)` of every routed run.
fn routed_runs() -> &'static Mutex<Vec<(String, String, String)>> {
    static R: OnceLock<Mutex<Vec<(String, String, String)>>> = OnceLock::new();
    R.get_or_init(Mutex::default)
}

/// A queue named `label` (`""` = unnamed) whose `Routed` handler records the run.
async fn routed_queue(pool: &Pool, label: &'static str) -> PgJobQueue {
    let mut q = PgJobQueue::with_workers(pool.clone(), 2).poll_interval(Duration::from_millis(20));
    if !label.is_empty() {
        q = q.queue_name(label);
    }
    q.register_with(move |job: Routed, _ctx| async move {
        routed_runs()
            .lock()
            .unwrap()
            .push((job.token, job.meant_for, label.to_owned()));
        Ok(())
    })
    .await;
    q
}

/// Queues sharing `rustango_jobs` run only their own jobs, even when
/// they register the same job type.
async fn named_queues_run_only_their_own_jobs(pool: &Pool) {
    let tok = token(pool, "routed");
    let queues = [
        routed_queue(pool, "mailer").await,
        routed_queue(pool, "reports").await,
        routed_queue(pool, "").await,
    ];
    let labels = ["mailer", "reports", ""];
    for (q, label) in queues.iter().zip(labels) {
        for _ in 0..10 {
            let job = Routed {
                token: tok.clone(),
                meant_for: label.to_owned(),
            };
            q.dispatch(&job).await.unwrap();
        }
    }
    for q in &queues {
        q.start().await;
    }
    let mine = || {
        routed_runs()
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == tok)
            .cloned()
            .collect::<Vec<_>>()
    };
    wait_for("every routed job", || mine().len() >= 30).await;
    for q in &queues {
        q.shutdown().await;
    }
    let runs = mine();
    assert_eq!(runs.len(), 30, "{runs:?}");
    let strays: Vec<_> = runs.iter().filter(|r| r.1 != r.2).collect();
    assert!(strays.is_empty(), "jobs ran on another queue: {strays:?}");
}

/// Names that differ only in case or accents are different queues, on every
/// database: neither runs nor reclaims the other's jobs.
async fn queue_names_match_exactly(pool: &Pool) {
    let tok = token(pool, "exact_names");
    let owner = routed_queue(pool, "Reports").await;
    for _ in 0..5 {
        let job = Routed {
            token: tok.clone(),
            meant_for: "Reports".to_owned(),
        };
        owner.dispatch(&job).await.unwrap();
    }
    let held = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'gone:w0'",
        pool.dialect().placeholder(1)
    );
    let long_ago = chrono::Utc::now() - chrono::Duration::hours(1);
    rustango::sql::raw_execute_pool(&held, vec![SqlValue::DateTime(long_ago)], pool)
        .await
        .expect("lock as a dead worker");
    let locked = || async {
        let sql = "SELECT COUNT(locked_by) FROM rustango_jobs";
        let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(sql, Vec::new(), pool)
            .await
            .expect("locked");
        rows[0].0
    };
    let near = [
        routed_queue(pool, "reports").await,
        routed_queue(pool, "Réports").await,
    ];
    for q in &near {
        q.start().await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(locked().await, 5, "a near name reclaimed the rows");
    let free = "UPDATE rustango_jobs SET locked_at = NULL, locked_by = NULL";
    rustango::sql::raw_execute_pool(free, Vec::new(), pool)
        .await
        .expect("free");
    tokio::time::sleep(Duration::from_millis(500)).await;
    for q in &near {
        q.shutdown().await;
    }
    let mine = || {
        let runs = routed_runs().lock().unwrap();
        let mine = runs.iter().filter(|r| r.0 == tok);
        mine.map(|r| r.2.clone()).collect::<Vec<_>>()
    };
    assert_eq!(mine(), Vec::<String>::new(), "a near name ran the jobs");
    owner.start().await;
    wait_for("the owner's runs", || mine().len() == 5).await;
    owner.shutdown().await;
    assert!(mine().iter().all(|on| on == "Reports"), "{:?}", mine());
}

/// An older table gets `queue_name` and its pickup index from `ensure_table`.
async fn an_older_table_gets_the_queue_index(pool: &Pool) {
    PgJobQueue::ensure_table(pool).await.expect("ensure");
    let mysql = pool.dialect().kind() == DialectKind::Mysql;
    let drop_idx = if mysql {
        "DROP INDEX `rustango_jobs_queue_idx` ON `rustango_jobs`"
    } else {
        "DROP INDEX rustango_jobs_queue_idx"
    };
    // The split pickup indexes came later and name `queue_name` too.
    let split: &[&str] = if mysql {
        &[]
    } else {
        &[
            "DROP INDEX rustango_jobs_free_idx",
            "DROP INDEX rustango_jobs_limit_idx",
        ]
    };
    let mut tx = rustango::sql::transaction_pool(pool).await.expect("tx");
    let drops = split
        .iter()
        .copied()
        .chain([drop_idx, "ALTER TABLE rustango_jobs DROP COLUMN queue_name"]);
    for sql in drops {
        rustango::sql::raw_execute_tx(sql, Vec::new(), &mut tx)
            .await
            .expect(sql);
    }
    tx.commit().await.expect("commit");
    PgJobQueue::ensure_table(pool).await.expect("ensure");
    let probe = match pool.dialect().kind() {
        DialectKind::Postgres => {
            "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'rustango_jobs_queue_idx'"
        }
        DialectKind::Mysql => {
            "SELECT COUNT(DISTINCT index_name) FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND index_name = 'rustango_jobs_queue_idx'"
        }
        DialectKind::Sqlite => {
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'rustango_jobs_queue_idx'"
        }
        _ => unreachable!("unhandled variant"),
    };
    let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(probe, Vec::new(), pool)
        .await
        .expect("probe");
    assert_eq!(rows[0].0, 1, "no queue index");
}

/// A job scheduled for later waits, and its id cancels it, also once
/// stored as text.
async fn a_scheduled_job_waits_and_can_be_cancelled(pool: &Pool) {
    let tok = token(pool, "scheduled");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let later = chrono::Utc::now() + chrono::Duration::hours(1);
    let id = q
        .dispatch_at(&Tick { token: tok.clone() }, later)
        .await
        .unwrap();
    q.start().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(counts(&tok).0, 0, "ran before its time");
    assert_eq!(rows_due_after(pool, chrono::Duration::minutes(59)).await, 1);
    let stored: JobId = id.to_string().parse().unwrap();
    assert!(q.cancel(&stored).await.unwrap(), "not cancelled");
    assert_eq!(job_rows(pool).await, 0);
    assert!(!q.cancel(&id).await.unwrap(), "cancelled twice");
    q.shutdown().await;
}

/// A delayed job runs once due, under the id `enqueue` returned.
async fn a_delayed_job_runs_under_the_returned_id(pool: &Pool) {
    let tok = token(pool, "delayed");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<CtxProbe>().await;
    let job = CtxProbe { token: tok.clone() };
    let queued = q
        .enqueue(&job, Dispatch::after(Duration::from_millis(800)))
        .await
        .unwrap();
    q.start().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(ctx_seen(&tok).is_empty(), "ran before its delay");
    wait_for("the delayed run", || !ctx_seen(&tok).is_empty()).await;
    q.shutdown().await;
    assert_eq!(ctx_seen(&tok)[0].0, queued.id().as_str());
}

/// A unique key holds while its job is queued; another key or job type
/// does not collide, and a freed key queues again.
async fn a_unique_key_skips_a_second_dispatch(pool: &Pool) {
    let tok = token(pool, "unique");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let key = UniqueKey::new("delete-account:42").unwrap();
    let later = Dispatch::at(chrono::Utc::now() + chrono::Duration::hours(1));
    let tick = Tick { token: tok.clone() };
    let first = q
        .enqueue(&tick, later.clone().unique(key.clone()))
        .await
        .unwrap();
    assert!(matches!(first, Enqueued::Queued(_)), "{first:?}");
    let again = q
        .enqueue(&tick, Dispatch::now().unique(key.clone()))
        .await
        .unwrap();
    assert_eq!(again, Enqueued::Duplicate(first.id().clone()));
    // Case matters on every backend, MySQL's collation included.
    let upper = UniqueKey::new("DELETE-ACCOUNT:42").unwrap();
    assert!(!q
        .enqueue(&tick, later.clone().unique(upper))
        .await
        .unwrap()
        .is_duplicate());
    let slow = Slow {
        token: tok.clone(),
        first_ms: 0,
        later_ms: 0,
    };
    assert!(!q
        .enqueue(&slow, later.clone().unique(key.clone()))
        .await
        .unwrap()
        .is_duplicate());
    assert_eq!(job_rows(pool).await, 3);
    assert!(q.cancel(first.id()).await.unwrap());
    let freed = q.enqueue(&tick, later.unique(key)).await.unwrap();
    assert!(
        matches!(&freed, Enqueued::Queued(id) if id != first.id()),
        "{freed:?}"
    );
}

/// Inside one block, the second dispatch of a key sees the first.
async fn a_unique_key_holds_inside_a_block(pool: &Pool) {
    let q = Arc::new(queue(pool, 1, Duration::from_secs(60)).await);
    let tok = token(pool, "unique-block");
    let (first, second) = rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            let key = UniqueKey::new("once").unwrap();
            let tick = Tick { token: tok };
            let a = q
                .enqueue(&tick, Dispatch::now().unique(key.clone()))
                .await
                .unwrap();
            let b = q.enqueue(&tick, Dispatch::now().unique(key)).await.unwrap();
            Ok::<_, rustango::sql::ExecError>((a, b))
        })
    })
    .await
    .unwrap();
    assert_eq!(second, Enqueued::Duplicate(first.id().clone()));
    assert_eq!(job_rows(pool).await, 1);
}

/// The in-memory queue holds a key from an in-block enqueue: a second one
/// is a duplicate, as on the database queue, and a rollback frees it.
async fn the_memory_queue_holds_a_key_inside_a_block(pool: &Pool) {
    let q = Arc::new(rustango::jobs::InMemoryJobQueue::with_workers(1));
    q.register::<Tick>().await;
    let tick = || Tick {
        token: token(pool, "mem-unique"),
    };
    let key = || Dispatch::now().unique(UniqueKey::new("mem-once").unwrap());
    let (qa, ta, tb) = (q.clone(), tick(), tick());
    let (first, second) = rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            let a = qa.enqueue(&ta, key()).await.unwrap();
            let b = qa.enqueue(&tb, key()).await.unwrap();
            Ok::<_, rustango::sql::ExecError>((a, b))
        })
    })
    .await
    .unwrap();
    assert_eq!(second, Enqueued::Duplicate(first.id().clone()));
    assert!(q.cancel(first.id()).await.unwrap());
    let (qr, tr) = (q.clone(), tick());
    let rolled: Result<(), _> = rustango::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            qr.enqueue(&tr, key()).await.unwrap();
            Err(rustango::sql::ExecError::AtomicAborted)
        })
    })
    .await;
    assert!(rolled.is_err());
    assert!(
        !q.enqueue(&tick(), key()).await.unwrap().is_duplicate(),
        "rollback kept the key"
    );
    // MySQL ignores trailing spaces when it compares; every backend refuses them.
    assert!(UniqueKey::new("mem-once ").is_err() && UniqueKey::new(" mem-once").is_err());
}

/// A job a worker runs is not cancelled, and runs to its end.
async fn a_running_job_cannot_be_cancelled(pool: &Pool) {
    let tok = token(pool, "running");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let job = Slow {
        token: tok.clone(),
        first_ms: 800,
        later_ms: 0,
    };
    let id = q.enqueue(&job, Dispatch::now()).await.unwrap().into_id();
    q.start().await;
    wait_for("the run to start", || counts(&tok).0 == 1).await;
    assert!(!q.cancel(&id).await.unwrap(), "cancelled a running job");
    wait_for("the run to finish", || counts(&tok).1 == 1).await;
    q.shutdown().await;
}

/// `ensure_table` adds `unique_key` to an older table; until then a
/// unique dispatch is refused.
async fn an_older_table_gets_the_unique_column(pool: &Pool) {
    let mysql = pool.dialect().kind() == DialectKind::Mysql;
    let drop_idx = if mysql {
        "DROP INDEX `rustango_jobs_unique_idx` ON `rustango_jobs`"
    } else {
        "DROP INDEX rustango_jobs_unique_idx"
    };
    for sql in [drop_idx, "ALTER TABLE rustango_jobs DROP COLUMN unique_key"] {
        rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
            .await
            .expect(sql);
    }
    let tick = Tick {
        token: token(pool, "old-unique"),
    };
    let unique = || Dispatch::now().unique(UniqueKey::new("k").unwrap());
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let err = q.enqueue(&tick, unique()).await.unwrap_err();
    assert!(err.to_string().contains("unique_key"), "{err}");
    PgJobQueue::ensure_table(pool).await.expect("ensure");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.enqueue(&tick, unique()).await.expect("unique dispatch");
    assert!(q.enqueue(&tick, unique()).await.unwrap().is_duplicate());
}

/// A database that fails is `Store` from `cancel` as from `enqueue`.
async fn a_failed_cancel_is_a_store_error(pool: &Pool) {
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let job = Tick {
        token: token(pool, "cancel_store"),
    };
    let queued = q.enqueue(&job, Dispatch::now()).await.expect("enqueue");
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs").await;
    let got = q.cancel(queued.id()).await;
    assert!(matches!(got, Err(JobError::Store(_))), "{got:?}");
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        a_failed_cancel_is_a_store_error,
        a_dispatch_under_another_pools_block_wakes_after_its_own_commit,
        ensure_table_does_not_wait_behind_a_reader,
        ensure_table_does_not_wait_behind_a_writer,
        a_wrong_typed_context_column_runs_as_system,
        a_tenant_bound_job_outside_with_tenant_is_system,
        a_database_job_runs_as_its_enqueuer,
        an_older_table_gets_the_column_from_ensure_table,
        a_panicking_job_keeps_the_worker,
        attempt_counts_at_pickup,
        a_row_out_of_attempts_is_dead_lettered_not_run,
        a_dead_workers_row_is_reclaimed_while_running,
        a_dead_workers_row_is_reclaimed_at_boot,
        a_dead_seat_of_a_dropped_queue_is_freed,
        a_silent_database_does_not_keep_the_workers,
        a_claim_without_an_answer_is_given_back,
        the_sweep_does_not_reclaim_a_live_job,
        a_heartbeat_keeps_a_long_job_leased,
        a_reclaim_beside_heartbeats_does_not_fail,
        a_lost_lease_does_not_finish_the_new_holders_row,
        a_job_without_a_handler_spends_no_attempts,
        a_job_without_a_handler_is_left_to_a_queue_with_one,
        an_unregistered_dispatch_is_refused_unless_allowed,
        a_lost_lease_fires_no_dead_letter,
        shutdown_releases_an_aborted_job,
        start_after_shutdown_runs_jobs,
        a_dropped_queue_stops_its_workers,
        zero_max_attempts_runs_once,
        a_jobs_backoff_hook_sets_its_retry_time,
        a_jobs_payload_sets_its_cap_and_wait,
        a_retry_after_sets_a_webhooks_retry_time,
        a_long_error_is_stored_cut,
        a_db_queue_sends_with_its_registered_mailer,
        a_dispatch_rolls_back_with_its_atomic_block,
        a_dispatch_after_a_write_commits_with_its_block,
        an_undecodable_payload_is_retried,
        a_dispatch_in_a_block_wakes_the_worker_after_commit,
        named_queues_run_only_their_own_jobs,
        queue_names_match_exactly,
        an_older_table_gets_the_queue_index,
        a_retry_keeps_the_job_id_and_counts_the_attempt,
        shutdown_fires_a_running_jobs_stop_signal,
        a_lost_lease_fires_the_stop_signal,
        two_tenants_first_jobs_get_different_keys,
        a_scheduled_job_waits_and_can_be_cancelled,
        a_delayed_job_runs_under_the_returned_id,
        a_unique_key_skips_a_second_dispatch,
        a_unique_key_holds_inside_a_block,
        the_memory_queue_holds_a_key_inside_a_block,
        a_running_job_cannot_be_cancelled,
        an_older_table_gets_the_unique_column,
        a_first_dispatch_in_a_block_needs_no_second_connection,
        a_dead_job_is_kept_whatever_its_callback_does,
        a_dead_job_that_cannot_be_kept_stays_queued,
        a_default_queue_reclaims_a_stale_row,
        a_sweep_leaves_another_queues_rows_alone,
        a_fatal_job_that_cannot_be_kept_does_not_run_again,
        a_slow_dead_letter_is_not_run_twice,
        a_slow_attempt_spend_is_not_run_twice,
        a_timed_out_holder_read_leaves_the_block_usable,
        a_queue_without_the_failed_table_is_refused,
        a_failed_finish_is_written_again,
        a_failed_retry_write_is_written_again,
        a_failed_dead_letter_is_written_again,
        a_finish_tried_again_leaves_a_lost_row_alone,
        a_job_id_tells_where_its_job_stands,
        two_tenants_keep_their_jobs_apart,
    ],
}

/// A second, one-connection pool on the same database.
async fn one_conn(pool: &Pool) -> Pool {
    let wait = Duration::from_secs(3);
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(wait)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::MySqlPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(wait)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => Pool::Sqlite(
            rustango::sql::SqlitePoolOptions::new()
                .max_connections(1)
                .acquire_timeout(wait)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        _ => unreachable!("unhandled variant"),
    }
}

/// The first dispatch, inside a block on a one-connection pool, reads the
/// table's columns on the block's connection: no wait, and the job keeps
/// its enqueuer's context.
async fn a_first_dispatch_in_a_block_needs_no_second_connection(pool: &Pool) {
    use rustango::orm::audit::{with_source, AuditSource};
    let one = one_conn(pool).await;
    // Never started: `start` would read the columns first.
    let q = Arc::new(queue(&one, 1, Duration::from_secs(60)).await);
    let tok = token(pool, "one-conn");
    let started = Instant::now();
    let source = AuditSource::User { id: "9".into() };
    let block = rustango::sql::atomic(&one, move |_tx| {
        Box::pin(async move {
            q.dispatch(&Tick { token: tok }).await.expect("dispatch");
            Ok::<_, rustango::sql::ExecError>(())
        })
    });
    tokio::time::timeout(Duration::from_secs(20), with_source(source, block))
        .await
        .expect("the dispatch stalled")
        .expect("commit");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited {:?} for a second connection",
        started.elapsed()
    );
    let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(
        "SELECT COUNT(*) FROM rustango_jobs WHERE context IS NOT NULL",
        Vec::new(),
        pool,
    )
    .await
    .expect("count");
    assert_eq!(rows[0].0, 1, "queued without its context");
}

/// Rows in `rustango_jobs_failed`.
async fn failed_rows(pool: &Pool) -> Vec<(String, i32, String)> {
    rustango::sql::raw_query_pool(
        "SELECT name, attempts, error FROM rustango_jobs_failed ORDER BY id",
        Vec::new(),
        pool,
    )
    .await
    .expect("failed rows")
}

/// A dead job moves to `rustango_jobs_failed` though its callback panics,
/// or with none set; `purge_failed_jobs` then removes it.
async fn a_dead_job_is_kept_whatever_its_callback_does(pool: &Pool) {
    for (n, panics) in [(1, true), (2, false)] {
        let q = queue(pool, 1, Duration::from_secs(60)).await;
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        if panics {
            let c = calls.clone();
            q.on_dead_letter(move |dl: JobDeadLetter| {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { assert!(dl.name.is_empty(), "the callback panics") }
            })
            .await;
        }
        let tok = token(pool, &format!("kept-{n}"));
        q.dispatch(&Boom { token: tok }).await.unwrap();
        q.start().await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while failed_rows(pool).await.len() < n {
            assert!(
                Instant::now() < deadline,
                "round {n}: the dead job vanished"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        q.shutdown().await;
        assert_eq!(job_rows(pool).await, 0, "round {n}: still queued");
        if panics {
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }
    let rows = failed_rows(pool).await;
    assert_eq!(rows[0].0, "tri1843:boom");
    assert_eq!(rows[0].1, 1);
    assert!(rows[1].2.contains("boom"), "{}", rows[1].2);
    let purge = |age| PgJobQueue::purge_failed_jobs(pool, age);
    assert_eq!(purge(Duration::from_secs(3600)).await.expect("purge"), 0);
    assert_eq!(purge(Duration::ZERO).await.expect("purge"), 2);
    assert!(failed_rows(pool).await.is_empty());
}

/// With nowhere to keep it, a dead job stays in `rustango_jobs` and no
/// callback fires.
async fn a_dead_job_that_cannot_be_kept_stays_queued(pool: &Pool) {
    let tok = token(pool, "unkept");
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let dead = dead_letters(&q).await;
    // The dispatch reads the tables; the failed one goes after.
    q.dispatch(&Boom { token: tok.clone() }).await.unwrap();
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
    q.start().await;
    wait_for("the run", || counts(&tok).0 == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    q.shutdown().await;
    assert_eq!(job_rows(pool).await, 1, "the dead job vanished");
    assert!(dead.lock().unwrap().is_empty(), "the callback fired");
}

/// Blocks its thread (no `.await`) for `first_ms` on its first run.
#[derive(Serialize, Deserialize)]
struct Blocking {
    token: String,
    first_ms: u64,
}

impl Job for Blocking {
    const NAME: &'static str = "tri:blocking";
    async fn run(&self) -> Result<(), JobError> {
        if start(&self.token) == 1 {
            std::thread::sleep(Duration::from_millis(self.first_ms));
        }
        finish(&self.token);
        Ok(())
    }
}

/// A handler blocking its thread past the reclaim threshold keeps its
/// lease: the heartbeat runs in its own task.
async fn a_blocking_handler_is_not_run_twice(pool: &Pool) {
    let tok = token(pool, "blocking");
    let q = PgJobQueue::with_workers(pool.clone(), 2)
        .poll_interval(Duration::from_millis(20))
        .heartbeat_interval(Duration::from_millis(100));
    q.register::<Blocking>().await;
    // Wakes from outside the runtime, as live traffic does: with every worker
    // idle or blocked, nothing else drives the timers.
    let traffic = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (on, rt) = (traffic.clone(), tokio::runtime::Handle::current());
    let feeder = std::thread::spawn(move || {
        while on.load(std::sync::atomic::Ordering::Relaxed) {
            rt.spawn(async {});
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    q.dispatch(&Blocking {
        token: tok.clone(),
        first_ms: 2000,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the run to start", || counts(&tok).0 == 1).await;
    // Swept from the test's own thread, which no blocked worker can starve.
    let mut reclaimed = 0;
    while counts(&tok).1 == 0 {
        reclaimed += PgJobQueue::reclaim_stuck_jobs(pool, Duration::from_millis(400))
            .await
            .expect("reclaim");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    q.shutdown().await;
    traffic.store(false, std::sync::atomic::Ordering::Relaxed);
    feeder.join().unwrap();
    assert_eq!(reclaimed, 0, "a blocked run lost its lease");
    assert_eq!(counts(&tok).0, 1, "a blocked run was run again");
}

// Multi-thread: a blocked thread must leave others for the heartbeat.
mod multi_thread {
    use super::*;
    // Only the server arms take the live lock.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    use rustango::testkit::matrix::{live_lock, Backend};

    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_a_blocking_handler_is_not_run_twice() {
        let _guard = live_lock().lock().await;
        let Some(pool) = Backend::Postgres.pool().await else {
            eprintln!("DATABASE_URL not set — skipping");
            return;
        };
        setup(&pool).await;
        a_blocking_handler_is_not_run_twice(&pool).await;
    }

    #[cfg(feature = "mysql")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mysql_a_blocking_handler_is_not_run_twice() {
        let _guard = live_lock().lock().await;
        let Some(pool) = Backend::MySql.pool().await else {
            eprintln!("MYSQL_TEST_URL not set — skipping");
            return;
        };
        setup(&pool).await;
        a_blocking_handler_is_not_run_twice(&pool).await;
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_a_blocking_handler_is_not_run_twice() {
        let pool = rustango::testkit::matrix::sqlite_file_pool().await;
        setup(&pool).await;
        a_blocking_handler_is_not_run_twice(&pool).await;
    }
}

/// Takes `table` away as its run ends, so the write after it fails, and
/// puts it back 120 ms later.
#[derive(Serialize, Deserialize)]
struct Outage {
    token: String,
    table: String,
    end: End,
    /// Hand the row to another worker before the table is back.
    lose_lease: bool,
}

/// How the run of an [`Outage`] ends.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
enum End {
    Ok,
    Retry,
    Fatal,
}

impl Job for Outage {
    const NAME: &'static str = "tri:outage";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_secs(3600)
    }
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        if start(&self.token) > 1 {
            return Ok(());
        }
        let pool = ctx.pool().expect("a database queue").clone();
        let away = format!("{}_away", self.table);
        let exec = |pool: Pool, sql: String| async move {
            rustango::sql::raw_execute_pool(&sql, Vec::new(), &pool)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        };
        let hide = format!("ALTER TABLE {} RENAME TO {away}", self.table);
        let show = format!("ALTER TABLE {away} RENAME TO {}", self.table);
        exec(pool.clone(), hide).await;
        let (tok, lose) = (self.token.clone(), self.lose_lease);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            if lose {
                let sql = format!("UPDATE {away} SET locked_by = 'other'");
                exec(pool.clone(), sql).await;
            }
            exec(pool, show).await;
            finish(&tok);
        });
        match self.end {
            End::Ok => Ok(()),
            End::Retry => Err(JobError::Retryable("later".into())),
            End::Fatal => Err(JobError::Fatal("dead".into())),
        }
    }
}

/// Run one [`Outage`] until the table is back and the worker stopped.
async fn run_outage(pool: &Pool, name: &str, table: &str, end: End, lose_lease: bool) -> usize {
    let tok = token(pool, name);
    let away = format!("{table}_away");
    rustango::testkit::matrix::drop_table(pool, &away).await;
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    q.register::<Outage>().await;
    let dead = dead_letters(&q).await;
    q.dispatch(&Outage {
        token: tok.clone(),
        table: table.into(),
        end,
        lose_lease,
    })
    .await
    .unwrap();
    q.start().await;
    wait_for("the table to be back", || counts(&tok).1 == 1).await;
    // Waits for the write in progress, then frees what a stopped worker holds.
    q.shutdown().await;
    assert_eq!(counts(&tok).0, 1, "ran again");
    let calls = dead.lock().unwrap().len();
    calls
}

/// A finished job whose delete failed is deleted by a later try.
async fn a_failed_finish_is_written_again(pool: &Pool) {
    run_outage(pool, "finish_again", "rustango_jobs", End::Ok, false).await;
    assert_eq!(job_rows(pool).await, 0, "a finished job is still queued");
}

/// A failed job whose retry write failed still gets its wait and error.
async fn a_failed_retry_write_is_written_again(pool: &Pool) {
    run_outage(pool, "retry_again", "rustango_jobs", End::Retry, false).await;
    assert_eq!(the_row(pool).await, (1, false));
    let due = rows_due_after(pool, chrono::Duration::minutes(50)).await;
    assert_eq!(due, 1, "the retry time was lost");
}

/// A dead job is kept once the failed table answers again, its callback
/// called once.
async fn a_failed_dead_letter_is_written_again(pool: &Pool) {
    let table = "rustango_jobs_failed";
    let calls = run_outage(pool, "bury_again", table, End::Fatal, false).await;
    assert_eq!(job_rows(pool).await, 0, "the dead job is still queued");
    assert_eq!(failed_rows(pool).await.len(), 1);
    assert_eq!(calls, 1);
}

/// A later try never writes a row another worker holds by then.
async fn a_finish_tried_again_leaves_a_lost_row_alone(pool: &Pool) {
    for (name, end) in [
        ("ok", End::Ok),
        ("retry", End::Retry),
        ("fatal", End::Fatal),
    ] {
        setup(pool).await;
        let name = format!("lost_{name}");
        let calls = run_outage(pool, &name, "rustango_jobs", end, true).await;
        assert_eq!(the_row(pool).await, (1, true), "{name}: not ours to write");
        assert!(failed_rows(pool).await.is_empty(), "{name}");
        assert_eq!(calls, 0, "{name}: the callback fired");
    }
}

/// A stored id finds its job waiting, running, to be tried again or dead; a
/// finished one, and another table's, are nowhere.
async fn a_job_id_tells_where_its_job_stands(pool: &Pool) {
    let q = queue(pool, 4, Duration::from_secs(60)).await;
    let tok = |name: &str| token(pool, &format!("state_{name}"));
    let slow = Slow {
        token: tok("slow"),
        first_ms: 3000,
        later_ms: 0,
    };
    let running = q.enqueue(&slow, Dispatch::now()).await.unwrap().into_id();
    let dead = Boom { token: tok("dead") };
    let dead = q.enqueue(&dead, Dispatch::now()).await.unwrap().into_id();
    let again = SlowRetry {
        token: tok("again"),
    };
    let again = q.enqueue(&again, Dispatch::now()).await.unwrap().into_id();
    let done = Tick { token: tok("done") };
    let done = q.enqueue(&done, Dispatch::now()).await.unwrap().into_id();
    let later = Tick {
        token: tok("later"),
    };
    let hour = Dispatch::after(Duration::from_secs(3600));
    let later = q.enqueue(&later, hour).await.unwrap().into_id();
    // The same row id, queued at another time: a table made again.
    let row = running.as_str().split('-').next().unwrap();
    let other = JobId::from(format!("{row}-1000000"));
    let foreign = JobId::from("not-a-row".to_owned());

    q.start().await;
    wait_for("the running job", || counts(&tok("slow")).0 == 1).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while job_rows(pool).await > 3 {
        assert!(Instant::now() < deadline, "the short jobs never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ids = [&running, &dead, &again, &done, &later, &other, &foreign].map(Clone::clone);
    let deadline = Instant::now() + Duration::from_secs(10);
    let states = loop {
        let states = PgJobQueue::states(pool, &ids).await.expect("states");
        if states.get(&again) != Some(&JobState::Running) {
            break states;
        }
        assert!(Instant::now() < deadline, "the retry was never written");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(states.get(&running), Some(&JobState::Running));
    match states.get(&dead) {
        Some(JobState::Failed {
            attempts: 1, error, ..
        }) => assert!(error.contains("boom")),
        got => panic!("dead: {got:?}"),
    }
    match states.get(&again) {
        Some(JobState::Waiting {
            attempts: 1,
            last_error: Some(why),
            ..
        }) => assert!(why.contains("later"), "{why}"),
        got => panic!("again: {got:?}"),
    }
    match states.get(&later) {
        Some(JobState::Waiting {
            attempts: 0,
            last_error: None,
            ..
        }) => {}
        got => panic!("later: {got:?}"),
    }
    assert_eq!(states.len(), 4, "{states:?}");
    assert!(PgJobQueue::states(pool, &[]).await.unwrap().is_empty());
    q.shutdown().await;
}

/// The job may still run: attempts are left.
async fn may_run(pool: &Pool) -> bool {
    let sql = "SELECT COUNT(*) FROM rustango_jobs WHERE attempt < max_attempts";
    let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(sql, Vec::new(), pool)
        .await
        .expect("attempts left");
    rows[0].0 > 0
}

/// A job that failed fatally and could not be kept is not run again by a
/// reclaim. Kept later, it shows how often it ran and keeps its retry budget.
async fn a_fatal_job_that_cannot_be_kept_does_not_run_again(pool: &Pool) {
    let (own, _dir) = short_wait(pool).await;
    let pool = &own;
    let tok = token(pool, "fatal_unkept");
    let q = queue(pool, 1, Duration::from_millis(10)).await;
    q.dispatch(&FailFirst {
        token: tok.clone(),
        first_ms: 0,
    })
    .await
    .unwrap();
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
    q.start().await;
    // No reclaim yet: a slow runner may take its time to spend the attempts.
    let deadline = Instant::now() + Duration::from_secs(10);
    while may_run(pool).await {
        assert!(Instant::now() < deadline, "the attempts were not spent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    q.shutdown().await;
    // Two pickups that were cut short before they refused the job.
    rustango::sql::raw_execute_pool(
        "UPDATE rustango_jobs SET attempt = attempt + 2",
        Vec::new(),
        pool,
    )
    .await
    .expect("cut-short pickups");
    let q = q.reclaim_stuck_after(Duration::from_millis(50));
    q.start().await;
    // A reclaim freed it, and it was claimed and refused again.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let sql = "SELECT COALESCE(last_error, '') FROM rustango_jobs";
        let rows: Vec<(String,)> = rustango::sql::raw_query_pool(sql, Vec::new(), pool)
            .await
            .expect("last_error");
        if rows[0].0.starts_with("no attempts left") {
            break;
        }
        assert!(Instant::now() < deadline, "no reclaim took the job");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    q.shutdown().await;
    assert_eq!(counts(&tok).0, 1, "a reclaim ran the fatal job again");
    assert_eq!(job_rows(pool).await, 1, "the dead job vanished");

    PgJobQueue::ensure_table(pool).await.expect("ensure");
    let q = queue(pool, 1, Duration::from_millis(10))
        .await
        .reclaim_stuck_after(Duration::from_millis(50));
    let dead = dead_letters(&q).await;
    q.start().await;
    wait_for("the dead letter", || !dead.lock().unwrap().is_empty()).await;
    q.shutdown().await;
    assert_eq!(counts(&tok).0, 1, "a reclaim ran the fatal job again");
    assert_eq!(dead.lock().unwrap()[0].attempts, 1, "the callback's count");
    let sql = "SELECT attempts, COALESCE(budget, max_attempts) FROM rustango_jobs_failed";
    let rows: Vec<(i32, i32)> = rustango::sql::raw_query_pool(sql, Vec::new(), pool)
        .await
        .expect("dead row");
    let budget = i32::try_from(FailFirst::MAX_ATTEMPTS).unwrap();
    assert_eq!(rows, [(1, budget)], "(attempts, the runs a retry gives)");
}

/// Another session holding a lock, until it is freed.
struct Held {
    free: tokio::sync::oneshot::Sender<()>,
    done: tokio::task::JoinHandle<()>,
}

/// Run `take` on a connection of its own, and `give` when freed.
async fn hold(pool: &Pool, take: &'static str, give: &'static str) -> Held {
    use rustango::sql::{sqlx, PoolConn, PooledConn};
    async fn run(conn: &mut PoolConn, sql: &'static str) {
        let done = match conn.conn() {
            #[cfg(feature = "postgres")]
            PooledConn::Postgres(c) => sqlx::raw_sql(sql).execute(&mut **c).await.map(drop),
            #[cfg(feature = "mysql")]
            PooledConn::Mysql(c) => sqlx::raw_sql(sql).execute(&mut **c).await.map(drop),
            #[cfg(feature = "sqlite")]
            PooledConn::Sqlite(c) => sqlx::raw_sql(sql).execute(&mut **c).await.map(drop),
            _ => unreachable!("three backends"),
        };
        done.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut conn = pool.acquire().await.expect("a connection");
    run(&mut conn, take).await;
    let (free, wait) = tokio::sync::oneshot::channel();
    let done = tokio::spawn(async move {
        let _ = wait.await;
        run(&mut conn, give).await;
    });
    Held { free, done }
}

impl Held {
    async fn free(self) {
        let _ = self.free.send(());
        self.done.await.expect("the lock is given back");
    }
}

/// Two workers and a sweep far quicker than the slow endings below: a lease
/// that is not kept meanwhile gives the job to the second worker.
async fn eager(pool: &Pool) -> PgJobQueue {
    queue(pool, 2, Duration::from_millis(20))
        .await
        .reclaim_stuck_after(Duration::from_millis(400))
}

/// A dead letter that waits for a locked table outlasts the reclaim age, and
/// the job still runs once. SQLite locks no single table, so there the move
/// fails and is tried again for 1.3 s.
async fn a_slow_dead_letter_is_not_run_twice(pool: &Pool) {
    use rustango::sql::DialectKind;
    let tok = token(pool, "slow_bury");
    let q = eager(pool).await;
    let job = FailFirst {
        token: tok.clone(),
        first_ms: 0,
    };
    q.dispatch(&job).await.unwrap();
    let lock = match pool.dialect().kind() {
        DialectKind::Postgres => {
            let take = "BEGIN; LOCK TABLE rustango_jobs_failed IN ACCESS EXCLUSIVE MODE";
            Some(hold(pool, take, "ROLLBACK").await)
        }
        DialectKind::Mysql => Some(
            hold(
                pool,
                "LOCK TABLES rustango_jobs_failed WRITE",
                "UNLOCK TABLES",
            )
            .await,
        ),
        _ => {
            rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
            None
        }
    };
    q.start().await;
    wait_for("the first run", || counts(&tok).0 >= 1).await;
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert_eq!(counts(&tok), (1, 1), "a reclaim ran the job again");
    if let Some(lock) = lock {
        assert_eq!(the_row(pool).await, (1, true), "the job changed hands");
        lock.free().await;
        let end = Instant::now() + Duration::from_secs(10);
        while rows_in(pool, "rustango_jobs_failed").await == 0 {
            assert!(Instant::now() < end, "the dead job was not kept");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(job_rows(pool).await, 0);
    }
    q.shutdown().await;
    assert_eq!(counts(&tok), (1, 1), "a reclaim ran the job again");
}

/// The write that spends a dead job's attempts is slow too, and still no
/// reclaim runs the job. PostgreSQL: a trigger of that write sleeps before it
/// locks the row. MySQL: its history row waits for a locked table.
async fn a_slow_attempt_spend_is_not_run_twice(pool: &Pool) {
    use rustango::sql::DialectKind;
    let tok = token(pool, "slow_spend");
    let q = eager(pool).await.run_history(RunHistory::new());
    let job = FailFirst {
        token: tok.clone(),
        first_ms: 0,
    };
    q.dispatch(&job).await.unwrap();
    // The move fails at once, so the spend follows.
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
    let lock = match pool.dialect().kind() {
        DialectKind::Postgres => {
            for sql in [
                "CREATE OR REPLACE FUNCTION rustango_t_slow_spend() RETURNS trigger \
                 LANGUAGE plpgsql AS 'BEGIN PERFORM pg_sleep(1.5); RETURN NULL; END'",
                // Only the spend writes `last_error` here, never a heartbeat,
                // a claim or a reclaim.
                "CREATE TRIGGER slow_spend BEFORE UPDATE OF last_error ON rustango_jobs \
                 FOR EACH STATEMENT EXECUTE FUNCTION rustango_t_slow_spend()",
            ] {
                rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
                    .await
                    .expect(sql);
            }
            None
        }
        DialectKind::Mysql => {
            Some(hold(pool, "LOCK TABLES rustango_job_runs WRITE", "UNLOCK TABLES").await)
        }
        // SQLite's one write lock stops the reclaim as well.
        _ => return,
    };
    q.start().await;
    let end = Instant::now() + Duration::from_secs(20);
    while may_run(pool).await {
        assert!(Instant::now() < end, "the attempts were not spent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(counts(&tok), (1, 1), "a reclaim ran the job again");
    if let Some(lock) = lock {
        lock.free().await;
    }
    q.shutdown().await;
    assert_eq!(job_rows(pool).await, 1, "the dead job vanished");
    if pool.dialect().kind() == DialectKind::Postgres {
        let sql = "DROP FUNCTION rustango_t_slow_spend() CASCADE";
        rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
            .await
            .expect(sql);
    }
}

/// A unique dispatch that gives up waiting for the holder's row fails alone:
/// the caller's block still writes and commits.
async fn a_timed_out_holder_read_leaves_the_block_usable(pool: &Pool) {
    if pool.dialect().kind() != DialectKind::Postgres {
        return; // `lock_timeout` is PostgreSQL's
    }
    let q = Arc::new(queue(pool, 1, Duration::from_secs(60)).await);
    let tick = || Tick {
        token: token(pool, "holder"),
    };
    let key = |k: &str| Dispatch::now().unique(UniqueKey::new(k).unwrap());
    q.enqueue(&tick(), key("held")).await.unwrap();
    let lock = hold(
        pool,
        "BEGIN; SELECT id FROM rustango_jobs FOR UPDATE",
        "ROLLBACK",
    )
    .await;
    let (qa, ta, tb, held, other) = (q.clone(), tick(), tick(), key("held"), key("other"));
    let refused = rustango::sql::atomic(pool, move |tx| {
        Box::pin(async move {
            rustango::sql::raw_execute_tx(
                "SET LOCAL lock_timeout = '200ms'",
                Vec::new(),
                &mut *tx.lock().await?,
            )
            .await?;
            let refused = qa.enqueue(&ta, held).await;
            let next = qa.enqueue(&tb, other).await;
            assert!(matches!(next, Ok(Enqueued::Queued(_))), "{next:?}");
            Ok::<_, rustango::sql::ExecError>(refused)
        })
    })
    .await
    .expect("the block commits");
    let why = refused.expect_err("the holder's row is locked").to_string();
    assert!(why.contains("lock timeout"), "{why}");
    lock.free().await;
    assert_eq!(job_rows(pool).await, 2, "the block's own job is there");
}

/// A queue without `rustango_jobs_failed` refuses at once, not at the
/// first dead job.
async fn a_queue_without_the_failed_table_is_refused(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
    let q = queue(pool, 1, Duration::from_secs(60)).await;
    let got = q
        .dispatch(&Tick {
            token: token(pool, "no_failed_table"),
        })
        .await;
    assert!(
        matches!(
            got,
            Err(JobError::TableMissing {
                table: "rustango_jobs_failed"
            })
        ),
        "{got:?}"
    );
}

/// Fails fatally on every run, so the job lands in the failed table.
#[derive(Serialize, Deserialize)]
struct AlwaysFatal {
    token: String,
}

impl Job for AlwaysFatal {
    const NAME: &'static str = "tenant:always_fatal";
    async fn run(&self) -> Result<(), JobError> {
        start(&self.token);
        Err(JobError::Fatal(self.token.clone()))
    }
}

/// Rows in `table` on `pool`.
async fn rows_in(pool: &Pool, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let n: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, Vec::new(), pool)
        .await
        .expect("count");
    n[0].0
}

/// Two tenants with their own job tables, and on PG the scratch registry
/// that holds them.
struct TwoTenants {
    pools: [Pool; 2],
    #[cfg(all(feature = "postgres", feature = "tenancy"))]
    _registry: Option<scratch_db::ScratchDb>,
}

/// Two schemas on PG, two databases on MySQL, two files on SQLite. `None`
/// where this build cannot make them.
async fn two_tenants(pool: &Pool, tag: &str) -> Option<TwoTenants> {
    // Only the server arms name what they make.
    let _ = tag;
    #[cfg(all(feature = "postgres", feature = "tenancy"))]
    let mut registry = None;
    let pools: Option<Vec<Pool>> = match pool {
        #[cfg(all(feature = "postgres", feature = "tenancy"))]
        Pool::Postgres(_) => {
            let (db, reg) = scratch_registry("two_tenants_keep_their_jobs_apart").await?;
            let mut out = Vec::new();
            for side in ["a", "b"] {
                let (pools, org) = schema_tenant(&reg, db.url(), &format!("{tag}_{side}")).await;
                let ddl = pools.ddl_pool(&org).await.expect("ddl pool");
                PgJobQueue::ensure_table(&ddl).await.expect("tenant tables");
                out.push(pools.scoped_pool(&org).await.expect("scoped pool"));
            }
            registry = Some(db);
            Some(out)
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let mut out = Vec::new();
            for side in ["a", "b"] {
                let db = format!("rgo_jobs_{tag}_{side}_{}", std::process::id());
                for sql in [
                    format!("DROP DATABASE IF EXISTS `{db}`"),
                    format!("CREATE DATABASE `{db}`"),
                ] {
                    rustango::sql::raw_execute_pool(&sql, Vec::new(), pool)
                        .await
                        .expect("database");
                }
                let opts = (*my.connect_options()).clone().database(&db);
                let p = Pool::Mysql(
                    rustango::sql::MySqlPoolOptions::new()
                        .max_connections(3)
                        .connect_with(opts)
                        .await
                        .expect("tenant pool"),
                );
                PgJobQueue::ensure_table(&p).await.expect("tenant tables");
                out.push(p);
            }
            Some(out)
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => {
            let mut out = Vec::new();
            for _ in 0..2 {
                let p = rustango::testkit::matrix::sqlite_file_pool().await;
                PgJobQueue::ensure_table(&p).await.expect("tenant tables");
                out.push(p);
            }
            Some(out)
        }
        #[allow(unreachable_patterns)]
        _ => None,
    };
    let pools: [Pool; 2] = pools?.try_into().ok()?;
    Some(TwoTenants {
        pools,
        #[cfg(all(feature = "postgres", feature = "tenancy"))]
        _registry: registry,
    })
}

/// Each tenant's dead jobs, purge, reclaim and pending count stay its own.
async fn two_tenants_keep_their_jobs_apart(pool: &Pool) {
    let Some(tenants) = two_tenants(pool, "apart").await else {
        return;
    };
    let [a, b] = tenants.pools.clone();
    for (side, p) in [("a", &a), ("b", &b)] {
        let tok = token(pool, &format!("apart_{side}"));
        let q = queue(p, 1, Duration::from_secs(60)).await;
        q.register::<AlwaysFatal>().await;
        q.dispatch(&AlwaysFatal { token: tok.clone() })
            .await
            .unwrap();
        q.start().await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while rows_in(p, "rustango_jobs_failed").await < 1 {
            assert!(Instant::now() < deadline, "{side}: never dead-lettered");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        q.shutdown().await;
    }
    assert_eq!(
        rows_in(&a, "rustango_jobs_failed").await,
        1,
        "a's failed table"
    );
    assert_eq!(
        rows_in(&b, "rustango_jobs_failed").await,
        1,
        "b's failed table"
    );

    let purged = PgJobQueue::purge_failed_jobs(&a, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(purged, 1);
    assert_eq!(
        rows_in(&b, "rustango_jobs_failed").await,
        1,
        "a's purge took b's"
    );

    let qb = queue(&b, 1, Duration::from_secs(60)).await;
    qb.dispatch(&Tick {
        token: token(pool, "apart_locked"),
    })
    .await
    .unwrap();
    let lock = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'b:w0'",
        b.dialect().placeholder(1)
    );
    let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
    rustango::sql::raw_execute_pool(&lock, vec![SqlValue::DateTime(hour_ago)], &b)
        .await
        .expect("lock b's row");
    let freed = PgJobQueue::reclaim_stuck_jobs(&a, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(freed, 0);
    let locked: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT COUNT(locked_by) FROM rustango_jobs", Vec::new(), &b)
            .await
            .expect("count");
    assert_eq!(locked[0].0, 1, "a's reclaim freed b's row");

    rustango::sql::raw_execute_pool(
        "UPDATE rustango_jobs SET locked_at = NULL, locked_by = NULL",
        Vec::new(),
        &b,
    )
    .await
    .expect("unlock");
    let before = qb.pending_count().await;
    let qa = queue(&a, 1, Duration::from_secs(60)).await;
    qa.dispatch(&Tick {
        token: token(pool, "apart_pending"),
    })
    .await
    .unwrap();
    assert_eq!(
        qb.pending_count().await,
        before,
        "a's dispatch counted on b"
    );
    drop_tenants(pool, "apart").await;
}

/// Drop the MySQL databases [`two_tenants`] made; PG's go with its registry.
async fn drop_tenants(pool: &Pool, tag: &str) {
    for side in ["a", "b"] {
        let sql = match pool.dialect().kind() {
            DialectKind::Mysql => {
                format!(
                    "DROP DATABASE IF EXISTS `rgo_jobs_{tag}_{side}_{}`",
                    std::process::id()
                )
            }
            _ => return,
        };
        let _ = rustango::sql::raw_execute_pool(&sql, Vec::new(), pool).await;
    }
}

/// A Postgres registry in a database of its own: a schema tenant's pool
/// refuses the tables other tests leave in the shared one's `public`.
#[cfg(all(feature = "postgres", feature = "tenancy"))]
async fn scratch_registry(test: &str) -> Option<(scratch_db::ScratchDb, Pool)> {
    let admin = rustango::testkit::matrix::Backend::Postgres.admin_url(test)?;
    let db = scratch_db::ScratchDb::create(&admin, "rgo_jobs_tenants").await;
    let pool = Pool::connect(db.url()).await.expect("scratch registry");
    Some((db, pool))
}

/// A migrated schema tenant `jobs_<tag>_<pid>` on the registry at `url`,
/// whose schema has no job tables.
#[cfg(all(feature = "postgres", feature = "tenancy"))]
async fn schema_tenant(
    pool: &Pool,
    url: &str,
    tag: &str,
) -> (
    rustango::tenancy::TenantPools<rustango::sql::sqlx::Postgres>,
    rustango::core::tenant::Org,
) {
    let Pool::Postgres(pg) = pool else {
        unreachable!("a schema tenant needs Postgres")
    };
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    let schema = format!("jobs_{tag}_{}", std::process::id());
    let _ = rustango::sql::raw_execute_pool(
        &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"),
        Vec::new(),
        pool,
    )
    .await;
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = schema.replace('_', "-");
        o.display_name = schema.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Schema;
        o.schema_name = Some(schema.clone());
    });
    org.save(pool).await.expect("org");
    let pools = rustango::tenancy::TenantPools::new(pg.clone());
    rustango::testkit::migrate_schema_tenant(&pools, &org, url)
        .await
        .expect("migrate tenant");
    (pools, org)
}

/// Postgres tests that need a schema tenant; `None` skips the arm.
#[cfg(all(feature = "postgres", feature = "tenancy"))]
mod schema_tenants {
    use super::*;

    async fn registry() -> Option<(scratch_db::ScratchDb, Pool)> {
        let (db, pool) = scratch_registry("schema_tenants").await?;
        setup(&pool).await;
        // An extension in `public` puts `public` on a v1 tenant's search path.
        rustango::sql::raw_execute_pool("CREATE EXTENSION IF NOT EXISTS citext", Vec::new(), &pool)
            .await
            .expect("citext");
        Some((db, pool))
    }

    async fn search_path(pool: &Pool) -> String {
        let got: Vec<(String,)> = rustango::sql::raw_query_pool(
            "SELECT current_setting('search_path')",
            Vec::new(),
            pool,
        )
        .await
        .expect("search_path");
        got[0].0.clone()
    }

    /// A tenant whose schema lacks the job tables is refused, though `public`
    /// has them; once it has its own, its jobs go there and not to `public`.
    #[tokio::test]
    async fn a_schema_tenant_never_uses_public_job_tables() {
        let _guard = rustango::testkit::matrix::live_lock().lock().await;
        let Some((db, pool)) = registry().await else {
            return;
        };
        let (pools, org) = schema_tenant(&pool, db.url(), "pub").await;
        // `migrate` gave the tenant its tables; this one predates them.
        let ddl = pools.ddl_pool(&org).await.expect("ddl pool");
        rustango::sql::raw_execute_pool(
            "DROP TABLE rustango_jobs, rustango_jobs_failed",
            Vec::new(),
            &ddl,
        )
        .await
        .expect("a tenant without job tables");
        assert_eq!(rows_in(&pool, "rustango_jobs").await, 0, "public has them");
        let scoped = pools.scoped_pool(&org).await.expect("scoped pool");
        assert!(
            search_path(&scoped).await.contains("public"),
            "public is off the path"
        );
        let q = queue(&scoped, 1, Duration::from_secs(60)).await;
        let tick = || Tick {
            token: token(&pool, "schema_pub"),
        };
        let got = q.dispatch(&tick()).await;
        assert!(
            matches!(
                got,
                Err(JobError::TableMissing {
                    table: "rustango_jobs"
                })
            ),
            "{got:?}"
        );
        let purge = PgJobQueue::purge_failed_jobs(&scoped, Duration::ZERO).await;
        assert!(
            matches!(purge, Err(JobError::TableMissing { .. })),
            "{purge:?}"
        );
        let reclaim = PgJobQueue::reclaim_stuck_jobs(&scoped, Duration::ZERO).await;
        assert!(
            matches!(reclaim, Err(JobError::TableMissing { .. })),
            "{reclaim:?}"
        );

        PgJobQueue::ensure_table(&ddl).await.expect("tenant tables");
        let q = queue(&scoped, 1, Duration::from_secs(60)).await;
        q.dispatch(&tick()).await.expect("dispatch");
        assert_eq!(rows_in(&scoped, "rustango_jobs").await, 1);
        assert_eq!(
            rows_in(&pool, "rustango_jobs").await,
            0,
            "public got the tenant's job"
        );
    }

    /// A tenant upgraded without its failed table is refused, though
    /// `public` has one: its dead jobs never land in the shared table.
    #[tokio::test]
    async fn an_upgraded_tenant_without_its_failed_table_is_refused() {
        let _guard = rustango::testkit::matrix::live_lock().lock().await;
        let Some((db, pool)) = registry().await else {
            return;
        };
        let (pools, org) = schema_tenant(&pool, db.url(), "upg").await;
        let ddl = pools.ddl_pool(&org).await.expect("ddl pool");
        PgJobQueue::ensure_table(&ddl).await.expect("tenant tables");
        rustango::sql::raw_execute_pool("DROP TABLE rustango_jobs_failed", Vec::new(), &ddl)
            .await
            .expect("an older tenant");
        let scoped = pools.scoped_pool(&org).await.expect("scoped pool");
        let tok = token(&pool, "schema_upg");
        let q = queue(&scoped, 1, Duration::from_secs(60)).await;
        q.register::<AlwaysFatal>().await;
        let got = q.dispatch(&AlwaysFatal { token: tok.clone() }).await;
        assert!(
            matches!(
                got,
                Err(JobError::TableMissing {
                    table: "rustango_jobs_failed"
                })
            ),
            "{got:?}"
        );
        q.start().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        q.shutdown().await;
        assert_eq!(
            rows_in(&pool, "rustango_jobs_failed").await,
            0,
            "public got a dead job"
        );
    }
}
