//! `TenantJobs`: one supervisor runs every active tenant's jobs on its own
//! pool, follows the registry, and never evicts a request pool.
//!
//! Rows: SQLite files, MySQL and Postgres databases, and Postgres schemas
//! with and without tenant login roles. A row skips when its server is not
//! configured. Each test sets how often the registry fingerprint is read, so
//! run it under nextest (one process per test).

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "jobs-postgres"))]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use rustango::core::tenant::{Org, TenantSlug};
use rustango::jobs::pg::PgJobQueue;
use rustango::jobs::{
    Dispatch, Job, JobCtx, JobError, JobQueue, JobRegistry, JobSink, TenantJobs, UniqueKey,
};
use rustango::sql::Pool;
use rustango::tenancy::{TenantDb, TenantPools};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use serde::{Deserialize, Serialize};

/// Which fixture a scenario runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum Row {
    Sqlite,
    MySql,
    PgDatabase,
    PgSchema,
    PgSchemaNoRoles,
}

impl Row {
    fn schema(self) -> bool {
        matches!(self, Row::PgSchema | Row::PgSchemaNoRoles)
    }
}

#[derive(Serialize, Deserialize)]
struct Mark {
    tag: String,
}

impl Job for Mark {
    const NAME: &'static str = "jobs_tenant_tri:mark";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Fails for good: its tenant shows on the dead letter.
#[derive(Serialize, Deserialize)]
struct Boom;

impl Job for Boom {
    const NAME: &'static str = "jobs_tenant_tri:boom";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("boom".into()))
    }
}

/// Never ends by itself and ignores the stop signal.
#[derive(Serialize, Deserialize)]
struct Stuck;

impl Job for Stuck {
    const NAME: &'static str = "jobs_tenant_tri:stuck";
    async fn run(&self) -> Result<(), JobError> {
        tokio::time::sleep(Duration::from_secs(120)).await;
        Ok(())
    }
}

/// Sleeps a while; counts how many run at once.
#[derive(Serialize, Deserialize)]
struct Slow {
    tag: String,
}

impl Job for Slow {
    const NAME: &'static str = "jobs_tenant_tri:slow";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Runs until the test sets [`HOLD_OPEN`].
#[derive(Serialize, Deserialize)]
struct Hold;

impl Job for Hold {
    const NAME: &'static str = "jobs_tenant_tri:hold";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

static HOLD_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HOLD_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One finished `Mark` or `Slow`.
#[derive(Debug, Clone)]
struct Ran {
    tag: String,
    tenant: Option<TenantSlug>,
    /// The `warehouse` alias the job's own code sees.
    warehouse: Option<String>,
    at: Instant,
}

/// One dead letter: its tenant and the `warehouse` alias the callback sees.
#[derive(Debug, Clone)]
struct Dead {
    tenant: Option<TenantSlug>,
    warehouse: Option<String>,
}

static RAN: Mutex<Vec<Ran>> = Mutex::new(Vec::new());
static DEAD: Mutex<Vec<Dead>> = Mutex::new(Vec::new());
static STUCK_STARTED: Mutex<usize> = Mutex::new(0);
/// `Slow` jobs running now, and the most seen at once.
static SLOW_NOW: Mutex<(usize, usize)> = Mutex::new((0, 0));

/// Every test starts from empty records.
fn clear_records() {
    RAN.lock().unwrap().clear();
    DEAD.lock().unwrap().clear();
    *STUCK_STARTED.lock().unwrap() = 0;
    *SLOW_NOW.lock().unwrap() = (0, 0);
    HOLD_STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
    HOLD_OPEN.store(false, std::sync::atomic::Ordering::SeqCst);
}

fn warehouse() -> Option<String> {
    rustango::sql::tenant_schema("warehouse", &rustango::sql::CurrentTask).ok()
}

fn ran(tag: &str) -> Vec<Ran> {
    RAN.lock()
        .unwrap()
        .iter()
        .filter(|r| r.tag == tag)
        .cloned()
        .collect()
}

/// Workers that probe an idle tenant at least every 300 ms.
fn tenant_jobs() -> TenantJobs {
    TenantJobs::new()
        .idle_poll_max(Duration::from_millis(300))
        .shutdown_grace(Duration::from_secs(1))
}

async fn register(jobs: &TenantJobs) {
    jobs.register_with(|m: Mark, ctx: JobCtx| async move {
        RAN.lock().unwrap().push(Ran {
            tag: m.tag,
            tenant: ctx.tenant().map(|t| t.slug().clone()),
            warehouse: warehouse(),
            at: Instant::now(),
        });
        Ok(())
    })
    .await;
    jobs.register_with(|s: Slow, ctx: JobCtx| async move {
        {
            let mut now = SLOW_NOW.lock().unwrap();
            now.0 += 1;
            now.1 = now.1.max(now.0);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        SLOW_NOW.lock().unwrap().0 -= 1;
        RAN.lock().unwrap().push(Ran {
            tag: s.tag,
            tenant: ctx.tenant().map(|t| t.slug().clone()),
            warehouse: None,
            at: Instant::now(),
        });
        Ok(())
    })
    .await;
    jobs.register::<Boom>().await;
    jobs.register_with(|_: Stuck, _ctx| async move {
        *STUCK_STARTED.lock().unwrap() += 1;
        tokio::time::sleep(Duration::from_secs(120)).await;
        Ok(())
    })
    .await;
    jobs.register_with(|_: Hold, _ctx| async move {
        use std::sync::atomic::Ordering;
        HOLD_STARTED.store(true, Ordering::SeqCst);
        while !HOLD_OPEN.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    })
    .await;
    jobs.on_dead_letter(|dl| async move {
        DEAD.lock().unwrap().push(Dead {
            tenant: dl.tenant.clone(),
            warehouse: warehouse(),
        });
    })
    .await;
}

/// A job written straight into `pool`'s table, as another process would:
/// nothing in this process is woken.
async fn dispatch_direct<T: Job>(pool: &Pool, job: &T) {
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(job)
        .await
        .expect("dispatch into the tenant's table");
}

fn mark(tag: &str) -> Mark {
    Mark { tag: tag.into() }
}

async fn wait_until(limit: Duration, f: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

/// Write `org` to the registry, as an operator in another process would.
async fn save<DB: TenantDb>(tt: &TwoTenants<DB>, org: &Org) {
    org.clone().save(&tt.registry()).await.expect("save org");
}

async fn set_active<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, active: bool) -> Org {
    let mut org = tt.org(side).clone();
    org.active = active;
    save(tt, &org).await;
    org
}

async fn pending(pool: &Pool) -> usize {
    PgJobQueue::with_workers(pool.clone(), 0)
        .pending_count()
        .await
}

// ------------------------------------------------------------ following the registry

/// A tenant activated in this process gets workers at once, without a
/// restart. The fingerprint poll is off: only the write's nudge reaches it.
async fn new_tenant_gets_workers_on_nudge<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    set_active(tt, Side::B, false).await;
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(300)).await;
    dispatch_direct(&tt.pool(Side::B).await.unwrap(), &mark("b1")).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(ran("b1").is_empty(), "an inactive tenant's job ran");

    set_active(tt, Side::B, true).await;
    rustango::tenancy::invalidate_org_cache();
    let found = wait_until(Duration::from_secs(10), || !ran("b1").is_empty()).await;
    workers.shutdown().await;
    assert!(found, "the activated tenant got no workers");
    assert_eq!(ran("b1")[0].tenant, Some(tt.tenant_slug(Side::B)));
}

/// Another process activates a tenant (no nudge here): the registry
/// fingerprint finds it before the list ages out.
async fn reactivated_tenant_found_by_fingerprint<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    // Fingerprint every 3 s, list re-read every 6 s.
    set_active(tt, Side::B, false).await;
    let jobs = tenant_jobs();
    register(&jobs).await;
    let started = Instant::now();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(500)).await;
    set_active(tt, Side::B, true).await;
    dispatch_direct(&tt.pool(Side::B).await.unwrap(), &mark("b1")).await;
    let limit = Duration::from_millis(5200).saturating_sub(started.elapsed());
    let found = wait_until(limit, || !ran("b1").is_empty()).await;
    workers.shutdown().await;
    assert!(found, "the fingerprint did not bring the tenant back");
}

/// A deactivated tenant's queued jobs pause, the other tenant's run, and
/// they resume when it is active again.
async fn removed_tenant_stops_then_resumes<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    qa.dispatch(&mark("a1")).await.unwrap();
    assert!(wait_until(Duration::from_secs(5), || !ran("a1").is_empty()).await);

    set_active(tt, Side::A, false).await;
    rustango::tenancy::invalidate_org_cache();
    tokio::time::sleep(Duration::from_millis(300)).await;
    dispatch_direct(&tt.pool(Side::A).await.unwrap(), &mark("a2")).await;
    dispatch_direct(&tt.pool(Side::B).await.unwrap(), &mark("b2")).await;
    assert!(
        wait_until(Duration::from_secs(5), || !ran("b2").is_empty()).await,
        "the active tenant stopped too"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(ran("a2").is_empty(), "a deactivated tenant's job ran");

    set_active(tt, Side::A, true).await;
    rustango::tenancy::invalidate_org_cache();
    let resumed = wait_until(Duration::from_secs(5), || !ran("a2").is_empty()).await;
    workers.shutdown().await;
    assert!(resumed, "the reactivated tenant's job never ran");
}

/// A tenant moved to another database by another process: its next job
/// runs there, within the list's age bound (2 s here), with no nudge.
async fn edited_database_url_reaches_supervisor<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row.schema() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (url, _db) = if DB::BACKEND == rustango::core::tenant::BackendKind::Sqlite {
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("moved.db").display()
        );
        (url, None)
    } else {
        let admin = rustango::testkit::matrix::Backend::of_tenant(DB::BACKEND)
            .admin_url("edited_database_url_reaches_supervisor")
            .expect("the fixture's server");
        let db = rustango::testkit::matrix::ScratchDb::try_create(&admin, "rgo_jt_moved")
            .await
            .expect("scratch database");
        (db.url().to_owned(), Some(db))
    };
    let moved = Pool::connect(&url).await.unwrap();
    PgJobQueue::ensure_table(&moved).await.unwrap();
    dispatch_direct(&moved, &mark("moved")).await;

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut org = tt.org(Side::A).clone();
    org.database_url = Some(url);
    save(tt, &org).await;
    let found = wait_until(Duration::from_secs(8), || !ran("moved").is_empty()).await;
    workers.shutdown().await;
    tt.pools().close_tenant(&org.slug).await;
    let left = pending(&moved).await;
    moved.close().await;
    assert!(
        found,
        "the moved tenant's job never ran on its new database"
    );
    assert_eq!(ran("moved")[0].tenant, Some(tt.tenant_slug(Side::A)));
    assert_eq!(left, 0);
}

/// A tenant whose pools were closed (rotated, invalidated) runs its next
/// job on a new pool: the workers hold no pool between turns.
async fn closed_tenant_pool_is_replaced<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&mark("a1")).await.unwrap();
    assert!(wait_until(Duration::from_secs(5), || !ran("a1").is_empty()).await);
    assert!(tt.pools().close_tenant(tt.slug(Side::A)).await);
    dispatch_direct(&tt.pool(Side::A).await.unwrap(), &mark("a2")).await;
    let found = wait_until(Duration::from_secs(5), || !ran("a2").is_empty()).await;
    workers.shutdown().await;
    assert!(found, "the job after the pool was closed never ran");
}

/// One tenant that cannot connect never holds up the other, even with a
/// single worker.
async fn broken_tenant_does_not_stop_others<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row.schema() {
        return;
    }
    let url = tt.org(Side::A).database_url.clone().unwrap();
    let broken = if url.starts_with("sqlite:") {
        url.replace(".db?", "-missing.db?")
    } else {
        let (base, _) = url.rsplit_once('/').unwrap();
        format!("{base}/rgo_jt_missing_{}", std::process::id())
    };
    let mut org = tt.org(Side::A).clone();
    org.database_url = Some(broken);
    save(tt, &org).await;
    tt.pools().close_tenant(&org.slug).await;
    rustango::tenancy::invalidate_org_cache();

    let jobs = tenant_jobs().workers(std::num::NonZeroUsize::MIN);
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let b = tt.pool(Side::B).await.unwrap();
    for n in 0..5 {
        dispatch_direct(&b, &mark(&format!("b{n}"))).await;
    }
    let all = wait_until(Duration::from_secs(10), || {
        (0..5).all(|n| !ran(&format!("b{n}")).is_empty())
    })
    .await;
    workers.shutdown().await;
    assert!(all, "a broken tenant held up the healthy one");
}

/// A schema tenant missing its job tables, with `public` on its path,
/// never claims `public`'s jobs, even after another tenant's tables were read.
async fn schema_tenant_without_tables_does_not_claim_from_public<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    row: Row,
) {
    if row != Row::PgSchemaNoRoles {
        return;
    }
    let registry = tt.registry();
    PgJobQueue::ensure_table(&registry).await.unwrap();
    dispatch_direct(&registry, &mark("public")).await;
    let schema = tt.org(Side::A).schema_name.clone().unwrap();
    rustango::sql::raw_execute_pool(
        &format!("DROP TABLE \"{schema}\".rustango_jobs, \"{schema}\".rustango_jobs_failed"),
        Vec::new(),
        &registry,
    )
    .await
    .unwrap();
    set_active(tt, Side::A, false).await;

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    dispatch_direct(&tt.pool(Side::B).await.unwrap(), &mark("b1")).await;
    assert!(wait_until(Duration::from_secs(5), || !ran("b1").is_empty()).await);
    set_active(tt, Side::A, true).await;
    rustango::tenancy::invalidate_org_cache();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    workers.shutdown().await;
    assert!(ran("public").is_empty(), "a schema tenant ran public's job");
    assert_eq!(pending(&registry).await, 1, "public's job was claimed");
}

/// A job dispatched inside a block on the tenant's pool is rolled back with
/// it, and runs after a commit.
#[cfg(feature = "test_utils")]
async fn dispatch_joins_request_block<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    use rustango::sql::ExecError;
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let tenant = tt.tenant(Side::A).await.unwrap();
    let q = jobs.on(&tenant);
    let rolled: Result<(), ExecError> = rustango::sql::atomic(tenant.pool(), move |_tx| {
        Box::pin(async move {
            q.dispatch(&mark("rolled")).await.expect("dispatch");
            Err(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
        })
    })
    .await;
    assert!(rolled.is_err());
    let q = jobs.on(&tenant);
    rustango::sql::atomic(tenant.pool(), move |_tx| {
        Box::pin(async move {
            q.dispatch(&mark("kept")).await.expect("dispatch");
            Ok::<_, ExecError>(())
        })
    })
    .await
    .expect("commit");
    let found = wait_until(Duration::from_secs(5), || !ran("kept").is_empty()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    workers.shutdown().await;
    assert!(found, "the committed job never ran");
    assert!(ran("rolled").is_empty(), "a rolled-back job ran");
    assert_eq!(pending(tenant.pool()).await, 0);
}

/// A dispatch for tenant B made while tenant A's names are in scope runs
/// with B's names, both when the queue stores them and when a row carries
/// A's names anyway.
async fn job_runs_with_target_tenant_names<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    use rustango::sql::SchemaSource as _;
    if !row.schema() {
        return;
    }
    let rule = rustango::tenancy::SchemaAliasRule::new(
        r"^(?P<prefix>t[ab]_[0-9]+_[0-9]+)$",
        rustango::tenancy::NoTenant::Error,
        [("warehouse", "{prefix}_dw")],
    )
    .expect("rule");
    rustango::testkit::reset_schema_aliases();
    rustango::tenancy::install_schema_aliases(rule).expect("install");
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            rustango::testkit::reset_schema_aliases();
        }
    }
    let _reset = Reset;
    let (schema_a, schema_b) = (
        tt.org(Side::A).schema_name.clone().unwrap(),
        tt.org(Side::B).schema_name.clone().unwrap(),
    );
    let names_a = tt.pool(Side::A).await.unwrap().schema_names();

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    // The queue stores B's names.
    let qb = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
    rustango::sql::with_schema_names(names_a.clone(), async {
        qb.dispatch(&mark("stored")).await.unwrap();
    })
    .await;
    // A pool with no tenant tag keeps A's names in B's row.
    let sep = if tt.registry_url().contains('?') {
        '&'
    } else {
        '?'
    };
    let untagged = Pool::connect(&format!(
        "{}{sep}options=-c%20search_path%3D{schema_b}",
        tt.registry_url()
    ))
    .await
    .unwrap();
    rustango::sql::with_schema_names(names_a, async {
        dispatch_direct(&untagged, &mark("carried")).await;
        dispatch_direct(&untagged, &Boom).await;
    })
    .await;
    untagged.close().await;
    let found = wait_until(Duration::from_secs(5), || {
        !ran("stored").is_empty() && !ran("carried").is_empty() && !DEAD.lock().unwrap().is_empty()
    })
    .await;
    workers.shutdown().await;
    assert!(found, "the jobs never ran");
    let want = Some(format!("{schema_b}_dw"));
    assert_ne!(want, Some(format!("{schema_a}_dw")));
    assert_eq!(ran("stored")[0].warehouse, want, "stored names");
    assert_eq!(ran("carried")[0].warehouse, want, "carried names");
    assert_eq!(DEAD.lock().unwrap()[0].warehouse, want, "dead-letter names");
}

/// The job context and the dead letter name the tenant by registry id, so a
/// re-provisioned tenant with the same slug is told apart.
async fn ctx_tenant_and_dead_letter_carry_org_id<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    qa.dispatch(&mark("a1")).await.unwrap();
    qa.dispatch(&Boom).await.unwrap();
    let both = wait_until(Duration::from_secs(5), || {
        !ran("a1").is_empty() && !DEAD.lock().unwrap().is_empty()
    })
    .await;
    assert!(both, "the jobs never finished");
    assert_eq!(ran("a1")[0].tenant, Some(tt.tenant_slug(Side::A)));
    assert_eq!(
        DEAD.lock().unwrap()[0].tenant,
        Some(tt.tenant_slug(Side::A))
    );

    let heir = tt.heir_of_a().await.unwrap();
    rustango::tenancy::invalidate_org_cache();
    dispatch_direct(&tt.pool(Side::A).await.unwrap(), &mark("heir")).await;
    let found = wait_until(Duration::from_secs(5), || !ran("heir").is_empty()).await;
    workers.shutdown().await;
    assert!(found, "the heir's job never ran");
    let got = ran("heir")[0].tenant.clone().expect("a tenant");
    assert_eq!(got, TenantSlug::of(&heir).unwrap());
    assert_ne!(got, tt.tenant_slug(Side::A));
}

/// The framework's email job runs on tenant workers through the same
/// register and dispatch helpers as any queue.
#[cfg(feature = "email")]
async fn framework_email_job_runs_on_tenant_workers<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    use rustango::email::jobs::{dispatch_email, register_email_job, EmailJobConfig};
    let mailer = std::sync::Arc::new(rustango::email::InMemoryMailer::new());
    let jobs = tenant_jobs();
    register_email_job(&jobs, EmailJobConfig::new(mailer.clone())).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let email = rustango::email::Email::new()
        .to("ann@example.com")
        .subject("hi")
        .body("hello");
    dispatch_email(&q, &email).await.unwrap();
    let sent = wait_until(Duration::from_secs(5), || mailer.sent().len() == 1).await;
    workers.shutdown().await;
    assert!(sent, "the email job never ran");
}

/// A tenant a migration run left failed is parked in a binary that serves
/// no requests, and resumes once a later run applies.
async fn worker_only_binary_respects_maintenance<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let registry = tt.registry();
    let d = registry.dialect();
    let table = d.quote_ident("__rustango_tenant_migrations__");
    rustango::sql::raw_execute_pool(
        &format!(
            "CREATE TABLE IF NOT EXISTS {table} (slug VARCHAR(200) PRIMARY KEY, \
             state VARCHAR(16) NOT NULL, head VARCHAR(200), error_class VARCHAR(64), \
             run_id VARCHAR(64))"
        ),
        Vec::new(),
        &registry,
    )
    .await
    .unwrap();
    let put = |state: &'static str, run: &'static str| {
        let (registry, table) = (registry.clone(), table.clone());
        let slug = tt.slug(Side::A).to_owned();
        async move {
            let d = registry.dialect();
            rustango::sql::raw_execute_pool(
                &format!("DELETE FROM {table} WHERE slug = {}", d.placeholder(1)),
                vec![slug.clone().into()],
                &registry,
            )
            .await
            .unwrap();
            rustango::sql::raw_execute_pool(
                &format!(
                    "INSERT INTO {table} (slug, state, run_id) VALUES ({}, {}, {})",
                    d.placeholder(1),
                    d.placeholder(2),
                    d.placeholder(3)
                ),
                vec![slug.into(), state.into(), run.into()],
                &registry,
            )
            .await
            .unwrap();
        }
    };
    // Taken before the tenant is parked: its pool is refused after.
    let pool_a = tt.pool(Side::A).await.unwrap();
    put("failed", "run-1").await;

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    dispatch_direct(&pool_a, &mark("a1")).await;
    dispatch_direct(&tt.pool(Side::B).await.unwrap(), &mark("b1")).await;
    assert!(
        wait_until(Duration::from_secs(5), || !ran("b1").is_empty()).await,
        "the healthy tenant's job never ran"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(ran("a1").is_empty(), "a tenant in maintenance ran a job");

    put("applied", "run-2").await;
    let resumed = wait_until(Duration::from_secs(12), || !ran("a1").is_empty()).await;
    workers.shutdown().await;
    assert!(resumed, "the tenant never left maintenance");
}

/// Stuck jobs on both tenants are stopped under one grace period, not one
/// per tenant, and handed back on their own pools.
async fn shutdown_grace_is_one_deadline<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    for side in [Side::A, Side::B] {
        jobs.for_org(tt.org(side), tt.pools())
            .await
            .unwrap()
            .dispatch(&Stuck)
            .await
            .unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(5), || *STUCK_STARTED.lock().unwrap()
            == 2)
        .await
    );
    let started = Instant::now();
    workers.shutdown().await;
    let took = started.elapsed();
    assert!(took < Duration::from_millis(1700), "shutdown took {took:?}");
    for side in [Side::A, Side::B] {
        assert_eq!(
            pending(&tt.pool(side).await.unwrap()).await,
            1,
            "{side:?}'s job handed back"
        );
    }
}

/// A sweep over more tenants than the pool cache holds leaves the cached
/// request pool in place, and the job workers' probes do too.
async fn background_pool_neither_evicts_nor_creates<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row.schema() {
        return;
    }
    let config = rustango::tenancy::TenantPoolsConfig::default().with_max_cached_database_pools(1);
    let pools = std::sync::Arc::new(
        TenantPools::new(DB::connect_registry(tt.registry_url()).await.unwrap()).config(config),
    );
    let (a, b) = (tt.org(Side::A), tt.org(Side::B));
    pools.scoped_pool(a).await.unwrap();
    let sweep = rustango::tenancy::for_each_tenant(&pools, |_, pool| async move {
        pending(&pool).await;
        Ok::<_, std::convert::Infallible>(())
    })
    .await
    .unwrap();
    assert_eq!(sweep.succeeded(), 2);
    pools.invalidate(&b.slug).await;
    assert_eq!(
        pools.cached_database_pool_count().await,
        1,
        "the sweep evicted A"
    );

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(pools.clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    workers.shutdown().await;
    pools.invalidate(&b.slug).await;
    assert_eq!(
        pools.cached_database_pool_count().await,
        1,
        "a probe evicted A"
    );
    assert!(
        jobs.probe_stats().own_pools > 0,
        "B was probed on a pool of its own"
    );

    if row == Row::Sqlite {
        let mut gone = b.clone();
        let path = tempfile::tempdir().unwrap().path().join("gone.db");
        gone.database_url = Some(format!("sqlite://{}?mode=rwc", path.display()));
        let got = rustango::tenancy::with_tenant(&pools, &gone, |_| async {}).await;
        assert!(got.is_err(), "a missing SQLite tenant opened");
        assert!(!path.exists(), "a sweep created a tenant's file");
    }
    pools.registry_pool().close().await;
}

/// Idle tenants are probed at their backoff cap: 400 ms ±10 % for two
/// tenants over 3 s is about 15 probes; a loop would make thousands, a
/// stalled supervisor none after the first.
async fn idle_tenants_are_probed_at_their_cap<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().idle_poll_max(Duration::from_millis(400));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_secs(3)).await;
    workers.shutdown().await;
    let probes = jobs.probe_stats().probes;
    assert!((10..=20).contains(&probes), "{probes} probes in 3 s");
}

/// The supervisor's loop beats while it turns, also with no work; a hung
/// loop stops beating, which `/health` of `run-workers` reports.
async fn supervisor_beats_until_it_hangs<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let limit = Duration::from_millis(1500);
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(workers.beat_within(limit), "a running loop stopped beating");
    }
    workers.hang();
    tokio::time::sleep(limit + Duration::from_millis(500)).await;
    assert!(!workers.beat_within(limit), "a hung loop still beats");
    drop(workers);
}

/// Two processes' workers on the same tenants run each job once: the
/// claim, not the worker id, makes a row one worker's.
async fn two_supervisors_run_each_job_once<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let n = std::num::NonZeroUsize::new(2).unwrap();
    let (one, two) = (tenant_jobs().per_tenant(n), tenant_jobs().per_tenant(n));
    register(&one).await;
    register(&two).await;
    let w1 = one.start(tt.pools().clone()).await.expect("start");
    let w2 = two.start(tt.pools().clone()).await.expect("start");
    let a = tt.pool(Side::A).await.unwrap();
    for i in 0..20 {
        dispatch_direct(&a, &mark(&format!("j{i}"))).await;
    }
    let all = wait_until(Duration::from_secs(15), || {
        (0..20).all(|i| !ran(&format!("j{i}")).is_empty())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    w1.shutdown().await;
    w2.shutdown().await;
    assert!(all, "not every job ran");
    for i in 0..20 {
        assert_eq!(ran(&format!("j{i}")).len(), 1, "job j{i} ran twice");
    }
}

/// A delayed job runs when due, not at the next idle backoff step.
async fn delayed_job_runs_on_time<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().idle_poll_max(Duration::from_secs(60));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let started = Instant::now();
    q.dispatch_at(
        &mark("later"),
        chrono::Utc::now() + chrono::Duration::milliseconds(1500),
    )
    .await
    .unwrap();
    let found = wait_until(Duration::from_secs(5), || !ran("later").is_empty()).await;
    let took = started.elapsed();
    workers.shutdown().await;
    assert!(found, "the delayed job never ran");
    assert!(
        (Duration::from_millis(1300)..Duration::from_millis(2600)).contains(&took),
        "ran after {took:?}"
    );
}

/// The next probe is planned at a known due time, never after it; only a
/// poll's wait has jitter, which made half of these late.
async fn known_due_time_gets_no_jitter<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    const JOBS: i64 = 10;
    let jobs = tenant_jobs().idle_poll_max(Duration::from_secs(60));
    register(&jobs).await;
    let first = chrono::Utc::now() + chrono::Duration::milliseconds(1000);
    for side in [Side::A, Side::B] {
        let q = jobs.for_org(tt.org(side), tt.pools()).await.unwrap();
        for n in 0..JOBS {
            let when = first + chrono::Duration::milliseconds(300 * n);
            q.dispatch_at(&mark("timed"), when).await.unwrap();
        }
    }
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    // The first probes are spread over a start; a wake makes them now.
    for side in [Side::A, Side::B] {
        let q = jobs.for_org(tt.org(side), tt.pools()).await.unwrap();
        q.dispatch(&mark("wake")).await.unwrap();
    }
    let all = wait_until(Duration::from_secs(15), || {
        ran("timed").len() == 2 * usize::try_from(JOBS).unwrap()
    })
    .await;
    workers.shutdown().await;
    assert!(all, "{} of the timed jobs ran", ran("timed").len());
    assert_eq!(jobs.probe_stats().planned_late, Duration::ZERO);
}

// ------------------------------------------------------------ follow-ups and unknown jobs

/// Queues a `Mark` for its own tenant inside a block on `ctx.pool()`.
#[derive(Serialize, Deserialize)]
struct Chain {
    tag: String,
}

impl Job for Chain {
    const NAME: &'static str = "jobs_tenant_tri:chain";
    const MAX_ATTEMPTS: u32 = 2;
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(50)
    }
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// A job's follow-up goes to its own tenant and wakes it; a run that rolls
/// back leaves none, and one with no handler is refused.
async fn follow_up_stays_on_its_tenant<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().idle_poll_max(Duration::from_secs(60));
    register(&jobs).await;
    jobs.register_with(|job: Chain, ctx: JobCtx| async move {
        assert!(ctx.enqueue(&Later, Dispatch::now()).await.is_err());
        let first = ctx.attempt() == 1;
        let inside = ctx.clone();
        let block = rustango::sql::atomic(ctx.pool().expect("a tenant's"), move |_tx| {
            Box::pin(async move {
                inside
                    .enqueue(&mark(&job.tag), Dispatch::now())
                    .await
                    .expect("enqueue");
                if first {
                    return Err(rustango::sql::ExecError::Driver(
                        rustango::sql::sqlx::Error::RowNotFound,
                    ));
                }
                Ok(())
            })
        })
        .await;
        block.map_err(|e| JobError::Retryable(e.to_string()))
    })
    .await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    for (side, tag) in [(Side::A, "a"), (Side::B, "b")] {
        let q = jobs.for_org(tt.org(side), tt.pools()).await.unwrap();
        q.dispatch(&Chain { tag: tag.into() }).await.unwrap();
    }
    let both = wait_until(Duration::from_secs(10), || {
        !ran("a").is_empty() && !ran("b").is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    workers.shutdown().await;
    assert!(both, "a follow-up never ran");
    for (side, tag) in [(Side::A, "a"), (Side::B, "b")] {
        let got = ran(tag);
        assert_eq!(got.len(), 1, "the rolled-back follow-up ran too");
        assert_eq!(got[0].tenant, Some(tt.tenant_slug(side)));
    }
}

/// Registered by some workers only.
#[derive(Serialize, Deserialize)]
struct Later;

impl Job for Later {
    const NAME: &'static str = "jobs_tenant_tri:later";
    async fn run(&self) -> Result<(), JobError> {
        RAN.lock().unwrap().push(Ran {
            tag: "later".into(),
            tenant: None,
            warehouse: None,
            at: Instant::now(),
        });
        Ok(())
    }
}

/// `(attempt, locked)` of each row of `pool`'s job table.
async fn job_rows(pool: &Pool) -> Vec<(i32, bool)> {
    let sql = "SELECT attempt, CASE WHEN locked_at IS NULL THEN 0 ELSE 1 END \
               FROM rustango_jobs ORDER BY id";
    let rows: Vec<(i32, i32)> = rustango::sql::raw_query_pool(sql, Vec::new(), pool)
        .await
        .unwrap();
    rows.into_iter()
        .map(|(n, locked)| (n, locked == 1))
        .collect()
}

/// Workers without a job's handler hand its row back at once, neither spin
/// on it nor let it hide the next due time, and workers with one run it.
async fn unknown_job_is_left_to_other_workers<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().idle_poll_max(Duration::from_secs(60));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let a = tt.pool(Side::A).await.unwrap();
    dispatch_direct(&a, &Later).await;
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    // Idle polls fall at about 1, 3 and 7 s: only the due time gives 4.5.
    let started = Instant::now();
    let due = Dispatch::after(Duration::from_millis(4500));
    q.enqueue(&mark("timed"), due).await.unwrap();
    q.dispatch(&mark("behind")).await.unwrap();
    assert!(wait_until(Duration::from_secs(5), || !ran("behind").is_empty()).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let rows = job_rows(&a).await;
    let timed = wait_until(Duration::from_secs(10), || !ran("timed").is_empty()).await;
    let took = started.elapsed();
    let probes = jobs.probe_stats().probes;

    let other = tenant_jobs();
    register(&other).await;
    other.register::<Later>().await;
    let others = other.start(tt.pools().clone()).await.expect("start");
    let found = wait_until(Duration::from_secs(5), || !ran("later").is_empty()).await;
    others.shutdown().await;
    // A handler registered later takes the name back.
    jobs.register::<Later>().await;
    q.dispatch(&Later).await.unwrap();
    let late = wait_until(Duration::from_secs(5), || ran("later").len() == 2).await;
    workers.shutdown().await;
    assert_eq!(rows, [(0, false), (0, false)], "held or charged");
    assert!(timed, "the delayed job never ran");
    assert!(took < Duration::from_millis(6000), "ran after {took:?}");
    assert!(probes < 40, "{probes} probes: the row is picked in a loop");
    assert!(found, "the workers with the handler never ran it");
    assert!(late, "the handler registered later never ran");
}

// ------------------------------------------------------------ ready hooks

/// Hook calls per tenant slug.
type Calls = std::sync::Arc<Mutex<std::collections::HashMap<String, usize>>>;

fn calls(calls: &Calls, slug: &str) -> usize {
    calls.lock().unwrap().get(slug).copied().unwrap_or_default()
}

/// Count a call of `slug`'s hook; its number, from 1.
fn call(calls: &Calls, slug: &str) -> usize {
    let mut all = calls.lock().unwrap();
    let n = all.entry(slug.to_owned()).or_default();
    *n += 1;
    *n
}

/// The hook runs once per tenant and can queue its first job, also for a
/// tenant activated and for one migrated while the workers run.
async fn ready_hook_runs_when_tables_are_ready<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let a = tt
        .pools()
        .ddl_pool(tt.org(Side::A))
        .await
        .expect("ddl pool");
    for table in ["rustango_jobs", "rustango_jobs_failed"] {
        rustango::testkit::matrix::drop_table(&a, table).await;
    }
    set_active(tt, Side::B, false).await;
    let jobs = tenant_jobs();
    register(&jobs).await;
    let seen = Calls::default();
    let count = seen.clone();
    jobs.on_tenant_ready(move |ready| {
        let count = count.clone();
        async move {
            let slug = ready.tenant().slug().slug.clone();
            call(&count, &slug);
            let inside = ready.clone();
            let first = Dispatch::now().unique(UniqueKey::new("first")?);
            rustango::sql::atomic(ready.pool(), move |_tx| {
                Box::pin(async move {
                    inside.enqueue(&mark(&slug), first).await.expect("enqueue");
                    Ok(())
                })
            })
            .await
            .map_err(JobError::Store)
        }
    });
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let early = seen.lock().unwrap().clone();

    set_active(tt, Side::B, true).await;
    rustango::tenancy::invalidate_org_cache();
    PgJobQueue::ensure_table(&a).await.unwrap();
    let both = wait_until(Duration::from_secs(15), || {
        !ran(tt.slug(Side::A)).is_empty() && !ran(tt.slug(Side::B)).is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    workers.shutdown().await;
    assert!(early.is_empty(), "ran before the tables: {early:?}");
    assert!(both, "a hook's job never ran: {:?}", seen.lock().unwrap());
    for side in [Side::A, Side::B] {
        assert_eq!(calls(&seen, tt.slug(side)), 1, "once per tenant");
        assert_eq!(ran(tt.slug(side))[0].tenant, Some(tt.tenant_slug(side)));
    }
}

/// A hook that fails, then panics, is tried again until it returns `Ok`;
/// its tenant's jobs run meanwhile and a hook that worked is not repeated.
async fn failing_ready_hook_is_retried<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let (bad, good) = (Calls::default(), Calls::default());
    let (count, slug_a) = (bad.clone(), tt.slug(Side::A).to_owned());
    jobs.on_tenant_ready(move |ready| {
        let slug = ready.tenant().slug().slug.clone();
        let (n, fails) = (call(&count, &slug), slug == slug_a);
        async move {
            match n {
                1 if fails => Err(JobError::Retryable("not yet".into())),
                2 if fails => panic!("not yet either"),
                _ => Ok(()),
            }
        }
    });
    let count = good.clone();
    jobs.on_tenant_ready(move |ready| {
        call(&count, &ready.tenant().slug().slug);
        async { Ok(()) }
    });
    let (a, b) = (tt.slug(Side::A), tt.slug(Side::B));
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&mark("a1")).await.unwrap();
    let ran_early = wait_until(Duration::from_secs(5), || !ran("a1").is_empty()).await;
    let tries_then = calls(&bad, a);
    let mended = wait_until(Duration::from_secs(10), || calls(&bad, a) == 3).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    workers.shutdown().await;
    assert!(ran_early && tries_then < 3, "its jobs waited for the hook");
    assert!(mended, "{} tries", calls(&bad, a));
    assert_eq!((calls(&bad, a), calls(&bad, b)), (3, 1));
    assert_eq!((calls(&good, a), calls(&good, b)), (1, 1));
}

/// A hook that hangs holds up neither the other tenant, even with one
/// worker, nor a shutdown.
async fn hanging_ready_hook_holds_no_other_tenant<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().workers(std::num::NonZeroUsize::MIN);
    register(&jobs).await;
    let seen = Calls::default();
    let (count, slug_a) = (seen.clone(), tt.slug(Side::A).to_owned());
    jobs.on_tenant_ready(move |ready| {
        let slug = ready.tenant().slug().slug.clone();
        call(&count, &slug);
        let hangs = slug == slug_a;
        async move {
            if hangs {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    });
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let hung = wait_until(Duration::from_secs(5), || {
        calls(&seen, tt.slug(Side::A)) == 1
    })
    .await;
    let b = tt.pool(Side::B).await.unwrap();
    dispatch_direct(&b, &mark("b1")).await;
    let found = wait_until(Duration::from_secs(5), || !ran("b1").is_empty()).await;
    let ready = calls(&seen, tt.slug(Side::B));
    let stopping = Instant::now();
    workers.shutdown().await;
    assert!(hung && found, "the other tenant waited for the hook");
    assert_eq!(ready, 1);
    assert!(stopping.elapsed() < Duration::from_secs(3), "slow shutdown");
}

/// `start` twice is refused while running, and works again after shutdown.
async fn one_running_set_per_tenant_jobs<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    assert!(jobs.start(tt.pools().clone()).await.is_err());
    workers.shutdown().await;
    workers.shutdown().await;
    let again = jobs.start(tt.pools().clone()).await.expect("start again");
    again.shutdown().await;
}

/// An org never read from the registry has no id: refused.
async fn for_org_refuses_an_org_without_id<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let mut org = tt.org(Side::A).clone();
    org.id = rustango::sql::Auto::Unset;
    let got = tenant_jobs().for_org(&org, tt.pools()).await;
    assert!(matches!(
        got,
        Err(rustango::tenancy::TenancyError::Validation(_))
    ));
}

// ------------------------------------------------------------ turns and slots

/// One tenant slot, many slices in a row: the tenant is re-queued after
/// each, though the next probe starts as the last slice ends.
async fn back_to_back_slices_on_one_tenant_slot<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().idle_poll_max(Duration::from_secs(60));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let a = tt.pool(Side::A).await.unwrap();
    for i in 0..40 {
        dispatch_direct(&a, &mark(&format!("s{i}"))).await;
    }
    // The only wake: every later slice must follow by itself.
    let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    qa.dispatch(&mark("s40")).await.unwrap();
    let all = wait_until(Duration::from_secs(20), || {
        (0..=40).all(|i| !ran(&format!("s{i}")).is_empty())
    })
    .await;
    workers.shutdown().await;
    let left = (0..=40)
        .filter(|i| ran(&format!("s{i}")).is_empty())
        .count();
    assert!(all, "{left} jobs never ran: the tenant was not re-queued");
}

/// A tenant removed and back within the grace waits for its old turn to
/// end, so it never runs more than its slots; its next job then runs.
async fn readded_tenant_waits_for_its_old_turn<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().shutdown_grace(Duration::from_secs(2));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    qa.dispatch(&Stuck).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || *STUCK_STARTED.lock().unwrap()
            == 1)
        .await
    );
    set_active(tt, Side::A, false).await;
    rustango::tenancy::invalidate_org_cache();
    let removed = Instant::now();
    tokio::time::sleep(Duration::from_millis(200)).await;
    set_active(tt, Side::A, true).await;
    rustango::tenancy::invalidate_org_cache();
    // Due before the stuck row, so it is claimed first once a slot frees.
    PgJobQueue::with_workers(tt.pool(Side::A).await.unwrap(), 0)
        .allow_unregistered_dispatch()
        .dispatch_at(
            &mark("after"),
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .await
        .unwrap();
    let found = wait_until(Duration::from_secs(8), || !ran("after").is_empty()).await;
    workers.shutdown().await;
    assert!(found, "the tenant's job never ran after its old turn ended");
    let waited = ran("after")[0].at - removed;
    assert!(
        waited >= Duration::from_millis(1500),
        "ran {waited:?} after the removal, beside its old turn"
    );
}

/// A tenant renamed in the registry runs its next job under the new slug.
async fn renamed_tenant_runs_under_its_new_slug<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    qa.dispatch(&mark("a1")).await.unwrap();
    assert!(wait_until(Duration::from_secs(5), || !ran("a1").is_empty()).await);
    let mut org = tt.org(Side::A).clone();
    org.slug = format!("{}-renamed", org.slug);
    save(tt, &org).await;
    rustango::tenancy::invalidate_org_cache();
    tokio::time::sleep(Duration::from_millis(300)).await;
    dispatch_direct(&tt.pool(Side::A).await.unwrap(), &mark("a2")).await;
    let found = wait_until(Duration::from_secs(5), || !ran("a2").is_empty()).await;
    workers.shutdown().await;
    assert!(found, "the renamed tenant's job never ran");
    assert_eq!(ran("a2")[0].tenant, TenantSlug::of(&org), "the old slug");
}

/// A tenant whose job table does not answer holds a probe slot, never the
/// only worker: the other tenant's jobs still run at once.
// SQLite alone has no lock to hold: the test returns at once.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unreachable_code, unused_variables, dropping_copy_types)
)]
async fn hanging_probe_holds_no_worker<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    let a = tt.pool(Side::A).await.unwrap();
    #[cfg_attr(not(feature = "postgres"), allow(unused_variables))]
    let schema = tt.org(Side::A).schema_name.clone();
    let lock = match (row, &a) {
        #[cfg(feature = "postgres")]
        (Row::PgDatabase, Pool::Postgres(pg)) => lock_pg(pg.clone(), "rustango_jobs".into()).await,
        #[cfg(feature = "postgres")]
        (Row::PgSchema | Row::PgSchemaNoRoles, _) => {
            let Pool::Postgres(registry) = tt.registry() else {
                unreachable!()
            };
            let table = format!("\"{}\".rustango_jobs", schema.unwrap());
            lock_pg(registry, table).await
        }
        #[cfg(feature = "mysql")]
        (Row::MySql, Pool::Mysql(my)) => {
            // Its own connection, closed on drop: the lock never goes back to the pool.
            let mut conn = my.acquire().await.unwrap().detach();
            // Text protocol: MySQL cannot prepare `LOCK TABLES`.
            rustango::sql::sqlx::raw_sql("LOCK TABLES rustango_jobs WRITE")
                .execute(&mut conn)
                .await
                .unwrap();
            Held::My(conn)
        }
        _ => return,
    };
    let jobs = tenant_jobs().workers(std::num::NonZeroUsize::MIN);
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(700)).await;
    let qb = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
    let sent = Instant::now();
    qb.dispatch(&mark("b1")).await.unwrap();
    let found = wait_until(Duration::from_secs(8), || !ran("b1").is_empty()).await;
    let took = sent.elapsed();
    drop(lock);
    workers.shutdown().await;
    assert!(found, "the healthy tenant's job never ran");
    assert!(
        took < Duration::from_millis(2500),
        "it waited {took:?} behind a probe"
    );
}

/// `table` locked by a transaction left open.
#[cfg(feature = "postgres")]
async fn lock_pg(pg: rustango::sql::PgPool, table: String) -> Held {
    let mut tx = pg.begin().await.unwrap();
    rustango::sql::sqlx::query(rustango::sql::sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    Held::Pg(tx)
}

/// A lock held for [`hanging_probe_holds_no_worker`]; dropping it frees the table.
#[allow(dead_code)]
enum Held {
    #[cfg(feature = "postgres")]
    Pg(rustango::sql::DbTx<'static, rustango::sql::sqlx::Postgres>),
    #[cfg(feature = "mysql")]
    My(rustango::sql::sqlx::MySqlConnection),
}

/// Job workers never set up a schema tenant's role (that writes to the
/// registry): a tenant whose role lost its rights waits for
/// `ensure-tenant-roles`, and the other tenant runs.
#[cfg(feature = "postgres")]
async fn workers_never_set_up_a_tenant_role<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row != Row::PgSchema {
        return;
    }
    let registry = tt.registry();
    let schema = tt.org(Side::A).schema_name.clone().unwrap();
    let roles: Vec<(String,)> = rustango::sql::raw_query_pool(
        "SELECT rolname::text FROM pg_roles WHERE rolname LIKE 'rgo\\_t\\_%' \
         AND has_schema_privilege(rolname, $1, 'USAGE')",
        vec![schema.clone().into()],
        &registry,
    )
    .await
    .unwrap();
    assert_eq!(roles.len(), 1, "{roles:?}");
    let role = roles[0].0.clone();
    rustango::sql::raw_execute_pool(
        &format!("REVOKE USAGE ON SCHEMA \"{schema}\" FROM \"{role}\""),
        Vec::new(),
        &registry,
    )
    .await
    .unwrap();
    tt.pools().close_tenant(tt.slug(Side::A)).await;
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    dispatch_direct(&ddl, &mark("a1")).await;
    ddl.close().await;

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let qb = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
    qb.dispatch(&mark("b1")).await.unwrap();
    assert!(wait_until(Duration::from_secs(5), || !ran("b1").is_empty()).await);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    workers.shutdown().await;
    let usable: Vec<(bool,)> = rustango::sql::raw_query_pool(
        "SELECT has_schema_privilege($1, $2, 'USAGE')",
        vec![role.into(), schema.into()],
        &registry,
    )
    .await
    .unwrap();
    assert!(!usable[0].0, "a worker granted the role its rights back");
    assert!(
        ran("a1").is_empty(),
        "a tenant with no role rights ran a job"
    );
}

#[cfg(not(feature = "postgres"))]
async fn workers_never_set_up_a_tenant_role<DB: TenantDb>(_tt: &TwoTenants<DB>, _row: Row) {}

/// A schema tenant whose role loses its rights while its turn waits for
/// the only worker: the slice's pool is refused, never set up.
#[cfg(feature = "postgres")]
async fn waiting_turn_never_sets_up_a_role<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    use std::sync::atomic::Ordering;
    if row != Row::PgSchema {
        return;
    }
    let registry = tt.registry();
    let schema = tt.org(Side::A).schema_name.clone().unwrap();
    let roles: Vec<(String,)> = rustango::sql::raw_query_pool(
        "SELECT rolname::text FROM pg_roles WHERE rolname LIKE 'rgo\\_t\\_%' \
         AND has_schema_privilege(rolname, $1, 'USAGE')",
        vec![schema.clone().into()],
        &registry,
    )
    .await
    .unwrap();
    assert_eq!(roles.len(), 1, "{roles:?}");
    let role = roles[0].0.clone();

    let jobs = tenant_jobs().workers(std::num::NonZeroUsize::MIN);
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let qb = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
    qb.dispatch(&Hold).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || HOLD_STARTED
            .load(Ordering::SeqCst))
        .await
    );
    // A has no cached pool: its turn probes, finds the job, then waits.
    tt.pools().close_tenant(tt.slug(Side::A)).await;
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    dispatch_direct(&ddl, &mark("a1")).await;
    ddl.close().await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    rustango::sql::raw_execute_pool(
        &format!("REVOKE USAGE ON SCHEMA \"{schema}\" FROM \"{role}\""),
        Vec::new(),
        &registry,
    )
    .await
    .unwrap();
    HOLD_OPEN.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    workers.shutdown().await;
    let usable: Vec<(bool,)> = rustango::sql::raw_query_pool(
        "SELECT has_schema_privilege($1, $2, 'USAGE')",
        vec![role.into(), schema.into()],
        &registry,
    )
    .await
    .unwrap();
    assert!(
        !usable[0].0,
        "the waiting turn granted the role its rights back"
    );
    assert!(
        ran("a1").is_empty(),
        "a tenant with no role rights ran a job"
    );
}

#[cfg(not(feature = "postgres"))]
async fn waiting_turn_never_sets_up_a_role<DB: TenantDb>(_tt: &TwoTenants<DB>, _row: Row) {}

/// A registry that does not answer never holds up a shutdown: the org
/// list read races the stop.
// SQLite's WAL registry never makes a reader wait on a writer (checked:
// `BEGIN EXCLUSIVE` still lets it read), so no lock can stall it.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unreachable_code, unused_variables, dropping_copy_types)
)]
async fn shutdown_is_not_held_by_a_slow_registry<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row == Row::Sqlite {
        return;
    }
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let Some(lock) = lock_orgs(tt).await else {
        return;
    };
    // The list read now waits on the lock.
    rustango::tenancy::invalidate_org_cache();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    workers.shutdown().await;
    let took = started.elapsed();
    drop(lock);
    assert!(took < Duration::from_millis(1700), "shutdown took {took:?}");
}

/// The registry's org table, locked until the guard is dropped, so a read of
/// it hangs; `None` on SQLite, where a reader never waits.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unreachable_code, unused_variables)
)]
async fn lock_orgs<DB: TenantDb>(tt: &TwoTenants<DB>) -> Option<Held> {
    match tt.registry() {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => Some(lock_pg(pg, "rustango_orgs".into()).await),
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            // Its own connection, closed on drop: the lock never goes back to the pool.
            let mut conn = my.acquire().await.unwrap().detach();
            rustango::sql::sqlx::raw_sql("LOCK TABLES rustango_orgs WRITE")
                .execute(&mut conn)
                .await
                .unwrap();
            Some(Held::My(conn))
        }
        _ => None,
    }
}

/// Workers need only the tenants' databases: while the registry does not
/// answer, jobs start as fast as before.
async fn jobs_run_on_while_the_registry_hangs<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row == Row::Sqlite {
        return;
    }
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&mark("before")).await.unwrap();
    assert!(wait_until(Duration::from_secs(5), || !ran("before").is_empty()).await);
    let lock = lock_orgs(tt).await;
    let mut slowest = Duration::ZERO;
    for n in 0..12 {
        let (tag, sent) = (format!("m{n}"), Instant::now());
        q.dispatch(&mark(&tag)).await.unwrap();
        assert!(wait_until(Duration::from_secs(15), || !ran(&tag).is_empty()).await);
        slowest = slowest.max(sent.elapsed());
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    drop(lock);
    workers.shutdown().await;
    assert!(
        slowest < Duration::from_secs(1),
        "a job waited {slowest:?} for the registry"
    );
}

/// Tenants beside A and B on a server that takes connections and never
/// answers, until the returned task is aborted.
async fn add_silent_tenants<DB: TenantDb>(tt: &TwoTenants<DB>) -> tokio::task::JoinHandle<()> {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let accepting = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((conn, _)) = silent.accept().await {
            open.push(conn);
        }
    });
    for n in 0..24 {
        let mut org = tt.org(Side::A).clone();
        // Past the kit's own ids, which a sequence would run into.
        org.id = rustango::sql::Auto::Set(100_000 + n);
        org.slug = format!("silent{n}");
        org.host_pattern = None;
        org.database_url = Some(at_port(org.database_url.as_deref().unwrap(), port));
        org.insert(&tt.registry()).await.expect("insert org");
    }
    accepting
}

/// `url` with its server replaced by one on this machine.
fn at_port(url: &str, port: u16) -> String {
    let (login, rest) = url.rsplit_once('@').unwrap();
    let (_, db) = rest.split_once('/').unwrap();
    format!("{login}@127.0.0.1:{port}/{db}")
}

/// The longest wait of `jobs` jobs, sent one after the other.
async fn slowest_job(q: &rustango::jobs::TenantQueue, tags: &str, jobs: usize) -> Duration {
    let mut slowest = Duration::ZERO;
    for n in 0..jobs {
        let (tag, sent) = (format!("{tags}{n}"), Instant::now());
        q.dispatch(&mark(&tag)).await.unwrap();
        assert!(wait_until(Duration::from_secs(60), || !ran(&tag).is_empty()).await);
        slowest = slowest.max(sent.elapsed());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    slowest
}

/// Many tenants on a server that takes connections and never answers: the
/// jobs of a healthy tenant still start at once.
// SQLite has no server to hang; schema tenants share the registry's.
async fn silent_tenants_hold_no_other_tenant<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row == Row::Sqlite || row.schema() {
        return;
    }
    let accepting = add_silent_tenants(tt).await;
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let slowest = slowest_job(&q, "m", 12).await;
    workers.shutdown().await;
    accepting.abort();
    assert!(
        slowest < Duration::from_secs(2),
        "a job waited {slowest:?} for tenants that do not answer"
    );
}

/// A tenant whose server answers late, each time, does not wait behind
/// tenants whose server never answers.
async fn late_tenant_passes_the_silent_ones<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    if row == Row::Sqlite || row.schema() {
        return;
    }
    let b = tt.org(Side::B).clone();
    let url = b.database_url.clone().unwrap();
    let jobs = tenant_jobs();
    register(&jobs).await;
    // Sends straight to the server: only the workers find it late.
    let q = jobs.for_org(&b, tt.pools()).await.unwrap();
    let late = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = late.local_addr().unwrap().port();
    let server = url.rsplit_once('@').unwrap().1;
    let server = server.split_once('/').unwrap().0.to_owned();
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&seen);
    let forwarding = tokio::spawn(async move {
        while let Ok((mut from, _)) = late.accept().await {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let server = server.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(600)).await;
                let mut to = tokio::net::TcpStream::connect(server).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            });
        }
    });
    let mut moved = b;
    moved.database_url = Some(at_port(&url, port));
    moved.save(&tt.registry()).await.expect("save org");
    let accepting = add_silent_tenants(tt).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    // At first every tenant has the same chance: one second each, in turn.
    let first = slowest_job(&q, "first", 1).await;
    let later = slowest_job(&q, "later", 6).await;
    workers.shutdown().await;
    accepting.abort();
    forwarding.abort();
    assert!(seen.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert!(
        first < Duration::from_secs(12) && later < Duration::from_secs(5),
        "jobs waited {first:?}, then {later:?} for tenants that do not answer"
    );
}

/// A tenant login with no rights on the job tables is `denied`, on every
/// backend, never `not_migrated`: MySQL hides such a table from the catalog.
// SQLite has no logins; PG schema tenants without roles run as the owner.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn login_without_job_rights_is_denied<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    let registry = tt.registry();
    let name = format!("rgo_jt_app_{}", std::process::id());
    let org = tt.org(Side::A).clone();
    let mut cleanup = Vec::new();
    let mut moved = org.clone();
    match row {
        Row::PgDatabase => {
            let q = |sql: String| {
                let registry = registry.clone();
                async move { rustango::sql::raw_execute_pool(&sql, Vec::new(), &registry).await }
            };
            q(format!("DROP ROLE IF EXISTS {name}")).await.unwrap();
            q(format!("CREATE ROLE {name} LOGIN PASSWORD 'pw'"))
                .await
                .unwrap();
            cleanup.push(format!("DROP ROLE IF EXISTS {name}"));
            moved.database_url = Some(with_login(org.database_url.as_deref().unwrap(), &name));
        }
        Row::MySql => {
            let url = org.database_url.clone().unwrap();
            let db = url.rsplit_once('/').unwrap().1.to_owned();
            let q = |sql: String| {
                let registry = registry.clone();
                async move { rustango::sql::raw_execute_pool(&sql, Vec::new(), &registry).await }
            };
            q(format!("DROP USER IF EXISTS '{name}'@'%'"))
                .await
                .unwrap();
            q(format!("CREATE USER '{name}'@'%' IDENTIFIED BY 'pw'"))
                .await
                .unwrap();
            // Rights on one other table, so the login connects but sees no job table.
            q(format!(
                "GRANT SELECT ON `{db}`.rustango_jobs_failed TO '{name}'@'%'"
            ))
            .await
            .unwrap();
            cleanup.push(format!("DROP USER IF EXISTS '{name}'@'%'"));
            moved.database_url = Some(with_login(&url, &name));
        }
        Row::PgSchema => {
            let schema = org.schema_name.clone().unwrap();
            let roles: Vec<(String,)> = rustango::sql::raw_query_pool(
                "SELECT rolname::text FROM pg_roles WHERE rolname LIKE 'rgo\\_t\\_%' \
                 AND has_schema_privilege(rolname, $1, 'USAGE')",
                vec![schema.clone().into()],
                &registry,
            )
            .await
            .unwrap();
            assert_eq!(roles.len(), 1, "{roles:?}");
            rustango::sql::raw_execute_pool(
                &format!(
                    "REVOKE ALL ON ALL TABLES IN SCHEMA \"{schema}\" FROM \"{}\"",
                    roles[0].0
                ),
                Vec::new(),
                &registry,
            )
            .await
            .unwrap();
        }
        _ => return,
    }
    save(tt, &moved).await;
    tt.pools().close_tenant(&org.slug).await;
    rustango::tenancy::invalidate_org_cache();

    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let id = tt.tenant_slug(Side::A).org_id;
    let denied = wait_until(Duration::from_secs(6), || {
        jobs.phase_of(id) == Some("denied")
    })
    .await;
    let seen = jobs.phase_of(id);
    workers.shutdown().await;
    tt.pools().close_tenant(&org.slug).await;
    save(tt, &org).await;
    for sql in cleanup {
        rustango::sql::raw_execute_pool(&sql, Vec::new(), &registry)
            .await
            .unwrap();
    }
    assert!(denied, "a login without rights ended as {seen:?}");
}

#[cfg(not(any(feature = "postgres", feature = "mysql")))]
async fn login_without_job_rights_is_denied<DB: TenantDb>(_tt: &TwoTenants<DB>, _row: Row) {}

/// `url` with `user` as its login.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn with_login(url: &str, user: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap();
    let (_, host) = rest.rsplit_once('@').unwrap();
    format!("{scheme}://{user}:pw@{host}")
}

/// A row a dead worker left locked long ago is freed and run; another
/// tenant's row locked just now by a live worker is left alone.
async fn stale_lock_is_reclaimed_fresh_lock_kept<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    use rustango::core::SqlValue;
    let (a, b) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    dispatch_direct(&a, &mark("stale")).await;
    dispatch_direct(&b, &mark("fresh")).await;
    let lock = |pool: Pool, at: chrono::DateTime<chrono::Utc>, by: &'static str| async move {
        let d = pool.dialect();
        rustango::sql::raw_execute_pool(
            &format!(
                "UPDATE rustango_jobs SET locked_at = {}, locked_by = {}",
                d.placeholder(1),
                d.placeholder(2)
            ),
            vec![SqlValue::DateTime(at), SqlValue::String(by.into())],
            &pool,
        )
        .await
        .unwrap();
    };
    lock(
        a.clone(),
        chrono::Utc::now() - chrono::Duration::hours(1),
        "dead",
    )
    .await;
    lock(b.clone(), chrono::Utc::now(), "alive").await;

    let jobs = tenant_jobs().reclaim_stuck_after(Duration::from_secs(1));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let found = wait_until(Duration::from_secs(5), || !ran("stale").is_empty()).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    workers.shutdown().await;
    assert!(found, "the stale row was never reclaimed");
    assert!(ran("fresh").is_empty(), "a live worker's row was taken");
    let held: Vec<(i64,)> = rustango::sql::raw_query_pool(
        "SELECT COUNT(*) FROM rustango_jobs WHERE locked_by = 'alive'",
        Vec::new(),
        &b,
    )
    .await
    .unwrap();
    assert_eq!(held[0].0, 1, "the live lock was released");
}

/// Two workers over two tenants with slow jobs: never more than two run,
/// and both tenants move from the start.
async fn worker_budget_is_shared<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let two = std::num::NonZeroUsize::new(2).unwrap();
    let jobs = tenant_jobs().workers(two).per_tenant(two);
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    for side in [Side::A, Side::B] {
        let q = jobs.for_org(tt.org(side), tt.pools()).await.unwrap();
        for i in 0..4 {
            q.dispatch(&Slow {
                tag: format!("{side:?}{i}"),
            })
            .await
            .unwrap();
        }
    }
    let all = wait_until(Duration::from_secs(10), || RAN.lock().unwrap().len() == 8).await;
    workers.shutdown().await;
    assert!(all, "not every job ran");
    assert!(SLOW_NOW.lock().unwrap().1 <= 2, "more than two ran at once");
    let mut done = RAN.lock().unwrap().clone();
    done.sort_by_key(|r| r.at);
    let first: std::collections::HashSet<_> =
        done.iter().take(4).map(|r| r.tag[..1].to_owned()).collect();
    assert_eq!(first.len(), 2, "one tenant took every worker: {done:?}");
}

// ------------------------------------------------------------ queues and limits

fn bulk() -> rustango::jobs::QueueName {
    rustango::jobs::QueueName::new("bulk").unwrap()
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}

/// Queues a `Mark` with its own tag as a follow-up.
#[derive(Serialize, Deserialize)]
struct Relay {
    tag: String,
}

impl Job for Relay {
    const NAME: &'static str = "jobs_tenant_tri:relay";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// While the unnamed queue's one place is held, a named queue's job runs,
/// and so does its follow-up: it stays in the named queue.
async fn named_queue_runs_beside_a_full_one<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs().queue(rustango::jobs::QueueLimits::new(bulk()));
    register(&jobs).await;
    jobs.register_with(|r: Relay, ctx: JobCtx| async move {
        ctx.enqueue(&mark(&r.tag), Dispatch::now()).await.map(drop)
    })
    .await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&Hold).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || HOLD_STARTED
            .load(std::sync::atomic::Ordering::SeqCst))
        .await
    );
    let named = q.queue(bulk());
    named.dispatch(&mark("named")).await.unwrap();
    named
        .dispatch(&Relay {
            tag: "relayed".into(),
        })
        .await
        .unwrap();
    let both = wait_until(Duration::from_secs(5), || {
        !ran("named").is_empty() && !ran("relayed").is_empty()
    })
    .await;
    HOLD_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
    workers.shutdown().await;
    assert!(both, "the named queue waited for the unnamed one");
}

/// A queue with no place left holds up its own jobs only: one dispatched to
/// another queue of the tenant still starts at once, not at the next look.
async fn dispatch_beside_a_waiting_queue_starts_at_once<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    _row: Row,
) {
    let jobs = TenantJobs::new()
        .idle_poll_max(Duration::from_secs(60))
        .shutdown_grace(Duration::from_secs(1))
        .queue(rustango::jobs::QueueLimits::new(bulk()));
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let id = q.tenant().unwrap().org_id;
    let named = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let named = named.queue(bulk());
    named.dispatch(&Hold).await.unwrap();
    wait_until(Duration::from_secs(10), || {
        HOLD_STARTED.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    named.dispatch(&mark("second")).await.unwrap();
    let blocked = wait_until(Duration::from_secs(10), || {
        jobs.phase_of(id) == Some("blocked")
    })
    .await;
    // The wait between two looks has grown to seconds by now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let sent = Instant::now();
    q.dispatch(&mark("quick")).await.unwrap();
    let quick = wait_until(Duration::from_secs(10), || !ran("quick").is_empty()).await;
    let took = sent.elapsed();
    HOLD_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
    let second = wait_until(Duration::from_secs(10), || !ran("second").is_empty()).await;
    workers.shutdown().await;
    assert!(blocked, "the full queue was never seen as blocked");
    assert!(quick, "the job for the free queue never ran");
    assert!(second, "the waiting job never ran");
    assert!(took < Duration::from_secs(1), "it waited {took:?}");
}

/// The same in one queue, when it may run two jobs of the tenant at once.
async fn one_look_fills_the_tenants_places<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = TenantJobs::new()
        .idle_poll_max(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .per_tenant(std::num::NonZeroUsize::new(2).unwrap());
    register(&jobs).await;
    let web = TenantJobs::new();
    register(&web).await;
    let q = web.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&Hold).await.unwrap();
    q.dispatch(&mark("quick")).await.unwrap();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let quick = wait_until(Duration::from_secs(10), || !ran("quick").is_empty()).await;
    HOLD_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
    workers.shutdown().await;
    assert!(quick, "the quick job waited for the long one");
}

/// Jobs another process sent bring no wake, so one look finds them all: a
/// long one does not keep the others waiting for its end.
async fn one_look_starts_every_due_job<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = TenantJobs::new()
        .idle_poll_max(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .queue(rustango::jobs::QueueLimits::new(bulk()));
    register(&jobs).await;
    let web = TenantJobs::new().queue(rustango::jobs::QueueLimits::new(bulk()));
    register(&web).await;
    let q = web.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let named = web.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let named = named.queue(bulk());
    named.dispatch(&Hold).await.unwrap();
    q.dispatch(&mark("quick")).await.unwrap();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let started = wait_until(Duration::from_secs(10), || {
        HOLD_STARTED.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    let quick = wait_until(Duration::from_secs(5), || !ran("quick").is_empty()).await;
    HOLD_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
    workers.shutdown().await;
    assert!(started, "the long job never started");
    assert!(quick, "the quick job waited for the long one");
}

/// Two processes, 4 places each: a key limited to 2 never runs 3 at once.
async fn key_limit_holds_over_two_supervisors<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let four = std::num::NonZeroUsize::new(4).unwrap();
    let (one, two) = (
        tenant_jobs().workers(four).per_tenant(four),
        tenant_jobs().workers(four).per_tenant(four),
    );
    register(&one).await;
    register(&two).await;
    let w1 = one.start(tt.pools().clone()).await.expect("start");
    let w2 = two.start(tt.pools().clone()).await.expect("start");
    let q = one.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let limit = rustango::jobs::JobLimit::new("k", nz(2)).unwrap();
    for i in 0..8 {
        let opts = Dispatch::now().limit(limit.clone());
        q.enqueue(
            &Slow {
                tag: format!("s{i}"),
            },
            opts,
        )
        .await
        .unwrap();
    }
    let all = wait_until(Duration::from_secs(20), || RAN.lock().unwrap().len() == 8).await;
    w1.shutdown().await;
    w2.shutdown().await;
    assert!(all, "not every limited job ran");
    let most = SLOW_NOW.lock().unwrap().1;
    assert!(most <= 2, "{most} jobs with a limit of 2 ran at once");
}

/// `per_tenant_cluster(2)` over two processes of 4 places each.
async fn cluster_limit_holds_over_two_supervisors<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let four = std::num::NonZeroUsize::new(4).unwrap();
    let make = || {
        tenant_jobs()
            .workers(four)
            .per_tenant(four)
            .queue(rustango::jobs::QueueLimits::new(bulk()).per_tenant(four))
            .per_tenant_cluster(nz(2))
    };
    let (one, two) = (make(), make());
    register(&one).await;
    register(&two).await;
    let w1 = one.start(tt.pools().clone()).await.expect("start");
    let w2 = two.start(tt.pools().clone()).await.expect("start");
    let q = one.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let named = one
        .for_org(tt.org(Side::A), tt.pools())
        .await
        .unwrap()
        .queue(bulk());
    for i in 0..8 {
        let slow = Slow {
            tag: format!("s{i}"),
        };
        // Named queues count too.
        if i % 2 == 0 {
            q.dispatch(&slow).await.unwrap();
        } else {
            named.dispatch(&slow).await.unwrap();
        }
    }
    let all = wait_until(Duration::from_secs(20), || RAN.lock().unwrap().len() == 8).await;
    w1.shutdown().await;
    w2.shutdown().await;
    assert!(all, "not every job ran under the cluster limit");
    let most = SLOW_NOW.lock().unwrap().1;
    assert!(
        most <= 2,
        "{most} jobs of one tenant ran at once over a limit of 2"
    );
}

/// The database queue of one database honours a key limit too.
async fn database_queue_honours_a_key_limit<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let a = tt.pool(Side::A).await.unwrap();
    let queue = PgJobQueue::with_workers(a, 4).poll_interval(Duration::from_millis(100));
    queue
        .register_with(|s: Slow, _ctx: JobCtx| async move {
            {
                let mut now = SLOW_NOW.lock().unwrap();
                now.0 += 1;
                now.1 = now.1.max(now.0);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            SLOW_NOW.lock().unwrap().0 -= 1;
            RAN.lock().unwrap().push(Ran {
                tag: s.tag,
                tenant: None,
                warehouse: None,
                at: Instant::now(),
            });
            Ok(())
        })
        .await;
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    for i in 0..4 {
        let opts = Dispatch::now().limit(limit.clone());
        queue
            .enqueue(
                &Slow {
                    tag: format!("s{i}"),
                },
                opts,
            )
            .await
            .unwrap();
    }
    queue.start().await;
    let all = wait_until(Duration::from_secs(20), || RAN.lock().unwrap().len() == 4).await;
    queue.shutdown().await;
    assert!(all, "not every limited job ran");
    assert_eq!(
        SLOW_NOW.lock().unwrap().1,
        1,
        "a limit of 1 ran more at once"
    );
}

/// Another pod runs the only seat of key `k`: a second `k` job waits while a
/// free job runs, and runs once the seat is free.
async fn held_seat_blocks_a_limited_job<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    use rustango::core::SqlValue;
    let jobs = tenant_jobs();
    register(&jobs).await;
    let a = tt.pool(Side::A).await.unwrap();
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    for tag in ["first", "second"] {
        q.enqueue(&mark(tag), Dispatch::now().limit(limit.clone()))
            .await
            .unwrap();
    }
    // The id first: MySQL may not read the table it updates.
    let ids: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT MIN(id) FROM rustango_jobs", Vec::new(), &a)
            .await
            .unwrap();
    let lock = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'other-pod' WHERE id = {}",
        a.dialect().placeholder(1),
        ids[0].0
    );
    let now = SqlValue::DateTime(chrono::Utc::now());
    rustango::sql::raw_execute_pool(&lock, vec![now], &a)
        .await
        .unwrap();
    q.dispatch(&mark("free")).await.unwrap();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    assert!(wait_until(Duration::from_secs(5), || !ran("free").is_empty()).await);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let early = ran("second").len();
    // The other pod's job ends.
    rustango::sql::raw_execute_pool(
        "DELETE FROM rustango_jobs WHERE locked_by = 'other-pod'",
        Vec::new(),
        &a,
    )
    .await
    .unwrap();
    let later = wait_until(Duration::from_secs(8), || !ran("second").is_empty()).await;
    workers.shutdown().await;
    assert_eq!(early, 0, "a limited job ran while its only seat was held");
    assert!(later, "the limited job never ran after the seat was freed");
    assert!(ran("first").is_empty());
}

/// A dead limited job keeps its limit in `rustango_jobs_failed`.
async fn dead_job_keeps_its_limit<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let jobs = tenant_jobs();
    register(&jobs).await;
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let limit = rustango::jobs::JobLimit::new("dead-key", nz(3)).unwrap();
    q.enqueue(&Boom, Dispatch::now().limit(limit))
        .await
        .unwrap();
    let dead = wait_until(Duration::from_secs(10), || !DEAD.lock().unwrap().is_empty()).await;
    workers.shutdown().await;
    assert!(dead, "the job never died");
    let a = tt.pool(Side::A).await.unwrap();
    let rows: Vec<(Option<String>, Option<i32>)> = rustango::sql::raw_query_pool(
        "SELECT limit_key, limit_max FROM rustango_jobs_failed",
        Vec::new(),
        &a,
    )
    .await
    .expect("read the dead job");
    assert_eq!(rows, vec![(Some("dead-key".to_owned()), Some(3))]);
}

/// Two supervisors, a cluster limit of 1: one passes the cheap running
/// count and stops before its claim while the other claims; the gate's
/// own count then keeps the first from running a second job.
#[cfg(feature = "_failpoints")]
async fn cluster_limit_holds_past_the_cheap_count<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    use std::sync::atomic::Ordering;
    let make = || tenant_jobs().per_tenant_cluster(nz(1));
    let (one, two) = (make(), make());
    register(&one).await;
    register(&two).await;
    let q = one.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    q.dispatch(&Hold).await.unwrap();
    q.dispatch(&mark("second")).await.unwrap();
    let pause = rustango::jobs::failpoint::arm_before_gated_claim();
    let w1 = one.start(tt.pools().clone()).await.expect("start");
    tokio::time::timeout(Duration::from_secs(5), pause.reached())
        .await
        .expect("the first supervisor never reached its claim");
    let w2 = two.start(tt.pools().clone()).await.expect("start");
    let held = wait_until(Duration::from_secs(5), || {
        HOLD_STARTED.load(Ordering::SeqCst)
    })
    .await;
    pause.release();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let early = ran("second").len();
    HOLD_OPEN.store(true, Ordering::SeqCst);
    let later = wait_until(Duration::from_secs(8), || !ran("second").is_empty()).await;
    w1.shutdown().await;
    w2.shutdown().await;
    assert!(held, "the second supervisor never ran the first job");
    assert_eq!(early, 0, "a second job ran past a cluster limit of 1");
    assert!(later, "the second job never ran");
}

#[cfg(not(feature = "_failpoints"))]
async fn cluster_limit_holds_past_the_cheap_count<DB: TenantDb>(_tt: &TwoTenants<DB>, _row: Row) {}

/// The order `Mark`s finished in.
fn ran_order() -> Vec<String> {
    let mut done = RAN.lock().unwrap().clone();
    done.sort_by_key(|r| r.at);
    done.into_iter().map(|r| r.tag).collect()
}

/// A limited job queued first and twenty free ones: one worker runs the
/// limited one early, not after the whole free backlog.
async fn database_queue_runs_a_limited_job_beside_free_ones<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    _row: Row,
) {
    let a = tt.pool(Side::A).await.unwrap();
    let queue = PgJobQueue::with_workers(a, 1).poll_interval(Duration::from_millis(100));
    queue
        .register_with(|m: Mark, _ctx: JobCtx| async move {
            RAN.lock().unwrap().push(Ran {
                tag: m.tag,
                tenant: None,
                warehouse: None,
                at: Instant::now(),
            });
            Ok(())
        })
        .await;
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    queue
        .enqueue(&mark("limited"), Dispatch::now().limit(limit))
        .await
        .unwrap();
    for i in 0..20 {
        queue.dispatch(&mark(&format!("f{i}"))).await.unwrap();
    }
    queue.start().await;
    let all = wait_until(Duration::from_secs(20), || RAN.lock().unwrap().len() == 21).await;
    queue.shutdown().await;
    assert!(all, "not every job ran");
    let order = ran_order();
    let at = order.iter().position(|t| t == "limited").unwrap();
    assert!(at <= 1, "the limited job ran at {at}: {order:?}");
}

/// The same under the tenant supervisor: one place, a free backlog.
async fn tenant_runs_a_limited_job_beside_free_ones<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let one = std::num::NonZeroUsize::MIN;
    let jobs = tenant_jobs().workers(one).per_tenant(one);
    register(&jobs).await;
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    q.enqueue(&mark("limited"), Dispatch::now().limit(limit))
        .await
        .unwrap();
    for i in 0..20 {
        q.dispatch(&mark(&format!("f{i}"))).await.unwrap();
    }
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let all = wait_until(Duration::from_secs(20), || RAN.lock().unwrap().len() == 21).await;
    workers.shutdown().await;
    assert!(all, "not every job ran");
    let order = ran_order();
    let at = order.iter().position(|t| t == "limited").unwrap();
    assert!(at <= 1, "the limited job ran at {at}: {order:?}");
}

/// A dead pod left a limited row locked in a queue this process does not
/// run: its seat is freed, so the key's next job runs.
async fn dead_seat_in_another_queue_is_freed<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let ran_live = seat_in_another_queue(tt, chrono::Duration::hours(1), 10).await;
    assert!(ran_live, "a dead pod's seat in another queue held the key");
}

/// A seat two minutes old in a queue this process does not run is kept:
/// that queue's workers may beat slower than this one's short reclaim age.
async fn fresh_seat_in_another_queue_is_kept<DB: TenantDb>(tt: &TwoTenants<DB>, _row: Row) {
    let ran_live = seat_in_another_queue(tt, chrono::Duration::minutes(2), 3).await;
    assert!(!ran_live, "a live seat in another queue was taken away");
}

/// A `k` seat locked `age` ago in queue `other`, then a `k` job here:
/// whether it ran within `secs`.
async fn seat_in_another_queue<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    age: chrono::Duration,
    secs: u64,
) -> bool {
    use rustango::core::SqlValue;
    let jobs = tenant_jobs().reclaim_stuck_after(Duration::from_millis(1));
    register(&jobs).await;
    let a = tt.pool(Side::A).await.unwrap();
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    let other = jobs
        .for_org(tt.org(Side::A), tt.pools())
        .await
        .unwrap()
        .queue(rustango::jobs::QueueName::new("other").unwrap());
    other
        .enqueue(&mark("dead"), Dispatch::now().limit(limit.clone()))
        .await
        .unwrap();
    // The id first: MySQL may not read the table it updates.
    let ids: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT MIN(id) FROM rustango_jobs", Vec::new(), &a)
            .await
            .unwrap();
    let lock = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'dead-pod' WHERE id = {}",
        a.dialect().placeholder(1),
        ids[0].0
    );
    let old = SqlValue::DateTime(chrono::Utc::now() - age);
    rustango::sql::raw_execute_pool(&lock, vec![old], &a)
        .await
        .unwrap();
    q.enqueue(&mark("live"), Dispatch::now().limit(limit))
        .await
        .unwrap();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let ran_live = wait_until(Duration::from_secs(secs), || !ran("live").is_empty()).await;
    workers.shutdown().await;
    ran_live
}

/// Another claim holds the gate: the tenant waits a moment, never `blocked`.
// SQLite alone has no lock to hold: the test returns at once.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unreachable_code, unused_variables, dropping_copy_types)
)]
async fn busy_gate_is_not_a_full_limit<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    let a = tt.pool(Side::A).await.unwrap();
    let held = match (row, &a) {
        #[cfg(feature = "postgres")]
        (Row::PgDatabase, Pool::Postgres(pg)) => {
            let mut tx = pg.begin().await.unwrap();
            rustango::sql::sqlx::query("SELECT id FROM rustango_job_gate WHERE id = 1 FOR UPDATE")
                .execute(&mut *tx)
                .await
                .unwrap();
            GateHeld::Pg(tx)
        }
        #[cfg(feature = "mysql")]
        (Row::MySql, Pool::Mysql(my)) => {
            let mut tx = my.begin().await.unwrap();
            rustango::sql::sqlx::query("SELECT id FROM rustango_job_gate WHERE id = 1 FOR UPDATE")
                .execute(&mut *tx)
                .await
                .unwrap();
            GateHeld::My(tx)
        }
        // SQLite waits out its busy timeout; schema rows share the PG path.
        _ => return,
    };
    let jobs = tenant_jobs();
    register(&jobs).await;
    let q = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    q.enqueue(&mark("gated"), Dispatch::now().limit(limit))
        .await
        .unwrap();
    let workers = jobs.start(tt.pools().clone()).await.expect("start");
    let id = tt.tenant_slug(Side::A).org_id;
    let blocked = wait_until(Duration::from_millis(1500), || {
        jobs.phase_of(id) == Some("blocked")
    })
    .await;
    let start = jobs.probe_stats().probes;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // 50 ms each time would be about 30 turns; doubling to 500 ms about 4.
    let turns = jobs.probe_stats().probes - start;
    drop(held);
    let later = wait_until(Duration::from_secs(5), || !ran("gated").is_empty()).await;
    workers.shutdown().await;
    assert!(!blocked, "a busy gate put the tenant in `blocked`");
    assert!(turns <= 15, "{turns} turns in 1.5 s against a busy gate");
    assert!(later, "the job never ran once the gate was free");
}

/// Two claimers at once take different rows: a row another claim holds
/// locked is skipped, never waited for (MySQL's claim reads it in a
/// derived table, where `SKIP LOCKED` must still apply).
// SQLite alone has no lock to hold: the test returns at once.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(unreachable_code, unused_variables, dropping_copy_types)
)]
async fn claims_skip_a_locked_row<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    let a = tt.pool(Side::A).await.unwrap();
    let sender = PgJobQueue::with_workers(a.clone(), 0).allow_unregistered_dispatch();
    sender.dispatch(&mark("held")).await.unwrap();
    sender.dispatch(&mark("free")).await.unwrap();
    let ids: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT MIN(id) FROM rustango_jobs", Vec::new(), &a)
            .await
            .unwrap();
    let lock = format!(
        "SELECT id FROM rustango_jobs WHERE id = {} FOR UPDATE",
        ids[0].0
    );
    // The first claimer: it holds the earliest row's lock.
    let held = match (row, &a) {
        #[cfg(feature = "postgres")]
        (Row::PgDatabase, Pool::Postgres(pg)) => {
            let mut tx = pg.begin().await.unwrap();
            rustango::sql::sqlx::query(rustango::sql::sqlx::AssertSqlSafe(lock))
                .execute(&mut *tx)
                .await
                .unwrap();
            GateHeld::Pg(tx)
        }
        #[cfg(feature = "mysql")]
        (Row::MySql, Pool::Mysql(my)) => {
            let mut tx = my.begin().await.unwrap();
            rustango::sql::sqlx::query(rustango::sql::sqlx::AssertSqlSafe(lock))
                .execute(&mut *tx)
                .await
                .unwrap();
            GateHeld::My(tx)
        }
        // SQLite has one writer and no row locks.
        _ => return,
    };
    let queue = PgJobQueue::with_workers(a, 1).poll_interval(Duration::from_millis(100));
    queue
        .register_with(|m: Mark, _ctx: JobCtx| async move {
            RAN.lock().unwrap().push(Ran {
                tag: m.tag,
                tenant: None,
                warehouse: None,
                at: Instant::now(),
            });
            Ok(())
        })
        .await;
    queue.start().await;
    let skipped = wait_until(Duration::from_secs(3), || !ran("free").is_empty()).await;
    drop(held);
    let both = wait_until(Duration::from_secs(5), || !ran("held").is_empty()).await;
    queue.shutdown().await;
    assert!(skipped, "the second claimer waited on the first one's row");
    assert!(both, "the held row never ran once free");
    assert_eq!(ran("held").len() + ran("free").len(), 2, "a row ran twice");
}

/// A gate lock held by the test.
#[allow(dead_code)]
enum GateHeld {
    #[cfg(feature = "postgres")]
    Pg(rustango::sql::DbTx<'static, rustango::sql::sqlx::Postgres>),
    #[cfg(feature = "mysql")]
    My(rustango::sql::DbTx<'static, rustango::sql::sqlx::MySql>),
}

/// The tenant's own login may lock the gate: a schema tenant's role too.
async fn tenant_login_locks_the_gate<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    // SQLite has no logins and no row locks: its claim takes the write lock.
    if row == Row::Sqlite {
        return;
    }
    let a = tt.pool(Side::A).await.unwrap();
    if row == Row::PgSchema {
        let who: Vec<(String,)> =
            rustango::sql::raw_query_pool("SELECT CAST(current_user AS TEXT)", Vec::new(), &a)
                .await
                .unwrap();
        assert_ne!(who[0].0, "postgres", "the schema row runs as its own role");
    }
    let rows: Vec<(i32,)> = rustango::sql::raw_query_pool(
        "SELECT id FROM rustango_job_gate WHERE id = 1 FOR UPDATE",
        Vec::new(),
        &a,
    )
    .await
    .expect("the tenant login may lock the gate");
    assert_eq!(rows, vec![(1,)]);
}

/// Workers that read the table before migrate added the limit columns
/// never run a limited job unlimited: the row goes back and the shape is
/// read again.
async fn stale_shape_never_runs_a_limit_unlimited<DB: TenantDb>(tt: &TwoTenants<DB>, row: Row) {
    // Dropping columns needs the table's owner; schema rows run as a role.
    if matches!(row, Row::PgSchema | Row::PgSchemaNoRoles) {
        return;
    }
    let a = tt.pool(Side::A).await.unwrap();
    let mysql = row == Row::MySql;
    let drops: &[&str] = if mysql {
        &[
            "DROP INDEX rustango_jobs_limit_idx ON rustango_jobs",
            "ALTER TABLE rustango_jobs DROP COLUMN limit_key, DROP COLUMN limit_max",
            "DROP TABLE rustango_job_gate",
        ]
    } else {
        &[
            "DROP INDEX IF EXISTS rustango_jobs_free_idx",
            "DROP INDEX IF EXISTS rustango_jobs_limit_idx",
            "ALTER TABLE rustango_jobs DROP COLUMN limit_key",
            "ALTER TABLE rustango_jobs DROP COLUMN limit_max",
            "DROP TABLE rustango_job_gate",
        ]
    };
    for sql in drops {
        rustango::sql::raw_execute_pool(sql, Vec::new(), &a)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let workers = PgJobQueue::with_workers(a.clone(), 2).poll_interval(Duration::from_millis(100));
    workers
        .register_with(|s: Slow, _ctx: JobCtx| async move {
            {
                let mut now = SLOW_NOW.lock().unwrap();
                now.0 += 1;
                now.1 = now.1.max(now.0);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            SLOW_NOW.lock().unwrap().0 -= 1;
            RAN.lock().unwrap().push(Ran {
                tag: s.tag,
                tenant: None,
                warehouse: None,
                at: Instant::now(),
            });
            Ok(())
        })
        .await;
    workers.start().await;
    // Their shape is read; now a migrate adds the columns and the gate.
    tokio::time::sleep(Duration::from_millis(300)).await;
    PgJobQueue::ensure_table(&a).await.expect("migrate");
    let sender = PgJobQueue::with_workers(a.clone(), 0).allow_unregistered_dispatch();
    let limit = rustango::jobs::JobLimit::new("k", nz(1)).unwrap();
    for i in 0..3 {
        sender
            .enqueue(
                &Slow {
                    tag: format!("s{i}"),
                },
                Dispatch::now().limit(limit.clone()),
            )
            .await
            .unwrap();
    }
    let all = wait_until(Duration::from_secs(20), || RAN.lock().unwrap().len() == 3).await;
    workers.shutdown().await;
    assert!(all, "not every limited job ran");
    assert_eq!(
        SLOW_NOW.lock().unwrap().1,
        1,
        "a limit of 1 ran more at once"
    );
}

// ------------------------------------------------------------ rows

macro_rules! arm {
    ($name:ident, $gen:literal, $db:ty, $ctor:ident, $row:expr) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            std::env::set_var("RUSTANGO_HOST_GEN_CHECK_SECS", $gen);
            let _guard = rustango::testkit::matrix::live_lock().lock().await;
            clear_records();
            let Some(tt) = TwoTenants::<$db>::$ctor(stringify!($name))
                .await
                .expect("two-tenant fixture")
            else {
                return;
            };
            super::$name(&tt, $row).await;
        }
    };
}

macro_rules! rows {
    ($($(#[$m:meta])* $name:ident: $gen:literal),* $(,)?) => {
        #[cfg(feature = "sqlite")]
        mod sqlite {
            use super::*;
            $( $(#[$m])* arm!($name, $gen, rustango::sql::sqlx::Sqlite, database, Row::Sqlite); )*
        }
        #[cfg(feature = "mysql")]
        mod mysql {
            use super::*;
            $( $(#[$m])* arm!($name, $gen, rustango::sql::sqlx::MySql, database, Row::MySql); )*
        }
        #[cfg(feature = "postgres")]
        mod postgres_database {
            use super::*;
            $( $(#[$m])* arm!($name, $gen, rustango::sql::sqlx::Postgres, database, Row::PgDatabase); )*
        }
        #[cfg(feature = "postgres")]
        mod postgres_schema {
            use super::*;
            $( $(#[$m])* arm!($name, $gen, rustango::sql::sqlx::Postgres, schema, Row::PgSchema); )*
        }
        #[cfg(feature = "postgres")]
        mod postgres_schema_no_roles {
            use super::*;
            $( $(#[$m])* arm!($name, $gen, rustango::sql::sqlx::Postgres, schema_without_roles, Row::PgSchemaNoRoles); )*
        }
    };
}

rows! {
    new_tenant_gets_workers_on_nudge: "0",
    reactivated_tenant_found_by_fingerprint: "3",
    removed_tenant_stops_then_resumes: "0",
    edited_database_url_reaches_supervisor: "1",
    closed_tenant_pool_is_replaced: "0",
    broken_tenant_does_not_stop_others: "0",
    schema_tenant_without_tables_does_not_claim_from_public: "0",
    #[cfg(feature = "test_utils")]
    dispatch_joins_request_block: "0",
    job_runs_with_target_tenant_names: "0",
    ctx_tenant_and_dead_letter_carry_org_id: "0",
    #[cfg(feature = "email")]
    framework_email_job_runs_on_tenant_workers: "0",
    worker_only_binary_respects_maintenance: "0",
    shutdown_grace_is_one_deadline: "0",
    background_pool_neither_evicts_nor_creates: "0",
    idle_tenants_are_probed_at_their_cap: "0",
    two_supervisors_run_each_job_once: "0",
    supervisor_beats_until_it_hangs: "0",
    delayed_job_runs_on_time: "0",
    known_due_time_gets_no_jitter: "0",
    follow_up_stays_on_its_tenant: "0",
    unknown_job_is_left_to_other_workers: "0",
    ready_hook_runs_when_tables_are_ready: "0",
    failing_ready_hook_is_retried: "0",
    hanging_ready_hook_holds_no_other_tenant: "0",
    one_running_set_per_tenant_jobs: "0",
    for_org_refuses_an_org_without_id: "0",
    back_to_back_slices_on_one_tenant_slot: "0",
    readded_tenant_waits_for_its_old_turn: "0",
    renamed_tenant_runs_under_its_new_slug: "0",
    hanging_probe_holds_no_worker: "0",
    workers_never_set_up_a_tenant_role: "0",
    waiting_turn_never_sets_up_a_role: "0",
    shutdown_is_not_held_by_a_slow_registry: "0",
    jobs_run_on_while_the_registry_hangs: "1",
    silent_tenants_hold_no_other_tenant: "0",
    late_tenant_passes_the_silent_ones: "0",
    login_without_job_rights_is_denied: "0",
    stale_lock_is_reclaimed_fresh_lock_kept: "0",
    worker_budget_is_shared: "0",
    named_queue_runs_beside_a_full_one: "0",
    dispatch_beside_a_waiting_queue_starts_at_once: "0",
    one_look_starts_every_due_job: "0",
    one_look_fills_the_tenants_places: "0",
    key_limit_holds_over_two_supervisors: "0",
    cluster_limit_holds_over_two_supervisors: "0",
    database_queue_honours_a_key_limit: "0",
    dead_job_keeps_its_limit: "0",
    held_seat_blocks_a_limited_job: "0",
    cluster_limit_holds_past_the_cheap_count: "0",
    database_queue_runs_a_limited_job_beside_free_ones: "0",
    tenant_runs_a_limited_job_beside_free_ones: "0",
    dead_seat_in_another_queue_is_freed: "0",
    fresh_seat_in_another_queue_is_kept: "0",
    claims_skip_a_locked_row: "0",
    busy_gate_is_not_a_full_limit: "0",
    tenant_login_locks_the_gate: "0",
    stale_shape_never_runs_a_limit_unlimited: "0",
}
