#![cfg(all(feature = "mysql", feature = "jobs-postgres", feature = "testkit"))]
//! v0.41 — live MySQL parity for the tri-dialect job queue.
//!
//! Mirrors `jobs_sqlite_live.rs`. MySQL 8.0+ uses `FOR UPDATE SKIP
//! LOCKED` for atomic multi-worker pickup (same path as Postgres);
//! this test proves the queue end-to-end against a real `mysql://`
//! pool.
//!
//! Reads `MYSQL_TEST_URL`. If unset, every test returns silently so
//! `cargo test` stays green offline. CI / local devs run
//!
//!   docker compose up -d mysql
//!   export MYSQL_TEST_URL=mysql://rustango:rustango@127.0.0.1:3406/rustango_test
//!
//! to actually exercise these paths.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustango::jobs::pg::PgJobQueue;
use rustango::jobs::{Job, JobError, JobQueue, JobRegistry, JobSink};
use rustango::sql::Pool;
use serde::{Deserialize, Serialize};

/// Serialize MySQL tests within this binary. `rustango_jobs` is a
/// shared table and `cargo test` would otherwise run these in
/// parallel — one test's `DROP TABLE` would yank rows another test
/// just dispatched. The PG/SQLite suites avoid this with file-backed
/// or schema-isolated DBs; MySQL doesn't have an equivalently cheap
/// per-test isolation, so a process-wide lock is the simplest fix.
fn serial_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn mysql_pool() -> Option<Pool> {
    // Skips without a URL, unless the run requires mysql.
    let url = rustango::testkit::matrix::live_url("MYSQL_TEST_URL", "mysql")?;
    let mp = rustango::sql::MySqlPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("mysql connect");
    let _ = sqlx::query("DROP TABLE IF EXISTS rustango_jobs")
        .execute(&mp)
        .await;
    let pool = Pool::Mysql(mp);
    PgJobQueue::ensure_table(&pool)
        .await
        .expect("ensure rustango_jobs");
    Some(pool)
}

static RAN_DISPATCH: AtomicUsize = AtomicUsize::new(0);
static RAN_PENDING: AtomicUsize = AtomicUsize::new(0);

#[derive(Serialize, Deserialize)]
struct MysqlDispatchInc;

impl Job for MysqlDispatchInc {
    const NAME: &'static str = "mysql_live:dispatch_inc";
    async fn run(&self) -> Result<(), JobError> {
        RAN_DISPATCH.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct MysqlClaimNoop;

impl Job for MysqlClaimNoop {
    const NAME: &'static str = "mysql_live:claim_noop";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct MysqlPendingInc;

impl Job for MysqlPendingInc {
    const NAME: &'static str = "mysql_live:pending_inc";
    async fn run(&self) -> Result<(), JobError> {
        RAN_PENDING.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn dispatch_persists_and_runs_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = mysql_pool().await else {
        return;
    };
    RAN_DISPATCH.store(0, Ordering::SeqCst);

    let q = Arc::new(
        PgJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(50)),
    );
    q.register::<MysqlDispatchInc>().await;
    q.start().await;

    q.dispatch(&MysqlDispatchInc).await.expect("dispatch");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while RAN_DISPATCH.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    q.shutdown().await;
    assert_eq!(
        RAN_DISPATCH.load(Ordering::SeqCst),
        1,
        "job should have run exactly once on mysql"
    );
}

#[tokio::test]
async fn reclaim_stuck_jobs_pool_resets_old_locks_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = mysql_pool().await else {
        return;
    };
    // The only variant in a mysql-only build.
    #[allow(irrefutable_let_patterns)]
    let Pool::Mysql(my) = &pool
    else {
        unreachable!()
    };
    // MySQL `rustango_jobs.locked_at` is `DATETIME(6)`; bind as
    // `chrono::DateTime<Utc>` which sqlx encodes cleanly. The
    // SQLite test uses ISO-8601 strings because SQLite stores the
    // column as TEXT.
    let stuck_time: chrono::DateTime<chrono::Utc> =
        chrono::Utc::now() - chrono::Duration::hours(24);
    sqlx::query(
        "INSERT INTO rustango_jobs \
         (name, payload, max_attempts, run_at, locked_at, locked_by) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind("stuck:demo")
    .bind("{}")
    .bind(5_i32)
    .bind(stuck_time)
    .bind(stuck_time)
    .bind("crashed_worker")
    .execute(my)
    .await
    .expect("seed stuck row");

    let reclaimed = PgJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(1))
        .await
        .expect("reclaim_stuck_jobs");
    assert_eq!(reclaimed, 1, "should have reclaimed the one stuck row");

    let locked_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT locked_at FROM rustango_jobs WHERE name = ?")
            .bind("stuck:demo")
            .fetch_one(my)
            .await
            .expect("fetch locked_at");
    assert!(
        locked_at.is_none(),
        "locked_at should be NULL after reclaim"
    );

    let again = PgJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(1))
        .await
        .expect("second sweep");
    assert_eq!(again, 0, "no stuck rows on second sweep");
}

#[tokio::test]
async fn pending_count_decreases_as_workers_run_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = mysql_pool().await else {
        return;
    };
    RAN_PENDING.store(0, Ordering::SeqCst);

    let q = Arc::new(
        PgJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(50)),
    );
    q.register::<MysqlPendingInc>().await;

    for _ in 0..3 {
        q.dispatch(&MysqlPendingInc).await.expect("dispatch");
    }
    let pending_before = q.pending_count().await;
    assert_eq!(pending_before, 3, "three pending jobs before start");

    q.start().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while q.pending_count().await > 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    q.shutdown().await;
    assert_eq!(
        q.pending_count().await,
        0,
        "all jobs drained from mysql queue"
    );
    assert_eq!(
        RAN_PENDING.load(Ordering::SeqCst),
        3,
        "all three jobs should have run"
    );
}

/// A claim runs at READ COMMITTED, so it takes no gap locks: workers
/// polling a queue whose rows are all locked never hold up a dispatch's
/// insert. Sampled from `innodb_trx` while the claims loop.
#[tokio::test]
async fn claims_take_no_gap_locks_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = mysql_pool().await else {
        return;
    };
    #[allow(irrefutable_let_patterns)]
    let Pool::Mysql(my) = &pool
    else {
        unreachable!()
    };
    // A claim is a few round trips, shorter than `innodb_trx`'s 0.1 s
    // refresh, so a sample could miss every one: a slow claim `UPDATE`
    // keeps each claim open across samples (dropped with the table).
    // Only a claim sets `locked_by` on a free row.
    sqlx::raw_sql(
        "CREATE TRIGGER rustango_jobs_slow_claim BEFORE UPDATE ON rustango_jobs \
         FOR EACH ROW DO IF(OLD.locked_by IS NULL AND NEW.locked_by IS NOT NULL, \
         SLEEP(0.25), 0)",
    )
    .execute(my)
    .await
    .expect("slow-claim trigger");
    let busy = chrono::Utc::now();
    for _ in 0..3 {
        sqlx::query(
            "INSERT INTO rustango_jobs (name, payload, max_attempts, locked_at, locked_by) \
             VALUES ('busy', '{}', 5, ?, 'elsewhere')",
        )
        .bind(busy)
        .execute(my)
        .await
        .expect("a locked row");
    }
    let q = PgJobQueue::with_workers(pool.clone(), 4).poll_interval(Duration::from_millis(5));
    q.register::<MysqlClaimNoop>().await;
    q.start().await;
    // Connections of their own: a claim sleeping on a pooled one must not
    // count as a wait of the insert.
    use sqlx::Connection as _;
    let options = my.connect_options();
    let connect = || sqlx::MySqlConnection::connect_with(&options);
    let mut writer = connect().await.expect("a writer's connection");
    let mut watcher = connect().await.expect("a watcher's connection");
    let (writer_id,): (u64,) = sqlx::query_as("SELECT CONNECTION_ID()")
        .fetch_one(&mut writer)
        .await
        .expect("connection id");
    let mut levels = std::collections::BTreeSet::new();
    let mut waited = Vec::new();
    let until = std::time::Instant::now() + Duration::from_secs(2);
    let insert = async {
        while std::time::Instant::now() < until {
            // The second is due: a claim that locks a row is one InnoDB lists.
            for (name, payload, run_at) in [
                ("later", "{}", chrono::Duration::hours(1)),
                (
                    "mysql_live:claim_noop",
                    "null",
                    -chrono::Duration::seconds(1),
                ),
            ] {
                sqlx::query(
                    "INSERT INTO rustango_jobs (name, payload, max_attempts, run_at) \
                     VALUES (?, ?, 5, ?)",
                )
                .bind(name)
                .bind(payload)
                .bind(chrono::Utc::now() + run_at)
                .execute(&mut writer)
                .await
                .expect("insert");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let watch = async {
        while std::time::Instant::now() < until {
            // InnoDB refreshes `innodb_trx` only when it was last read 0.1 s
            // ago; a gap lock would hold the insert for a claim's 0.25 s.
            tokio::time::sleep(Duration::from_millis(110)).await;
            let seen: Vec<(u64, String, String, Option<String>)> = sqlx::query_as(
                "SELECT t.trx_mysql_thread_id, t.trx_state, t.trx_isolation_level, t.trx_query \
                 FROM information_schema.innodb_trx t \
                 JOIN information_schema.processlist p ON p.id = t.trx_mysql_thread_id \
                 WHERE p.db = DATABASE() AND p.id <> CONNECTION_ID()",
            )
            .fetch_all(&mut watcher)
            .await
            .expect("innodb_trx");
            for (id, state, level, query) in seen {
                let query = query.unwrap_or_default();
                if id == writer_id && state == "LOCK WAIT" {
                    waited.push(query);
                    continue;
                }
                // Claims only: a finish's `DELETE` runs autocommit at the
                // session's own level.
                let text = query.replace('`', "");
                if text.contains("SLEEP(0.25)") || text.contains("attempt = (attempt + ") {
                    levels.insert(level);
                }
            }
        }
    };
    tokio::join!(insert, watch);
    q.shutdown().await;
    assert!(!levels.is_empty(), "no claim was seen in flight");
    assert_eq!(
        levels.into_iter().collect::<Vec<_>>(),
        ["READ COMMITTED"],
        "a claim ran at another level"
    );
    assert!(waited.is_empty(), "an insert waited for a lock: {waited:?}");
}
