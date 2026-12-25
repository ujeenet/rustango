//! The run history: one row in `rustango_job_runs` per ended run, written
//! with the change of the job's own row, and never at the cost of the job.

#![cfg(all(
    feature = "_aead",
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "jobs-postgres",
    feature = "testkit"
))]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rustango::core::SqlValue;
use rustango::jobs::{
    DatabaseJobQueue, Dispatch, HistoryMode, Job, JobError, JobId, JobQueue, JobRegistry, JobSink,
    JobState, PayloadCodec, RunFilter, RunHistory, RunOutcome,
};
use rustango::sql::{DialectKind, Pool};
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};

const DAY: Duration = Duration::from_secs(86_400);

async fn setup(pool: &Pool) {
    for table in ["rustango_jobs", "rustango_jobs_failed", "rustango_job_runs"] {
        rustango::testkit::matrix::drop_table(pool, table).await;
    }
    DatabaseJobQueue::ensure_table(pool)
        .await
        .expect("job tables");
}

/// What a test job does.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
enum Do {
    Succeed,
    /// Fail and ask for another try, until attempt `n` succeeds.
    OkOnTry(u32),
    Fatal,
    Panic,
    Sleep(u64),
    /// Go on until [`Away::wakes`] names this number, one of [`number`].
    Until(u64),
}

/// The [`Do::Until`] jobs that run or ran, and those told to end.
static BEGUN: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static WOKEN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// A number no other [`Do::Until`] job has.
fn number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Wait until `jobs` run. Their claim in the database is not enough: a job
/// that was only picked when the stop comes goes back, with no run to record.
async fn until_running(jobs: &[u64]) {
    let started = Instant::now();
    while !jobs.iter().all(|job| BEGUN.lock().unwrap().contains(job)) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "not all of {jobs:?} run"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn act(what: Do, attempt: u32) -> Result<(), JobError> {
    match what {
        Do::Succeed => Ok(()),
        Do::OkOnTry(n) if attempt >= n => Ok(()),
        Do::OkOnTry(_) => Err(JobError::Retryable("not yet: customer 42".into())),
        Do::Fatal => Err(JobError::Fatal("broken: customer 42".into())),
        Do::Panic => panic!("boom"),
        Do::Sleep(ms) => {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        }
        Do::Until(job) => {
            BEGUN.lock().unwrap().push(job);
            while !WOKEN.lock().unwrap().contains(&job) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(())
        }
    }
}

macro_rules! job {
    ($name:ident, $wire:literal, { $($extra:tt)* }) => {
        #[derive(Serialize, Deserialize)]
        struct $name(Do);

        impl Job for $name {
            const NAME: &'static str = $wire;
            $($extra)*
            fn retry_backoff(_: u32) -> Duration {
                Duration::ZERO
            }
            async fn run(&self) -> Result<(), JobError> {
                act(self.0, 0).await
            }
        }
    };
}

job!(Plain, "history:plain", {
    const MAX_ATTEMPTS: u32 = 3;
});
job!(OneTry, "history:one_try", {
    const MAX_ATTEMPTS: u32 = 1;
});
job!(Quiet, "history:quiet", {
    const HISTORY: HistoryMode = HistoryMode::FailuresOnly;
});
job!(Hidden, "history:hidden", {
    const HISTORY: HistoryMode = HistoryMode::Never;
});
job!(Sealed, "history:sealed", {
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
});
job!(SealedOpen, "history:sealed_open", {
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    const HISTORY_ERRORS: bool = true;
});

async fn register(q: &DatabaseJobQueue) {
    macro_rules! with_attempt {
        ($($t:ident),*) => {$(
            q.register_with(|j: $t, ctx| async move { act(j.0, ctx.attempt()).await }).await;
        )*};
    }
    with_attempt!(Plain, OneTry, Quiet, Hidden, Sealed, SealedOpen);
}

fn bare(pool: &Pool) -> DatabaseJobQueue {
    DatabaseJobQueue::with_workers(pool.clone(), 1)
        .poll_interval(Duration::from_millis(20))
        .shutdown_grace(Duration::from_secs(5))
}

async fn recording(pool: &Pool) -> DatabaseJobQueue {
    let q = bare(pool).run_history(RunHistory::new());
    register(&q).await;
    q
}

#[derive(Debug, Clone)]
struct Row {
    job: i64,
    attempt: i32,
    name: String,
    outcome: String,
    due_at: Option<DateTime<Utc>>,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    us: i64,
    error: Option<String>,
    worker: String,
}

async fn rows(pool: &Pool) -> Vec<Row> {
    type Cells = (
        i64,
        i32,
        String,
        String,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
        DateTime<Utc>,
        i64,
        Option<String>,
        String,
    );
    let sql = "SELECT job_id, attempt, name, outcome, due_at, started_at, finished_at, \
               duration_us, error, worker FROM rustango_job_runs ORDER BY id";
    let got: Vec<Cells> = rustango::sql::raw_query_pool(sql, vec![], pool)
        .await
        .expect("history rows");
    let row =
        |(job, attempt, name, outcome, due_at, started_at, finished_at, us, error, worker)| Row {
            job,
            attempt,
            name,
            outcome,
            due_at,
            started_at,
            finished_at,
            us,
            error,
            worker,
        };
    got.into_iter().map(row).collect()
}

fn outcomes(rows: &[Row]) -> Vec<&str> {
    rows.iter().map(|r| r.outcome.as_str()).collect()
}

async fn exec(pool: &Pool, sql: &str) {
    rustango::sql::raw_execute_pool(sql, vec![], pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn count(pool: &Pool, from: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {from}");
    let got: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, vec![], pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    got[0].0
}

async fn wait_count(pool: &Pool, from: &str, want: i64) {
    let started = Instant::now();
    loop {
        let got = count(pool, from).await;
        if got == want {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{from}: {got}, not {want}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Run what is queued until no job is left, then stop.
async fn drain(q: &DatabaseJobQueue, pool: &Pool) {
    q.start().await;
    wait_count(pool, "rustango_jobs", 0).await;
    q.shutdown().await;
}

async fn drop_runs(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "rustango_job_runs").await;
}

// ------------------------------------------------------------ endings

async fn each_ending_writes_one_row(pool: &Pool) {
    let q = recording(pool).await;
    q.dispatch(&Plain(Do::Sleep(200))).await.unwrap();
    q.dispatch(&Plain(Do::Fatal)).await.unwrap();
    q.dispatch(&OneTry(Do::Panic)).await.unwrap();
    drain(&q, pool).await;
    let got = rows(pool).await;
    assert_eq!(outcomes(&got), ["ok", "failed", "failed"], "{got:#?}");
    let ok = &got[0];
    assert_eq!((ok.name.as_str(), ok.attempt), ("history:plain", 1));
    assert!(ok.us >= 200_000, "a 200 ms run took {} us", ok.us);
    let between = ok.finished_at - ok.started_at;
    assert!(between.num_milliseconds() >= 199, "{between}");
    assert!(ok.due_at.unwrap() <= ok.finished_at);
    assert_eq!(ok.error, None);
    assert!(ok.worker.contains(":w"), "{}", ok.worker);
    assert!(got[1].error.as_deref().unwrap().contains("customer 42"));
    assert!(got[2].error.as_deref().unwrap().contains("boom"));
    assert_eq!(count(pool, "rustango_jobs_failed").await, 2);
}

async fn three_tries_are_three_rows(pool: &Pool) {
    let q = recording(pool).await;
    q.dispatch(&Plain(Do::OkOnTry(3))).await.unwrap();
    drain(&q, pool).await;
    let got = rows(pool).await;
    assert_eq!(outcomes(&got), ["retry", "retry", "ok"], "{got:#?}");
    let tries: Vec<i32> = got.iter().map(|r| r.attempt).collect();
    assert_eq!(tries, [1, 2, 3]);
    assert!(got.iter().all(|r| r.job == got[0].job));
    assert!(got.windows(2).all(|w| w[0].started_at <= w[1].started_at));
}

/// A long error is cut in the history and whole on the dead job.
async fn a_long_error_is_cut(pool: &Pool) {
    #[derive(Serialize, Deserialize)]
    struct Long;
    impl Job for Long {
        const NAME: &'static str = "history:long";
        async fn run(&self) -> Result<(), JobError> {
            Err(JobError::Fatal("é".repeat(5_000)))
        }
    }
    let q = recording(pool).await;
    q.register::<Long>().await;
    q.dispatch(&Long).await.unwrap();
    drain(&q, pool).await;
    let error = rows(pool).await[0].error.clone().unwrap();
    assert!(error.len() <= 4096 && error.len() > 4000, "{}", error.len());
    assert!(error.contains('é'));
}

// ------------------------------------------------------------ lost runs

/// A worker that looks dead: in the middle of a job, without a heartbeat.
struct Away {
    q: DatabaseJobQueue,
    job: u64,
}

impl Away {
    /// Its job ends now.
    fn wakes(&self) {
        WOKEN.lock().unwrap().push(self.job);
    }

    /// Its job ends and it stops, both late.
    async fn comes_back(self) {
        self.wakes();
        self.q.shutdown().await;
    }
}

/// The job `kind` builds, claimed by a worker that ends it only when told to.
async fn held_by_a_worker<J: Job>(pool: &Pool, kind: impl FnOnce(Do) -> J) -> Away {
    let job = number();
    let q = recording(pool).await.heartbeat_interval(DAY);
    q.dispatch(&kind(Do::Until(job))).await.unwrap();
    q.start().await;
    until_running(&[job]).await;
    Away { q, job }
}

/// A worker that died leaves one `lost` row, and what comes back late from
/// it writes nothing.
async fn a_dead_workers_run_is_lost_once(pool: &Pool) {
    let old = held_by_a_worker(pool, Plain).await;
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert_eq!(freed.unwrap(), 1);
    // Held again by someone else, so the late worker's lease is gone.
    exec(
        pool,
        "UPDATE rustango_jobs SET locked_by = 'other', locked_at = created_at",
    )
    .await;
    let got = rows(pool).await;
    assert_eq!(outcomes(&got), ["lost"], "{got:#?}");
    assert!(got[0].finished_at >= got[0].started_at);
    assert!(got[0].error.is_some());
    old.comes_back().await;
    assert_eq!(rows(pool).await.len(), 1, "a lost lease wrote a row");
    // That claim stored no start: its reclaim has nothing to record.
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert_eq!(freed.unwrap(), 1);
    assert_eq!(rows(pool).await.len(), 1, "a lost row without a start");
}

/// Dying on the last try: the row is `lost`, and no run is made up for the
/// move to the dead jobs.
async fn a_crash_on_the_last_try_is_lost_not_failed(pool: &Pool) {
    let old = held_by_a_worker(pool, OneTry).await;
    DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO)
        .await
        .unwrap();
    let new = recording(pool).await;
    drain(&new, pool).await;
    old.comes_back().await;
    assert_eq!(outcomes(&rows(pool).await), ["lost"]);
    assert_eq!(count(pool, "rustango_jobs_failed").await, 1);
}

async fn a_stopped_workers_run_is_lost(pool: &Pool) {
    let q = recording(pool)
        .await
        .shutdown_grace(Duration::from_millis(50));
    let job = number();
    q.dispatch(&Plain(Do::Until(job))).await.unwrap();
    q.start().await;
    until_running(&[job]).await;
    q.shutdown().await;
    let got = rows(pool).await;
    assert_eq!(outcomes(&got), ["lost"], "{got:#?}");
    let free = "rustango_jobs WHERE locked_by IS NULL AND started_at IS NULL";
    assert_eq!(count(pool, free).await, 1, "the job did not go back");
}

/// A history that needs a while for each row, as on a busy server, still gets
/// every run a stop cut off.
async fn a_slow_history_still_records_a_stop(pool: &Pool) {
    let slow: &[&str] = match pool.dialect().kind() {
        DialectKind::Postgres => &[
            "CREATE OR REPLACE FUNCTION history_short_nap() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_sleep(0.4); RETURN NEW; END $$",
            "CREATE TRIGGER nap BEFORE INSERT ON rustango_job_runs \
             FOR EACH ROW EXECUTE FUNCTION history_short_nap()",
        ],
        DialectKind::Mysql => &["CREATE TRIGGER nap BEFORE INSERT ON rustango_job_runs \
                                 FOR EACH ROW DO SLEEP(0.4)"],
        // No trigger can wait there.
        _ => return,
    };
    let mut conn = pool.acquire().await.expect("a connection");
    for sql in slow {
        run_text(&mut conn, sql).await;
    }
    drop(conn);
    let q = DatabaseJobQueue::with_workers(pool.clone(), 3)
        .poll_interval(Duration::from_millis(20))
        .shutdown_grace(Duration::from_millis(50))
        .run_history(RunHistory::new());
    register(&q).await;
    let jobs = [number(), number(), number()];
    for job in jobs {
        q.dispatch(&Plain(Do::Until(job))).await.unwrap();
    }
    q.start().await;
    until_running(&jobs).await;
    q.shutdown().await;
    let free = "rustango_jobs WHERE locked_by IS NULL AND started_at IS NULL";
    assert_eq!(count(pool, free).await, 3, "a job did not go back");
    let got = rows(pool).await;
    assert_eq!(outcomes(&got), ["lost"; 3], "{got:#?}");
}

/// The move to the dead jobs fails: still one `failed` row, and the reclaim
/// after it adds none.
async fn a_failed_move_is_one_failed_row(pool: &Pool) {
    let q = recording(pool).await;
    q.dispatch(&Plain(Do::Succeed)).await.unwrap();
    drain(&q, pool).await;
    exec(pool, "ALTER TABLE rustango_jobs_failed RENAME TO gone").await;
    q.dispatch_when_shape_is_warm(pool).await;
    q.start().await;
    wait_count(pool, "rustango_job_runs WHERE outcome = 'failed'", 1).await;
    q.shutdown().await;
    exec(pool, "ALTER TABLE gone RENAME TO rustango_jobs_failed").await;
    DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO)
        .await
        .unwrap();
    let new = recording(pool).await;
    drain(&new, pool).await;
    assert_eq!(outcomes(&rows(pool).await), ["ok", "failed"]);
    assert_eq!(count(pool, "rustango_jobs_failed").await, 1);
}

/// A row written past the queue's own checks.
trait DispatchWarm {
    async fn dispatch_when_shape_is_warm(&self, pool: &Pool);
}

impl DispatchWarm for DatabaseJobQueue {
    async fn dispatch_when_shape_is_warm(&self, pool: &Pool) {
        let d = pool.dialect();
        let sql = format!(
            "INSERT INTO rustango_jobs (name, payload, attempt, max_attempts, run_at) \
             VALUES ('history:plain', {}, 0, 3, {})",
            d.placeholder(1),
            d.placeholder(2)
        );
        let payload = serde_json::to_value(Plain(Do::Fatal)).unwrap();
        let binds = vec![SqlValue::Json(payload), SqlValue::DateTime(Utc::now())];
        rustango::sql::raw_execute_pool(&sql, binds, pool)
            .await
            .expect("insert a job");
    }
}

// ------------------------------------------------------------ no history

/// Less than the waits of the queue's own retry of a failed write (1.3 s)
/// add up to over the six endings below; more than a slow machine needs.
const NO_WAIT: Duration = Duration::from_secs(5);

/// Every ending and the reclaim, on a history that cannot be written.
async fn every_ending_works(pool: &Pool, q: &DatabaseJobQueue) {
    for what in [Do::Succeed, Do::OkOnTry(3), Do::Fatal, Do::Panic] {
        q.dispatch(&Plain(what)).await.unwrap();
    }
    let started = Instant::now();
    drain(q, pool).await;
    assert_eq!(count(pool, "rustango_jobs_failed").await, 2);
    let took = started.elapsed();
    assert!(took < NO_WAIT, "waited: {took:?}");
    exec(pool, "DELETE FROM rustango_jobs_failed").await;

    let old = held_by_a_worker(pool, Plain).await;
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert_eq!(freed.unwrap(), 1, "the reclaim stopped");
    exec(pool, "DELETE FROM rustango_jobs").await;
    old.comes_back().await;

    let stopped = recording(pool)
        .await
        .shutdown_grace(Duration::from_millis(50));
    let job = number();
    stopped.dispatch(&Plain(Do::Until(job))).await.unwrap();
    stopped.start().await;
    until_running(&[job]).await;
    let started = Instant::now();
    stopped.shutdown().await;
    assert!(started.elapsed() < NO_WAIT);
    let free = "rustango_jobs WHERE locked_by IS NULL";
    assert_eq!(count(pool, free).await, 1, "a stop kept the job");
    exec(pool, "DELETE FROM rustango_jobs").await;
}

async fn jobs_run_without_the_table(pool: &Pool) {
    drop_runs(pool).await;
    let q = recording(pool).await;
    every_ending_works(pool, &q).await;
}

/// The table goes, or refuses the row, while workers know it as there.
async fn jobs_run_when_the_insert_is_refused(pool: &Pool) {
    let q = recording(pool).await;
    q.dispatch(&Plain(Do::Succeed)).await.unwrap();
    drain(&q, pool).await;
    assert_eq!(rows(pool).await.len(), 1);
    drop_runs(pool).await;
    every_ending_works(pool, &q).await;
    exec(
        pool,
        "CREATE TABLE rustango_job_runs (id INTEGER PRIMARY KEY, other INTEGER NOT NULL)",
    )
    .await;
    every_ending_works(pool, &q).await;
    assert_eq!(count(pool, "rustango_job_runs").await, 0);
    // The next suite on this server would take it for the real one.
    drop_runs(pool).await;
}

/// One of the next jobs is recorded, once a clean-up has seen the change.
async fn until_recorded(pool: &Pool, q: &DatabaseJobQueue) {
    let end = Instant::now() + Duration::from_secs(20);
    while count(pool, "rustango_job_runs").await == 0 {
        assert!(Instant::now() < end, "the new table is never used");
        q.dispatch(&Plain(Do::Succeed)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Another session that holds the history's table, as a maintenance command
/// does; on SQLite the write lock of the whole database.
struct Lock {
    free: tokio::sync::oneshot::Sender<()>,
    held: tokio::task::JoinHandle<()>,
}

async fn lock_runs(pool: &Pool) -> Lock {
    lock_with(pool, pool.acquire().await.expect("a connection")).await
}

/// Run `sql` as text: MySQL cannot prepare a table lock or a trigger.
async fn run_text(conn: &mut rustango::sql::PoolConn, sql: &'static str) {
    use rustango::sql::{sqlx, PooledConn};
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

async fn lock_with(pool: &Pool, mut conn: rustango::sql::PoolConn) -> Lock {
    let (take, give) = match pool.dialect().kind() {
        DialectKind::Postgres => (
            "BEGIN; LOCK TABLE rustango_job_runs IN ACCESS EXCLUSIVE MODE",
            "ROLLBACK",
        ),
        DialectKind::Mysql => ("LOCK TABLES rustango_job_runs WRITE", "UNLOCK TABLES"),
        _ => ("BEGIN IMMEDIATE", "ROLLBACK"),
    };
    run_text(&mut conn, take).await;
    let (free, wait) = tokio::sync::oneshot::channel();
    let held = tokio::spawn(async move {
        let _ = wait.await;
        run_text(&mut conn, give).await;
    });
    Lock { free, held }
}

impl Lock {
    async fn free(self) {
        let _ = self.free.send(());
        self.held.await.expect("the lock is given back");
        // Time for a statement that still waited on the server.
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

static TURNS: AtomicUsize = AtomicUsize::new(0);

/// Its first try fails; the second goes on for 4 seconds.
#[derive(Serialize, Deserialize)]
struct SlowSecond;

impl Job for SlowSecond {
    const NAME: &'static str = "history:slow_second";
    fn retry_backoff(_: u32) -> Duration {
        Duration::ZERO
    }
    async fn run(&self) -> Result<(), JobError> {
        if TURNS.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(JobError::Retryable("again".into()));
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
        Ok(())
    }
}

/// A locked history holds no job: each ends once and in time, and what the
/// server runs after the lock changes nothing any more.
async fn a_locked_history_holds_no_job(pool: &Pool) {
    if pool.dialect().kind() == DialectKind::Sqlite {
        return a_locked_file_is_waited_for_once(pool).await;
    }
    let quick = Duration::from_secs(4);
    for (first, dead) in [(Do::Succeed, 0), (Do::Fatal, 1), (Do::Panic, 2)] {
        // A new queue each: a locked history rests after the first job.
        let q = recording(pool).await;
        q.dispatch(&Plain(first)).await.unwrap();
        for _ in 0..5 {
            q.dispatch(&Plain(Do::Succeed)).await.unwrap();
        }
        let lock = lock_runs(pool).await;
        let started = Instant::now();
        drain(&q, pool).await;
        assert!(started.elapsed() < quick, "{:?}", started.elapsed());
        assert_eq!(count(pool, "rustango_jobs_failed").await, dead);
        lock.free().await;
        assert_eq!(rows(pool).await.len(), 0, "a row without its ending");
        assert_eq!(count(pool, "rustango_jobs_failed").await, dead);
    }

    // The late write of the first try meets the second on the same worker. The
    // server runs it only where the connection has the statement prepared.
    let other = pool.acquire().await.expect("a connection");
    let q = recording(pool).await;
    for _ in 0..60 {
        q.dispatch(&Plain(Do::OkOnTry(2))).await.unwrap();
    }
    drain(&q, pool).await;
    exec(pool, "DELETE FROM rustango_job_runs").await;
    TURNS.store(0, Ordering::SeqCst);
    let q = recording(pool).await;
    q.register::<SlowSecond>().await;
    q.dispatch(&SlowSecond).await.unwrap();
    let lock = lock_with(pool, other).await;
    q.start().await;
    let second = "rustango_jobs WHERE attempt = 2 AND locked_by IS NOT NULL";
    wait_count(pool, second, 1).await;
    lock.free().await;
    assert_eq!(
        count(pool, second).await,
        1,
        "a late write ended the next run"
    );
    wait_count(pool, "rustango_jobs", 0).await;
    q.shutdown().await;
    assert_eq!(TURNS.load(Ordering::SeqCst), 2);
    assert_eq!(rows(pool).await.len(), 0);

    let old = held_by_a_worker(pool, Plain).await;
    exec(pool, "UPDATE rustango_jobs SET locked_by = 'gone'").await;
    old.comes_back().await;
    let lock = lock_runs(pool).await;
    let started = Instant::now();
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert_eq!(freed.unwrap(), 1);
    assert!(started.elapsed() < quick, "{:?}", started.elapsed());
    lock.free().await;
    assert_eq!(rows(pool).await.len(), 0);
}

/// One wait for the write lock (5 s), not a second one for the history.
async fn a_locked_file_is_waited_for_once(pool: &Pool) {
    let old = held_by_a_worker(pool, Plain).await;
    let lock = lock_runs(pool).await;
    old.wakes();
    let started = Instant::now();
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert!(freed.is_err(), "{freed:?}");
    assert!(started.elapsed() < Duration::from_secs(8));
    lock.free().await;
    // The worker's own ending waited too, and is written once.
    wait_count(pool, "rustango_jobs", 0).await;
    old.comes_back().await;
    assert_eq!(outcomes(&rows(pool).await), ["ok"]);
}

/// The server commits just after the client gave up: the ending counts, once.
async fn a_late_commit_is_the_ending(pool: &Pool) {
    if pool.dialect().kind() != DialectKind::Postgres {
        return;
    }
    exec(
        pool,
        "CREATE OR REPLACE FUNCTION history_nap() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_sleep(1.6); RETURN NEW; END $$",
    )
    .await;
    let nap = "CREATE TRIGGER nap BEFORE INSERT ON rustango_job_runs \
               FOR EACH ROW EXECUTE FUNCTION history_nap()";
    exec(pool, nap).await;
    for (n, what) in [Do::Succeed, Do::OkOnTry(2)].into_iter().enumerate() {
        let q = recording(pool).await;
        q.dispatch(&Plain(what)).await.unwrap();
        drain(&q, pool).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let got = rows(pool).await;
        assert_eq!(outcomes(&got), ["ok", "retry"][..=n], "{got:#?}");
    }
    exec(pool, "DELETE FROM rustango_job_runs").await;
    let old = held_by_a_worker(pool, Plain).await;
    exec(pool, "UPDATE rustango_jobs SET locked_by = 'gone'").await;
    // Stopped first, or it runs the freed job again.
    old.comes_back().await;
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert_eq!(
        freed.unwrap(),
        1,
        "its own commit was taken for a lost lease"
    );
    let got = rows(pool).await;
    assert_eq!(outcomes(&got), ["lost"], "{got:#?}");
}

/// A row that cannot be read is unlocked all the same, with a history or not.
async fn an_unreadable_row_is_reclaimed(pool: &Pool) {
    // Only SQLite stores text that is no time.
    if pool.dialect().kind() != DialectKind::Sqlite {
        return;
    }
    for start in ["created_at", "NULL"] {
        let q = bare(pool);
        register(&q).await;
        for _ in 0..2 {
            q.dispatch(&Plain(Do::Succeed)).await.unwrap();
        }
        let sql = format!(
            "UPDATE rustango_jobs SET locked_by = 'gone', locked_at = created_at, \
             started_at = {start}, attempt = 1"
        );
        exec(pool, &sql).await;
        let spoil = "UPDATE rustango_jobs SET run_at = 'soon' \
                     WHERE id = (SELECT MIN(id) FROM rustango_jobs)";
        exec(pool, spoil).await;
        // SQLite's clock has whole milliseconds.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
        assert_eq!(freed.unwrap(), 2, "{start}");
        exec(pool, "DELETE FROM rustango_jobs").await;
    }
}

/// `migrate` brings the table while the workers run: they start to record.
async fn a_table_that_appears_is_used(pool: &Pool) {
    drop_runs(pool).await;
    let ms = Duration::from_millis;
    let q =
        bare(pool)
            .run_history(RunHistory::new())
            .clean_up_pace([ms(50), ms(50), ms(500), ms(50)]);
    register(&q).await;
    q.start().await;
    q.dispatch(&Plain(Do::Succeed)).await.unwrap();
    wait_count(pool, "rustango_jobs", 0).await;
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    until_recorded(pool, &q).await;
    q.shutdown().await;
}

/// The same when the queue started before the column was there too.
async fn a_table_and_column_that_appear_are_used(pool: &Pool) {
    let ms = Duration::from_millis;
    for table_too in [true, false] {
        if table_too {
            drop_runs(pool).await;
        }
        exec(pool, "ALTER TABLE rustango_jobs DROP COLUMN started_at").await;
        let q = bare(pool).run_history(RunHistory::new()).clean_up_pace([
            ms(50),
            ms(50),
            ms(500),
            ms(50),
        ]);
        register(&q).await;
        q.start().await;
        q.dispatch(&Plain(Do::Succeed)).await.unwrap();
        wait_count(pool, "rustango_jobs", 0).await;
        DatabaseJobQueue::ensure_table(pool).await.unwrap();
        until_recorded(pool, &q).await;
        q.shutdown().await;
        exec(pool, "DELETE FROM rustango_job_runs").await;
        exec(pool, "DELETE FROM rustango_jobs").await;
    }
}

/// A clean-up that fails on the history still deletes dead jobs, and comes
/// back soon, not in an hour.
async fn a_failed_clean_up_is_tried_again_soon(pool: &Pool) {
    let ms = Duration::from_millis;
    let q = bare(pool);
    register(&q).await;
    q.dispatch(&Plain(Do::Fatal)).await.unwrap();
    drain(&q, pool).await;
    assert_eq!(count(pool, "rustango_jobs_failed").await, 1);
    // The good table comes back whole: an empty one seen first ends the
    // sweep well, and the next is an hour away.
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    old_runs(pool, None, "ok", 30 * DAY, 3).await;
    exec(pool, "ALTER TABLE rustango_job_runs RENAME TO kept_runs").await;
    // No key: PostgreSQL keeps the old key's name on the kept table.
    exec(pool, "CREATE TABLE rustango_job_runs (id INTEGER)").await;
    let q = bare(pool)
        .run_history(RunHistory::new())
        .purge_failed_after(Duration::ZERO)
        .clean_up_pace([ms(50), Duration::from_secs(3600), ms(500), ms(50)]);
    q.start().await;
    wait_count(pool, "rustango_jobs_failed", 0).await;
    drop_runs(pool).await;
    exec(pool, "ALTER TABLE kept_runs RENAME TO rustango_job_runs").await;
    wait_count(pool, "rustango_job_runs", 0).await;
    q.shutdown().await;
}

/// Workers of the release before next to new ones: their claims store no
/// start, and a table without the column runs jobs as before.
async fn older_workers_and_tables_go_on(pool: &Pool) {
    exec(pool, "ALTER TABLE rustango_jobs DROP COLUMN started_at").await;
    let q = recording(pool).await;
    every_old_ending_works(pool, &q).await;
    assert_eq!(rows(pool).await.len(), 0);
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    let new = recording(pool).await;
    new.dispatch(&Plain(Do::Succeed)).await.unwrap();
    // The older release's claim, and its worker's death.
    // SQLite keeps milliseconds: a lock of this one is not yet older than now.
    tokio::time::sleep(Duration::from_millis(5)).await;
    exec(
        pool,
        "UPDATE rustango_jobs SET locked_by = 'old', locked_at = created_at, attempt = attempt + 1",
    )
    .await;
    let freed = DatabaseJobQueue::reclaim_stuck_jobs(pool, Duration::ZERO).await;
    assert_eq!(freed.unwrap(), 1);
    assert_eq!(rows(pool).await.len(), 0, "an unrecorded run became lost");
    drain(&new, pool).await;
    let got = rows(pool).await;
    assert_eq!((outcomes(&got), got[0].attempt), (vec!["ok"], 2));
}

async fn every_old_ending_works(pool: &Pool, q: &DatabaseJobQueue) {
    for what in [Do::Succeed, Do::OkOnTry(2), Do::Fatal] {
        q.dispatch(&Plain(what)).await.unwrap();
    }
    drain(q, pool).await;
    assert_eq!(count(pool, "rustango_jobs_failed").await, 1);
}

// ------------------------------------------------------------ modes

async fn the_stricter_mode_wins(pool: &Pool) {
    let q = recording(pool).await;
    for what in [Do::Succeed, Do::Fatal] {
        q.dispatch(&Plain(what)).await.unwrap();
        q.dispatch(&Quiet(what)).await.unwrap();
        q.dispatch(&Hidden(what)).await.unwrap();
    }
    drain(&q, pool).await;
    let got: Vec<(String, String)> = rows(pool)
        .await
        .into_iter()
        .map(|r| (r.name, r.outcome))
        .collect();
    let want = [
        ("history:plain", "ok"),
        ("history:plain", "failed"),
        ("history:quiet", "failed"),
    ];
    let want: Vec<(String, String)> = want.map(|(a, b)| (a.into(), b.into())).into();
    assert_eq!(got, want);

    exec(pool, "DELETE FROM rustango_job_runs").await;
    let q = bare(pool).run_history(RunHistory::new().mode(HistoryMode::FailuresOnly));
    register(&q).await;
    q.dispatch(&Plain(Do::Succeed)).await.unwrap();
    q.dispatch(&Plain(Do::Fatal)).await.unwrap();
    drain(&q, pool).await;
    assert_eq!(outcomes(&rows(pool).await), ["failed"]);
}

/// A sealed job's own error text stays out of the history unless it asks.
async fn a_sealed_jobs_error_is_withheld(pool: &Pool) {
    std::env::set_var(
        "RUSTANGO_SECRET_KEY",
        "history-sealed-key-0123456789abcdef0123456789",
    );
    let q = recording(pool).await;
    for what in [Do::Fatal, Do::OkOnTry(2)] {
        q.dispatch(&Sealed(what)).await.unwrap();
    }
    q.dispatch(&SealedOpen(Do::Fatal)).await.unwrap();
    drain(&q, pool).await;
    let got = rows(pool).await;
    assert_eq!(got.len(), 4, "{got:#?}");
    assert_eq!(got.iter().filter(|r| r.outcome == "ok").count(), 1);
    for r in &got {
        let Some(error) = &r.error else {
            assert_eq!(r.outcome, "ok", "a lost error: {r:?}");
            continue;
        };
        if r.name == "history:sealed_open" {
            assert!(error.contains("broken: customer 42"), "{error}");
        } else {
            assert!(error.starts_with("withheld: "), "{error}");
            assert!(error.contains(" bytes, sha256 ") && !error.contains("customer"));
        }
    }
    // The dead row, which the Jobs page shows, withholds it too.
    let dead: Vec<(String, String)> = rustango::sql::raw_query_pool(
        "SELECT name, error FROM rustango_jobs_failed ORDER BY name",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(dead.len(), 2, "{dead:?}");
    for (name, error) in &dead {
        if name == "history:sealed_open" {
            assert!(error.contains("broken: customer 42"), "{error}");
        } else {
            assert!(error.starts_with("withheld: "), "{name}: {error}");
        }
    }
}

/// Without a dead-letter callback the worker logs a dead job's error: a
/// sealed job's only as its length and hash, unless it asks.
async fn a_sealed_jobs_error_stays_out_of_the_log(pool: &Pool) {
    std::env::set_var(
        "RUSTANGO_SECRET_KEY",
        "history-sealed-key-0123456789abcdef0123456789",
    );
    let _ = tracing::subscriber::set_global_default(Statements);
    WORKER_LOG.lock().unwrap().clear();
    let q = recording(pool).await;
    q.dispatch(&Sealed(Do::Fatal)).await.unwrap();
    q.dispatch(&SealedOpen(Do::Fatal)).await.unwrap();
    drain(&q, pool).await;
    let dead: Vec<String> = WORKER_LOG
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("no callback configured"))
        .cloned()
        .collect();
    assert_eq!(dead.len(), 2, "{dead:#?}");
    let open = dead.iter().filter(|l| l.contains("broken: customer 42"));
    assert_eq!(open.count(), 1, "{dead:#?}");
    let withheld = dead.iter().filter(|l| l.contains("withheld: "));
    assert_eq!(withheld.count(), 1, "{dead:#?}");
}

// ------------------------------------------------------------ off

static STATEMENTS: AtomicUsize = AtomicUsize::new(0);
static HISTORY_STATEMENTS: AtomicUsize = AtomicUsize::new(0);

/// The worker's log lines, for what they quote.
static WORKER_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Counts what the driver sends and keeps the worker's lines.
struct Statements;

impl tracing::Subscriber for Statements {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        m.target() == "sqlx::query" || m.target() == "rustango::jobs::pg"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, _: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{v:?}"));
            }
        }
        let mut text = Text(String::new());
        e.record(&mut text);
        if e.metadata().target() != "sqlx::query" {
            WORKER_LOG.lock().unwrap().push(text.0);
            return;
        }
        STATEMENTS.fetch_add(1, Ordering::SeqCst);
        if text.0.contains("rustango_job_runs") {
            HISTORY_STATEMENTS.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The driver's statements while one worker runs 20 good jobs, one that is
/// tried twice and a fatal one, and then sees an empty queue. No timer fires.
async fn statements_of(pool: &Pool, q: DatabaseJobQueue) -> (usize, usize) {
    let q = q.poll_interval(DAY).heartbeat_interval(DAY).no_reclaim();
    register(&q).await;
    // The first dispatch reads the tables' shape.
    for _ in 0..20 {
        q.dispatch(&Plain(Do::Succeed)).await.unwrap();
    }
    q.dispatch(&Plain(Do::OkOnTry(2))).await.unwrap();
    q.dispatch(&Plain(Do::Fatal)).await.unwrap();
    STATEMENTS.store(0, Ordering::SeqCst);
    HISTORY_STATEMENTS.store(0, Ordering::SeqCst);
    q.start().await;
    let seen = || {
        (
            STATEMENTS.load(Ordering::SeqCst),
            HISTORY_STATEMENTS.load(Ordering::SeqCst),
        )
    };
    // Quiet for a second, at most 30: counting rows here would count too.
    let (mut last, mut since) = (seen(), Instant::now());
    let end = Instant::now() + Duration::from_secs(30);
    while since.elapsed() < Duration::from_secs(1) || last.0 == 0 {
        assert!(Instant::now() < end, "the worker never came to rest");
        tokio::time::sleep(Duration::from_millis(50)).await;
        if seen() != last {
            (last, since) = (seen(), Instant::now());
        }
    }
    let seen = last;
    assert_eq!(count(pool, "rustango_jobs").await, 0, "still running");
    q.shutdown().await;
    seen
}

/// Off costs nothing: as many statements as on a table made before the
/// history, and none names its table.
async fn off_sends_the_same_statements(pool: &Pool) {
    let _ = tracing::subscriber::set_global_default(Statements);
    let q = || DatabaseJobQueue::with_workers(pool.clone(), 1);
    // The first round also opens connections.
    statements_of(pool, q()).await;
    let off = statements_of(pool, q()).await;
    let on = statements_of(pool, q().run_history(RunHistory::new())).await;
    drop_runs(pool).await;
    exec(pool, "ALTER TABLE rustango_jobs DROP COLUMN started_at").await;
    let before = statements_of(pool, q()).await;
    println!(
        "{}: off {off:?}, on {on:?}, before {before:?}",
        pool.dialect().name()
    );
    assert!(off.0 >= 42, "the statements were not counted: {off:?}");
    assert_eq!(off, before);
    assert_eq!(off.1, 0, "the history's table was named");
    assert!(on.1 > 0);
}

// ------------------------------------------------------------ clean-up

/// `n` runs of `queue` that ended `age` ago.
async fn old_runs(pool: &Pool, queue: Option<&str>, outcome: &str, age: Duration, n: usize) {
    let at = Utc::now() - chrono::Duration::from_std(age).unwrap();
    let d = pool.dialect();
    for chunk in (0..n).collect::<Vec<_>>().chunks(100) {
        let mut binds = Vec::new();
        let mut bind = |v| {
            binds.push(v);
            d.placeholder(binds.len())
        };
        let values: Vec<String> = chunk
            .iter()
            .map(|_| {
                let queue =
                    queue.map_or("NULL".to_owned(), |q| bind(SqlValue::String(q.to_owned())));
                let outcome = bind(SqlValue::String(outcome.to_owned()));
                let started = bind(SqlValue::DateTime(at));
                let finished = bind(SqlValue::DateTime(at));
                format!("(1, 1, 'n', {queue}, {outcome}, {started}, {finished}, 1, 'w')")
            })
            .collect();
        let sql = format!(
            "INSERT INTO rustango_job_runs (job_id, attempt, name, queue_name, outcome, \
             started_at, finished_at, duration_us, worker) VALUES {}",
            values.join(", ")
        );
        rustango::sql::raw_execute_pool(&sql, binds, pool)
            .await
            .expect("old runs");
    }
}

/// Old rows of each outcome are measured by their own age.
async fn each_outcome_has_its_age(pool: &Pool) {
    for outcome in ["ok", "retry", "failed", "lost"] {
        old_runs(pool, None, outcome, 6 * DAY, 1).await;
        old_runs(pool, Some("mail"), outcome, 8 * DAY, 1).await;
        old_runs(pool, None, outcome, 91 * DAY, 1).await;
    }
    let gone = DatabaseJobQueue::purge_runs(pool, &RunHistory::new()).await;
    assert_eq!(gone.unwrap(), 5);
    let left = rows(pool).await;
    assert_eq!(left.iter().filter(|r| r.outcome == "ok").count(), 1);
    assert_eq!(left.len(), 7);
    let short = RunHistory::new().keep_ok(DAY).keep_failures(DAY);
    let gone = DatabaseJobQueue::purge_runs(pool, &short).await;
    assert_eq!(gone.unwrap(), 7);
    drop_runs(pool).await;
    let missing = DatabaseJobQueue::purge_runs(pool, &short).await;
    assert!(matches!(missing, Err(JobError::TableMissing { .. })));
}

fn fast(q: DatabaseJobQueue) -> DatabaseJobQueue {
    let ms = Duration::from_millis;
    q.clean_up_pace([ms(20), ms(50), ms(200), ms(20)])
}

/// A queue cleans up by itself, without its reclaim, only its own rows, and
/// keeps dead jobs unless told.
async fn a_queue_deletes_only_its_own_old_rows(pool: &Pool) {
    old_runs(pool, Some("mail"), "ok", 3 * DAY, 1200).await;
    old_runs(pool, Some("slow"), "ok", 3 * DAY, 5).await;
    old_runs(pool, None, "ok", 3 * DAY, 5).await;
    let dead = |at: Duration| {
        let at = Utc::now() - chrono::Duration::from_std(at).unwrap();
        let d = pool.dialect();
        let sql = format!(
            "INSERT INTO rustango_jobs_failed (job_id, name, payload, attempts, error, failed_at, \
             queue_name) VALUES (1, 'n', {}, 1, 'e', {}, 'mail')",
            d.placeholder(1),
            d.placeholder(2)
        );
        let binds = vec![
            SqlValue::Json(serde_json::json!({})),
            SqlValue::DateTime(at),
        ];
        async move {
            rustango::sql::raw_execute_pool(&sql, binds, pool)
                .await
                .expect("a dead job")
        }
    };
    dead(400 * DAY).await;
    let mail = fast(bare(pool))
        .queue_name("mail")
        .no_reclaim()
        .run_history(RunHistory::new().keep_ok(DAY));
    let slow = fast(bare(pool))
        .queue_name("slow")
        .run_history(RunHistory::new().keep_ok(30 * DAY));
    mail.start().await;
    slow.start().await;
    wait_count(pool, "rustango_job_runs WHERE queue_name = 'mail'", 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    mail.shutdown().await;
    slow.shutdown().await;
    assert_eq!(count(pool, "rustango_job_runs").await, 10);
    assert_eq!(count(pool, "rustango_jobs_failed").await, 1);

    dead(DAY).await;
    let asked = fast(bare(pool))
        .queue_name("mail")
        .purge_failed_after(90 * DAY);
    asked.start().await;
    wait_count(pool, "rustango_jobs_failed", 1).await;
    asked.shutdown().await;
}

/// Switched off: nothing new, and the old rows still go.
async fn off_still_deletes_old_rows(pool: &Pool) {
    old_runs(pool, None, "failed", 100 * DAY, 3).await;
    old_runs(pool, None, "failed", DAY, 1).await;
    let q = fast(bare(pool)).run_history(RunHistory::off());
    register(&q).await;
    q.dispatch(&Plain(Do::Fatal)).await.unwrap();
    q.start().await;
    wait_count(pool, "rustango_jobs", 0).await;
    wait_count(pool, "rustango_job_runs", 1).await;
    q.shutdown().await;
}

/// More old rows than one sweep's time allows: the next comes soon, so the
/// table levels off while rows keep coming.
async fn a_busy_history_levels_off(pool: &Pool) {
    old_runs(pool, None, "ok", 8 * DAY, 3000).await;
    let ms = Duration::from_millis;
    // One batch a sweep; without the short wait the next were a day away.
    let q = bare(pool)
        .run_history(RunHistory::new())
        .clean_up_pace([ms(10), DAY, ms(0), ms(30)]);
    q.start().await;
    for _ in 0..10 {
        old_runs(pool, None, "ok", 8 * DAY, 100).await;
        tokio::time::sleep(ms(30)).await;
    }
    let started = Instant::now();
    while count(pool, "rustango_job_runs").await >= 500 {
        assert!(started.elapsed() < Duration::from_secs(20), "it only grows");
        tokio::time::sleep(ms(50)).await;
    }
    q.shutdown().await;
}

// ------------------------------------------------------------ reading

async fn queued(q: &DatabaseJobQueue, job: &impl Job) -> JobId {
    let done = q.enqueue(job, Dispatch::now()).await.expect("enqueue");
    done.id().clone()
}

/// Newest first, a page at a time, by any mix of conditions.
async fn runs_are_filtered_and_paged(pool: &Pool) {
    let q = recording(pool).await;
    let good = queued(&q, &Plain(Do::Succeed)).await;
    let tried = queued(&q, &OneTry(Do::Fatal)).await;
    let thrice = queued(&q, &Plain(Do::OkOnTry(3))).await;
    drain(&q, pool).await;
    let runs = |filter: RunFilter| async move {
        DatabaseJobQueue::runs(pool, &filter).await.expect("runs")
    };
    let all = runs(RunFilter::new()).await;
    assert_eq!((all.runs.len(), all.next), (5, None));
    assert!(all.runs.windows(2).all(|w| w[0].id > w[1].id));
    let first = &all.runs[4];
    assert_eq!((&first.job, first.outcome), (&good, RunOutcome::Ok));
    assert!(first.waited().is_some() && first.error.is_none());

    let mut seen = Vec::new();
    let mut filter = RunFilter::new().limit(2);
    loop {
        let page = runs(filter.clone()).await;
        assert!(page.runs.len() <= 2);
        seen.extend(page.runs);
        let Some(next) = page.next else { break };
        filter = filter.before(next);
    }
    assert_eq!(seen, all.runs, "pages lose or repeat a run");

    let of_job = runs(RunFilter::new().job(&thrice)).await.runs;
    let tries: Vec<u32> = of_job.iter().map(|r| r.attempt).collect();
    assert_eq!(tries, [3, 2, 1]);
    let two = runs(RunFilter::new().job(&good).job(&tried)).await.runs;
    assert_eq!(two.len(), 2);
    assert!(runs(RunFilter::new().job(&JobId::from("mem-7".to_owned())))
        .await
        .runs
        .is_empty());
    // The id's time counts: a recreated table reuses row ids.
    let reused = JobId::from(format!("{}-7", good.as_str().split('-').next().unwrap()));
    assert!(runs(RunFilter::new().job(&reused)).await.runs.is_empty());
    let failed = runs(RunFilter::new().outcome(RunOutcome::Failed))
        .await
        .runs;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "history:one_try");
    assert_eq!(
        runs(RunFilter::new().job_type("history:plain"))
            .await
            .runs
            .len(),
        4
    );
    assert!(runs(RunFilter::new().job_type("HISTORY:PLAIN"))
        .await
        .runs
        .is_empty());
    let end = all.runs[0].finished_at;
    let late = Duration::from_secs(60);
    assert!(runs(RunFilter::new().since(end + late))
        .await
        .runs
        .is_empty());
    assert_eq!(runs(RunFilter::new().since(end - late)).await.runs.len(), 5);
    assert_eq!(runs(RunFilter::new().until(end + late)).await.runs.len(), 5);

    let last = DatabaseJobQueue::last_runs(pool, &[thrice.clone(), tried, reused]).await;
    let last = last.unwrap();
    assert_eq!(last.len(), 2);
    assert_eq!(last[&thrice].attempt, 3);
}

async fn a_summary_counts_each_type(pool: &Pool) {
    let q = recording(pool).await;
    q.dispatch(&Plain(Do::Sleep(60))).await.unwrap();
    q.dispatch(&Plain(Do::OkOnTry(2))).await.unwrap();
    q.dispatch(&OneTry(Do::Fatal)).await.unwrap();
    drain(&q, pool).await;
    old_runs(pool, None, "ok", 3 * DAY, 2).await;
    let since = Utc::now() - chrono::Duration::days(1);
    let got = DatabaseJobQueue::run_summary(pool, since).await.unwrap();
    let names: Vec<(&str, u64, u64)> = got
        .iter()
        .map(|s| (s.name.as_str(), s.ok, s.failed))
        .collect();
    assert_eq!(names, [("history:one_try", 0, 1), ("history:plain", 2, 1)]);
    let plain = &got[1];
    assert!(plain.longest >= Duration::from_millis(60), "{plain:?}");
    assert!(plain.average >= Duration::from_millis(20) && plain.average < plain.longest);
    assert!(plain.last_run > since);
}

/// Said only of a job that is gone and whose newest run ended well.
async fn finished_means_it_ended_well(pool: &Pool) {
    let q = recording(pool).await;
    let good = queued(&q, &Plain(Do::OkOnTry(2))).await;
    let dead = queued(&q, &Plain(Do::Fatal)).await;
    drain(&q, pool).await;
    let state = |id: JobId| async move {
        let ids = [id.clone()];
        let mut found = DatabaseJobQueue::states(pool, &ids).await.expect("states");
        found.remove(&id)
    };
    assert!(matches!(
        state(good.clone()).await,
        Some(JobState::Finished { .. })
    ));
    assert!(matches!(
        state(dead.clone()).await,
        Some(JobState::Failed { .. })
    ));
    exec(pool, "DELETE FROM rustango_jobs_failed").await;
    assert_eq!(state(dead).await, None, "a deleted dead job");

    // One failed try, then cancelled while it waits.
    #[derive(Serialize, Deserialize)]
    struct Later;
    impl Job for Later {
        const NAME: &'static str = "history:later";
        fn retry_backoff(_: u32) -> Duration {
            DAY
        }
        async fn run(&self) -> Result<(), JobError> {
            Err(JobError::Retryable("later".into()))
        }
    }
    q.register::<Later>().await;
    let waiting = queued(&q, &Later).await;
    q.start().await;
    wait_count(pool, "rustango_job_runs WHERE name = 'history:later'", 1).await;
    q.shutdown().await;
    assert!(matches!(
        state(waiting.clone()).await,
        Some(JobState::Waiting { attempts: 1, .. })
    ));
    assert!(q.cancel(&waiting).await.unwrap());
    assert_eq!(state(waiting).await, None, "a cancelled job");

    // Without the table a finished job has no entry, as before.
    drop_runs(pool).await;
    assert_eq!(state(good).await, None);
    let missing = DatabaseJobQueue::runs(pool, &RunFilter::new()).await;
    assert!(matches!(missing, Err(JobError::TableMissing { .. })));
}

async fn forgetting_a_job_blanks_its_errors(pool: &Pool) {
    let q = recording(pool).await;
    let one = queued(&q, &Plain(Do::OkOnTry(3))).await;
    let other = queued(&q, &Plain(Do::Fatal)).await;
    drain(&q, pool).await;
    let changed = DatabaseJobQueue::forget_runs(pool, &one).await.unwrap();
    assert_eq!(changed, 2);
    let page = DatabaseJobQueue::runs(pool, &RunFilter::new())
        .await
        .unwrap();
    for run in page.runs {
        assert_eq!(run.error.is_some(), run.job == other, "{run:?}");
    }
}

tri_dialect_test!(
    setup: setup,
    sqlite: file,
    scenarios: [
        each_ending_writes_one_row,
        three_tries_are_three_rows,
        a_long_error_is_cut,
        a_dead_workers_run_is_lost_once,
        a_crash_on_the_last_try_is_lost_not_failed,
        a_stopped_workers_run_is_lost,
        a_slow_history_still_records_a_stop,
        a_failed_move_is_one_failed_row,
        jobs_run_without_the_table,
        jobs_run_when_the_insert_is_refused,
        a_table_that_appears_is_used,
        a_table_and_column_that_appear_are_used,
        a_failed_clean_up_is_tried_again_soon,
        a_locked_history_holds_no_job,
        a_late_commit_is_the_ending,
        an_unreadable_row_is_reclaimed,
        older_workers_and_tables_go_on,
        the_stricter_mode_wins,
        a_sealed_jobs_error_is_withheld,
        a_sealed_jobs_error_stays_out_of_the_log,
        off_sends_the_same_statements,
        each_outcome_has_its_age,
        a_queue_deletes_only_its_own_old_rows,
        off_still_deletes_old_rows,
        a_busy_history_levels_off,
        runs_are_filtered_and_paged,
        a_summary_counts_each_type,
        finished_means_it_ended_well,
        forgetting_a_job_blanks_its_errors,
    ],
);
