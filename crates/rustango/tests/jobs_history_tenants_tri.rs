//! The run history of `TenantJobs`: each tenant's runs stay in its own
//! database or schema, and the registry gets none.
//!
//! Rows as in `jobs_tenant_tri`: SQLite files, MySQL and Postgres databases,
//! and Postgres schemas with and without tenant login roles.

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "jobs-postgres"))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustango::core::SqlValue;
use rustango::jobs::{
    DatabaseJobQueue, Dispatch, Job, JobError, JobRegistry, JobSink, RunFilter, RunHistory,
    TenantJobs,
};
use rustango::orm::audit::{with_tenant_source, AuditSource};
use rustango::sql::Pool;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use serde::{Deserialize, Serialize};

const DAY: Duration = Duration::from_secs(86_400);

#[derive(Serialize, Deserialize)]
struct Work;

impl Job for Work {
    const NAME: &'static str = "history_tenants:work";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Goes on until its worker is stopped.
#[derive(Serialize, Deserialize)]
struct Endless;

/// How many [`Endless`] jobs began.
static BEGUN: AtomicUsize = AtomicUsize::new(0);

impl Job for Endless {
    const NAME: &'static str = "history_tenants:endless";
    async fn run(&self) -> Result<(), JobError> {
        BEGUN.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}

/// Give tenant A an [`Endless`] job and wait until it runs. Its claim in the
/// database is not enough: a job that was only picked when the stop comes goes
/// back, with no run to record.
async fn start_endless<DB: TenantDb>(jobs: &TenantJobs, tt: &TwoTenants<DB>) {
    let before = BEGUN.load(Ordering::SeqCst);
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&Endless).await.unwrap();
    let started = Instant::now();
    while BEGUN.load(Ordering::SeqCst) == before {
        assert!(started.elapsed() < Duration::from_secs(20), "it never ran");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Workers that record, probe often and clean up every 100 ms.
async fn recording() -> TenantJobs {
    let ms = Duration::from_millis;
    let jobs = TenantJobs::new()
        .idle_poll_max(ms(200))
        .shutdown_grace(ms(300))
        .run_history(RunHistory::new())
        .clean_up_pace([ms(10), ms(100), ms(500), ms(50)]);
    jobs.register::<Work>().await;
    jobs.register::<Endless>().await;
    jobs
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
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// `(outcome, source)` of the runs in `pool`.
async fn runs(pool: &Pool) -> Vec<(String, Option<String>)> {
    let sql = "SELECT outcome, source FROM rustango_job_runs ORDER BY id";
    rustango::sql::raw_query_pool(sql, vec![], pool)
        .await
        .expect("runs")
}

/// A good run that ended 30 days ago.
async fn old_run(pool: &Pool) {
    let d = pool.dialect();
    let sql = format!(
        "INSERT INTO rustango_job_runs (job_id, attempt, name, outcome, started_at, \
         finished_at, duration_us, worker) VALUES (1, 1, 'old', 'ok', {}, {}, 1, 'w')",
        d.placeholder(1),
        d.placeholder(2)
    );
    let at = SqlValue::DateTime(chrono::Utc::now() - chrono::Duration::days(30));
    rustango::sql::raw_execute_pool(&sql, vec![at.clone(), at], pool)
        .await
        .expect("an old run");
}

/// Each tenant sees its own runs only; the registry has not even the table.
async fn each_tenant_has_its_own_history<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (a, b) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    let jobs = recording().await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    // Both by user 7 of tenant A: a name only A's own history may show.
    let user = || AuditSource::User { id: "7".into() };
    let slug = &tt.org(Side::A).slug;
    for (side, n) in [(Side::A, 3), (Side::B, 1)] {
        let q = jobs.for_org(tt.org(side), tt.pools()).await.unwrap();
        for _ in 0..n {
            with_tenant_source(user(), slug.clone(), q.dispatch(&Work))
                .await
                .unwrap();
        }
    }
    wait_count(&a, "rustango_job_runs", 3).await;
    wait_count(&b, "rustango_job_runs", 1).await;
    workers.shutdown().await;
    let by = |who: &str| ("ok".to_owned(), Some(who.to_owned()));
    assert_eq!(runs(&a).await, vec![by("user:7"); 3]);
    assert_eq!(runs(&b).await, [by("system")]);
    tt.assert_not_in_registry("rustango_job_runs").await;
}

/// A worker stopped in the middle of a run: one `lost` row, in the tenant.
async fn a_stopped_tenant_run_is_lost<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = tt.pool(Side::A).await.unwrap();
    let jobs = recording().await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    start_endless(&jobs, tt).await;
    workers.shutdown().await;
    let got = runs(&a).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "lost");
    wait_count(&a, "rustango_jobs WHERE locked_by IS NULL", 1).await;
}

/// Another session holds the tenant's history: the job a stop cut off is back
/// when the stop ends, not only at the next reclaim.
async fn a_locked_history_keeps_no_stopped_job<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = tt.pool(Side::A).await.unwrap();
    let jobs = recording().await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    start_endless(&jobs, tt).await;
    let lock = lock_runs(tt, &a).await;
    workers.shutdown().await;
    let back = count(&a, "rustango_jobs WHERE locked_by IS NULL").await;
    drop(lock);
    // SQLite has no lock on one table, so its run is recorded.
    let lost = i64::from(matches!(
        a.dialect().kind(),
        rustango::sql::DialectKind::Sqlite
    ));
    assert_eq!(back, 1, "the job waits for a reclaim");
    assert_eq!(count(&a, "rustango_job_runs").await, lost);
}

/// The history of tenant A, locked until this is dropped: its connection is
/// closed then, and never goes back to a pool.
#[allow(dead_code)]
enum Held {
    #[cfg(feature = "postgres")]
    Pg(rustango::sql::sqlx::PgConnection),
    #[cfg(feature = "mysql")]
    My(rustango::sql::sqlx::MySqlConnection),
    Nothing,
}

#[cfg_attr(not(feature = "postgres"), allow(unused_variables))]
async fn lock_runs<DB: TenantDb>(tt: &TwoTenants<DB>, a: &Pool) -> Held {
    #[cfg(feature = "mysql")]
    use rustango::sql::sqlx;
    #[cfg(feature = "postgres")]
    if let (Some(schema), Pool::Postgres(pg)) = (&tt.org(Side::A).schema_name, tt.registry()) {
        return lock_pg(&pg, &format!("\"{schema}\".rustango_job_runs")).await;
    }
    match a {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => lock_pg(pg, "rustango_job_runs").await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let mut conn = my.acquire().await.unwrap().detach();
            // As text: MySQL cannot prepare it.
            sqlx::raw_sql("LOCK TABLES rustango_job_runs WRITE")
                .execute(&mut conn)
                .await
                .unwrap();
            Held::My(conn)
        }
        _ => Held::Nothing,
    }
}

#[cfg(feature = "postgres")]
async fn lock_pg(pg: &rustango::sql::PgPool, table: &str) -> Held {
    use rustango::sql::sqlx;
    let mut conn = pg.acquire().await.unwrap().detach();
    let lock = format!("BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE");
    sqlx::raw_sql(sqlx::AssertSqlSafe(lock))
        .execute(&mut conn)
        .await
        .unwrap();
    Held::Pg(conn)
}

/// A schema tenant without the table, next to one in `public`: its jobs run,
/// and nothing is written to or deleted from `public`.
async fn a_missing_table_never_means_the_shared_one<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let Some(schema) = tt.org(Side::A).schema_name.clone() else {
        return;
    };
    let registry = tt.registry();
    DatabaseJobQueue::ensure_table(&registry).await.unwrap();
    old_run(&registry).await;
    let drop = format!("DROP TABLE \"{schema}\".rustango_job_runs");
    rustango::sql::raw_execute_pool(&drop, vec![], &registry)
        .await
        .unwrap();
    let a = tt.pool(Side::A).await.unwrap();

    let jobs = recording().await.purge_failed_after(DAY);
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    for _ in 0..3 {
        q.dispatch(&Work).await.unwrap();
    }
    wait_count(&a, "rustango_jobs", 0).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    workers.shutdown().await;
    let shared: Vec<(String,)> =
        rustango::sql::raw_query_pool("SELECT name FROM rustango_job_runs", vec![], &registry)
            .await
            .unwrap();
    assert_eq!(shared, [("old".to_owned(),)], "public's history changed");
    let purge = DatabaseJobQueue::purge_runs(&a, &RunHistory::new()).await;
    assert!(
        matches!(purge, Err(JobError::TableMissing { .. })),
        "{purge:?}"
    );
    let read = DatabaseJobQueue::runs(&a, &RunFilter::new()).await;
    assert!(
        matches!(read, Err(JobError::TableMissing { .. })),
        "{read:?}"
    );
    let gone = q.enqueue(&Work, Dispatch::now()).await.unwrap();
    let states = DatabaseJobQueue::states(&a, &[gone.id().clone()]).await;
    assert_eq!(states.unwrap().len(), 1);
}

/// Workers clean up each active tenant; a suspended one waits for
/// `purge_runs`.
async fn old_runs_of_active_tenants_go<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (a, b) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    old_run(&a).await;
    old_run(&b).await;
    let mut org = tt.org(Side::B).clone();
    org.active = false;
    org.save(&tt.registry()).await.expect("suspend b");
    let jobs = recording().await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    wait_count(&a, "rustango_job_runs", 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    workers.shutdown().await;
    assert_eq!(count(&b, "rustango_job_runs").await, 1);
    let gone = DatabaseJobQueue::purge_runs(&b, &RunHistory::new()).await;
    assert_eq!(gone.unwrap(), 1);
}

macro_rules! arm {
    ($name:ident, $db:ty, $ctor:ident) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            std::env::set_var("RUSTANGO_HOST_GEN_CHECK_SECS", "0");
            let _guard = rustango::testkit::matrix::live_lock().lock().await;
            let Some(tt) = TwoTenants::<$db>::$ctor(stringify!($name))
                .await
                .expect("two-tenant fixture")
            else {
                return;
            };
            super::$name(&tt).await;
        }
    };
}

macro_rules! rows {
    ($($name:ident),* $(,)?) => {
        #[cfg(feature = "sqlite")]
        mod sqlite {
            use super::*;
            $( arm!($name, rustango::sql::sqlx::Sqlite, database); )*
        }
        #[cfg(feature = "mysql")]
        mod mysql {
            use super::*;
            $( arm!($name, rustango::sql::sqlx::MySql, database); )*
        }
        #[cfg(feature = "postgres")]
        mod postgres_database {
            use super::*;
            $( arm!($name, rustango::sql::sqlx::Postgres, database); )*
        }
        #[cfg(feature = "postgres")]
        mod postgres_schema {
            use super::*;
            $( arm!($name, rustango::sql::sqlx::Postgres, schema); )*
        }
        #[cfg(feature = "postgres")]
        mod postgres_schema_no_roles {
            use super::*;
            $( arm!($name, rustango::sql::sqlx::Postgres, schema_without_roles); )*
        }
    };
}

rows! {
    each_tenant_has_its_own_history,
    a_stopped_tenant_run_is_lost,
    a_locked_history_keeps_no_stopped_job,
    a_missing_table_never_means_the_shared_one,
    old_runs_of_active_tenants_go,
}
