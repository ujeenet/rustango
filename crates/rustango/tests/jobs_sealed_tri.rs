//! Sealed job payloads (`Job::PAYLOAD = PayloadCodec::Sealed`): no plaintext
//! in the row, a moved row fails authentication, a plain row from an older
//! release is left for that release, and `reseal-jobs` moves rows to a new key.
//! Single databases on all three backends, then tenants (database and schema
//! mode). Run under nextest: scenarios set `RUSTANGO_SECRET_KEY`.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "jobs-postgres",
    feature = "_aead",
    feature = "testkit"
))]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use rustango::core::SqlValue;
use rustango::jobs::pg::PgJobQueue;
use rustango::jobs::{Job, JobDeadLetter, JobError, JobQueue, JobRegistry, JobSink, PayloadCodec};
use rustango::sql::sqlx::types::Json;
use rustango::sql::Pool;
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const OLD_KEY: &str = "old-sealed-jobs-key-0123456789abcdef012345";
const NEW_KEY: &str = "new-sealed-jobs-key-0123456789abcdef012345";
const SECRET: &str = "https://example.com/reset/s3cr3t-token";
const FORGED: &str = "sealed payload failed authentication";
const PREVIOUS: &str = "RUSTANGO_SECRET_KEY_PREVIOUS";

#[derive(Serialize, Deserialize)]
struct Reset {
    token: String,
    link: String,
}

impl Job for Reset {
    const NAME: &'static str = "jobs_sealed_tri:reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    /// A plain row is retried an hour later: the test sees the one run.
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_secs(3600)
    }
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// `Reset` as an older release built it: plain.
#[derive(Serialize, Deserialize)]
struct OldReset {
    token: String,
    link: String,
}

impl Job for OldReset {
    const NAME: &'static str = Reset::NAME;
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Another sealed kind, to move a row to.
#[derive(Serialize, Deserialize)]
struct Other {
    token: String,
    link: String,
}

impl Job for Other {
    const NAME: &'static str = "jobs_sealed_tri:other";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Finished runs: `(token, link)`.
static RAN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static DEAD: Mutex<Vec<JobDeadLetter>> = Mutex::new(Vec::new());

fn reset(token: &str) -> Reset {
    Reset {
        token: token.into(),
        link: SECRET.into(),
    }
}

fn ran(token: &str) -> bool {
    RAN.lock().unwrap().iter().any(|(t, _)| t == token)
}

fn use_key(current: &str, previous: Option<&str>) {
    std::env::set_var("RUSTANGO_SECRET_KEY", current);
    match previous {
        Some(p) => std::env::set_var(PREVIOUS, p),
        None => std::env::remove_var(PREVIOUS),
    }
    std::env::remove_var("RUSTANGO_ENV");
}

fn fresh_records() {
    RAN.lock().unwrap().clear();
    DEAD.lock().unwrap().clear();
}

async fn record_runs<Q: JobRegistry>(q: &Q) {
    q.register_with(|j: Reset, _ctx| async move {
        RAN.lock().unwrap().push((j.token, j.link));
        Ok(())
    })
    .await;
    q.register_with(|j: Other, _ctx| async move {
        RAN.lock().unwrap().push((j.token, j.link));
        Ok(())
    })
    .await;
}

async fn wait_until(f: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(8) {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    f()
}

async fn payloads(pool: &Pool, table: &str) -> Vec<Value> {
    let sql = format!("SELECT payload FROM {table} ORDER BY id");
    let rows: Vec<(Json<Value>,)> = rustango::sql::raw_query_pool(&sql, vec![], pool)
        .await
        .expect("read payloads");
    rows.into_iter().map(|(p,)| p.0).collect()
}

fn assert_sealed(v: &Value) {
    let text = v.to_string();
    assert!(!text.contains("s3cr3t"), "plaintext in the row: {text}");
    assert_eq!(v["$rustango_sealed"], 1, "{text}");
}

async fn exec(pool: &Pool, sql: &str, binds: Vec<SqlValue>) {
    rustango::sql::raw_execute_pool(sql, binds, pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn queue(pool: &Pool) -> PgJobQueue {
    PgJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(50))
}

async fn manage(pool: &Pool, args: &[&str]) -> Result<String, String> {
    let dir = tempfile::tempdir().unwrap();
    let mut out = Vec::new();
    let args = args.iter().map(|a| (*a).to_owned());
    let res = rustango::manage::migrate::run_with_writer(pool, dir.path(), args, &mut out).await;
    let out = String::from_utf8(out).unwrap();
    res.map(|()| out.clone()).map_err(|e| format!("{e}\n{out}"))
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs").await;
    rustango::testkit::matrix::drop_table(pool, "rustango_jobs_failed").await;
    PgJobQueue::ensure_table(pool).await.expect("job tables");
    fresh_records();
    use_key(NEW_KEY, None);
}

// ------------------------------------------------------------ one database

/// The row holds the envelope, never the link; a worker opens and runs it.
async fn a_sealed_row_holds_no_plaintext_and_runs(pool: &Pool) {
    let q = queue(pool);
    record_runs(&q).await;
    q.dispatch(&reset("one")).await.expect("dispatch");
    let rows = payloads(pool, "rustango_jobs").await;
    assert_eq!(rows.len(), 1);
    assert_sealed(&rows[0]);
    q.start().await;
    let done = wait_until(|| ran("one")).await;
    q.shutdown().await;
    assert!(done, "the sealed job never ran");
    assert_eq!(RAN.lock().unwrap()[0].1, SECRET);
}

/// A row moved to another job kind or queue fails authentication: it is
/// dead-lettered, not run, and stays sealed; the callback sees no payload.
async fn a_moved_row_fails_authentication(pool: &Pool) {
    let d = pool.dialect();
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&reset("kind"))
        .await
        .unwrap();
    exec(
        pool,
        &format!("UPDATE rustango_jobs SET name = {}", d.placeholder(1)),
        vec![SqlValue::String(Other::NAME.into())],
    )
    .await;
    PgJobQueue::with_workers(pool.clone(), 0)
        .queue_name("a")
        .allow_unregistered_dispatch()
        .dispatch(&reset("queue"))
        .await
        .unwrap();
    exec(
        pool,
        &format!(
            "UPDATE rustango_jobs SET queue_name = {} WHERE queue_name = {}",
            d.placeholder(1),
            d.placeholder(2)
        ),
        vec![SqlValue::String("b".into()), SqlValue::String("a".into())],
    )
    .await;

    let unnamed = queue(pool);
    let on_b = queue(pool).queue_name("b");
    for q in [&unnamed, &on_b] {
        record_runs(q).await;
        q.on_dead_letter(|dl| async move { DEAD.lock().unwrap().push(dl) })
            .await;
        q.start().await;
    }
    let both = wait_until(|| DEAD.lock().unwrap().len() == 2).await;
    unnamed.shutdown().await;
    on_b.shutdown().await;
    assert!(both, "dead letters: {:?}", DEAD.lock().unwrap());
    assert!(RAN.lock().unwrap().is_empty(), "a moved row ran");
    for dl in DEAD.lock().unwrap().iter() {
        assert!(dl.error.contains(FORGED), "{}", dl.error);
        assert_eq!(dl.payload, serde_json::json!({ "$rustango_sealed": 1 }));
    }
    let failed = payloads(pool, "rustango_jobs_failed").await;
    assert_eq!(failed.len(), 2);
    failed.iter().for_each(assert_sealed);
}

/// During a rolling deploy a plain row an older release queued is not run
/// by this one, and the older release can still run it.
async fn a_plain_row_waits_for_an_older_release(pool: &Pool) {
    let d = pool.dialect();
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&OldReset {
            token: "plain".into(),
            link: SECRET.into(),
        })
        .await
        .unwrap();
    let new = queue(pool);
    record_runs(&new).await;
    new.start().await;
    let read = || async {
        let rows: Vec<(i32, Option<String>)> = rustango::sql::raw_query_pool(
            "SELECT attempt, last_error FROM rustango_jobs",
            vec![],
            pool,
        )
        .await
        .unwrap();
        rows
    };
    let started = Instant::now();
    let mut seen = read().await;
    while seen.first().is_some_and(|r| r.1.is_none()) && started.elapsed() < Duration::from_secs(8)
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
        seen = read().await;
    }
    new.shutdown().await;
    assert_eq!(seen.len(), 1, "the row left the queue: {seen:?}");
    let error = seen[0].1.clone().expect("retried");
    assert!(error.contains("plain payload"), "{error}");
    assert!(!error.contains("s3cr3t"), "{error}");
    assert!(RAN.lock().unwrap().is_empty(), "a plain row ran as sealed");

    // The older release, due again now.
    exec(
        pool,
        &format!("UPDATE rustango_jobs SET run_at = {}", d.placeholder(1)),
        vec![SqlValue::DateTime(
            chrono::Utc::now() - chrono::Duration::hours(1),
        )],
    )
    .await;
    let old = queue(pool);
    old.register_with(|j: OldReset, _ctx| async move {
        RAN.lock().unwrap().push((j.token, j.link));
        Ok(())
    })
    .await;
    old.start().await;
    let done = wait_until(|| ran("plain")).await;
    old.shutdown().await;
    assert!(done, "the older release never ran its row");
}

/// After a key rotation `reseal-jobs` moves queued and dead rows to the new
/// key; `check --deploy` warns until it has.
async fn reseal_jobs_moves_rows_to_the_new_key(pool: &Pool) {
    use_key(OLD_KEY, None);
    let q = PgJobQueue::with_workers(pool.clone(), 0).allow_unregistered_dispatch();
    q.dispatch(&reset("dead")).await.unwrap();
    exec(
        pool,
        "INSERT INTO rustango_jobs_failed (job_id, name, payload, attempts, created_at, error, failed_at) \
         SELECT id, name, payload, attempt, created_at, 'x', created_at FROM rustango_jobs",
        vec![],
    )
    .await;
    exec(pool, "DELETE FROM rustango_jobs", vec![]).await;
    q.dispatch(&reset("queued")).await.unwrap();
    let before = payloads(pool, "rustango_jobs").await;

    use_key(NEW_KEY, Some(OLD_KEY));
    let dry = manage(pool, &["reseal-jobs"]).await.expect("dry run");
    assert!(dry.contains("2 under the previous key"), "{dry}");
    assert_eq!(
        payloads(pool, "rustango_jobs").await,
        before,
        "a dry run wrote"
    );
    let check = manage(pool, &["check", "--deploy"])
        .await
        .unwrap_or_else(|e| e);
    assert!(
        check.contains("open only under RUSTANGO_SECRET_KEY_PREVIOUS"),
        "{check}"
    );
    let applied = manage(pool, &["reseal-jobs", "--apply"])
        .await
        .expect("apply");
    assert!(applied.contains("2 re-sealed"), "{applied}");
    let check = manage(pool, &["check", "--deploy"])
        .await
        .unwrap_or_else(|e| e);
    assert!(!check.contains("open only under"), "{check}");

    use_key(NEW_KEY, None);
    let after = manage(pool, &["reseal-jobs"]).await.expect("dry run");
    assert!(after.contains("0 under the previous key"), "{after}");
    assert!(!after.contains("neither key"), "{after}");
    payloads(pool, "rustango_jobs_failed")
        .await
        .iter()
        .for_each(assert_sealed);
    let run = queue(pool);
    record_runs(&run).await;
    run.start().await;
    let done = wait_until(|| ran("queued")).await;
    run.shutdown().await;
    assert!(done, "the re-sealed job never ran under the new key");
}

/// No key, or a short one on prod, refuses the dispatch: nothing is stored.
async fn no_key_or_a_short_prod_key_refuses_dispatch(pool: &Pool) {
    let q = PgJobQueue::with_workers(pool.clone(), 0).allow_unregistered_dispatch();
    std::env::set_var("RUSTANGO_ENV", "prod");
    std::env::remove_var("RUSTANGO_SECRET_KEY");
    let none = q.dispatch(&reset("none")).await;
    std::env::set_var("RUSTANGO_SECRET_KEY", "too-short");
    let short = q.dispatch(&reset("short")).await;
    std::env::set_var("RUSTANGO_ENV", "dev");
    let dev = q.dispatch(&reset("dev")).await;
    use_key(NEW_KEY, None);
    assert!(
        matches!(&none, Err(JobError::Queue(m)) if m.contains("is not set")),
        "{none:?}"
    );
    assert!(
        matches!(&short, Err(JobError::Queue(m)) if m.contains("shorter")),
        "{short:?}"
    );
    assert!(dev.is_ok(), "a short key is fine off prod: {dev:?}");
    assert_eq!(payloads(pool, "rustango_jobs").await.len(), 1);
}

/// Mid-rotation, before any reseal, a worker with both keys runs a row
/// sealed under the previous key.
async fn a_previous_key_row_runs_before_reseal(pool: &Pool) {
    use_key(OLD_KEY, None);
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&reset("old"))
        .await
        .unwrap();
    use_key(NEW_KEY, Some(OLD_KEY));
    let q = queue(pool);
    record_runs(&q).await;
    q.start().await;
    let done = wait_until(|| ran("old")).await;
    q.shutdown().await;
    assert!(done, "a previous-key row did not run");
}

/// A worker that lacks the row's key leaves it queued, neither run nor
/// dead-lettered, and a worker with the key runs it.
async fn a_worker_without_the_key_leaves_the_row(pool: &Pool) {
    use_key(NEW_KEY, None);
    PgJobQueue::with_workers(pool.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&reset("k2"))
        .await
        .unwrap();
    use_key(OLD_KEY, None);
    let k1 = queue(pool);
    record_runs(&k1).await;
    k1.on_dead_letter(|dl| async move { DEAD.lock().unwrap().push(dl) })
        .await;
    k1.start().await;
    let read = || async {
        let rows: Vec<(Option<String>,)> =
            rustango::sql::raw_query_pool("SELECT last_error FROM rustango_jobs", vec![], pool)
                .await
                .unwrap();
        rows
    };
    let started = Instant::now();
    let mut seen = read().await;
    while seen.first().is_some_and(|r| r.0.is_none()) && started.elapsed() < Duration::from_secs(8)
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
        seen = read().await;
    }
    k1.shutdown().await;
    assert_eq!(seen.len(), 1, "the row left the queue: {seen:?}");
    let error = seen[0].0.clone().expect("retried");
    assert!(error.contains("does not have"), "{error}");
    assert!(RAN.lock().unwrap().is_empty(), "ran without its key");
    assert!(DEAD.lock().unwrap().is_empty(), "dead-lettered");
    assert!(payloads(pool, "rustango_jobs_failed").await.is_empty());

    let d = pool.dialect();
    exec(
        pool,
        &format!("UPDATE rustango_jobs SET run_at = {}", d.placeholder(1)),
        vec![SqlValue::DateTime(
            chrono::Utc::now() - chrono::Duration::hours(1),
        )],
    )
    .await;
    use_key(NEW_KEY, None);
    let k2 = queue(pool);
    record_runs(&k2).await;
    k2.start().await;
    let done = wait_until(|| ran("k2")).await;
    k2.shutdown().await;
    assert!(done, "the worker with the key never ran it");
}

/// `reseal-jobs --apply` writes many rows per UPDATE, across batches, and
/// leaves a claimed row for its worker.
async fn reseal_jobs_batches_many_rows(pool: &Pool) {
    use_key(OLD_KEY, None);
    let q = PgJobQueue::with_workers(pool.clone(), 0).allow_unregistered_dispatch();
    q.dispatch(&reset("claimed")).await.unwrap();
    let d = pool.dialect();
    exec(
        pool,
        &format!("UPDATE rustango_jobs SET locked_at = {}", d.placeholder(1)),
        vec![SqlValue::DateTime(chrono::Utc::now())],
    )
    .await;
    for i in 0..205 {
        q.dispatch(&reset(&format!("batch-{i}"))).await.unwrap();
    }
    use_key(NEW_KEY, Some(OLD_KEY));
    let dry = manage(pool, &["reseal-jobs"]).await.expect("dry run");
    assert!(dry.contains("206 under the previous key"), "{dry}");
    let applied = manage(pool, &["reseal-jobs", "--apply"])
        .await
        .expect("apply");
    assert!(applied.contains("205 re-sealed, 1 skipped"), "{applied}");
    let after = manage(pool, &["reseal-jobs"]).await.expect("dry run");
    assert!(after.contains("1 under the previous key"), "{after}");
    assert!(!after.contains("unreadable"), "{after}");
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        reseal_jobs_batches_many_rows,
        a_previous_key_row_runs_before_reseal,
        a_worker_without_the_key_leaves_the_row,
        a_sealed_row_holds_no_plaintext_and_runs,
        a_moved_row_fails_authentication,
        a_plain_row_waits_for_an_older_release,
        reseal_jobs_moves_rows_to_the_new_key,
        no_key_or_a_short_prod_key_refuses_dispatch,
    ],
}

// ------------------------------------------------------------ tenants

#[cfg(feature = "tenancy")]
mod tenants {
    use super::*;
    use rustango::jobs::TenantJobs;
    use rustango::tenancy::TenantDb;
    use rustango::testkit::two_tenants::{Side, TwoTenants};

    fn tenant_jobs() -> TenantJobs {
        TenantJobs::new()
            .idle_poll_max(Duration::from_millis(300))
            .shutdown_grace(Duration::from_secs(1))
    }

    /// Tenant A's sealed row runs on A; the same row copied into tenant B
    /// fails authentication there and is dead-lettered, not run.
    async fn a_row_copied_to_another_tenant_fails<DB: TenantDb>(tt: &TwoTenants<DB>) {
        let jobs = tenant_jobs();
        record_runs(&jobs).await;
        jobs.on_dead_letter(|dl| async move { DEAD.lock().unwrap().push(dl) })
            .await;
        let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
        qa.dispatch(&reset("a")).await.unwrap();
        let (a, b) = (
            tt.pool(Side::A).await.unwrap(),
            tt.pool(Side::B).await.unwrap(),
        );
        let rows = payloads(&a, "rustango_jobs").await;
        assert_eq!(rows.len(), 1);
        assert_sealed(&rows[0]);
        let d = b.dialect();
        exec(
            &b,
            &format!(
                "INSERT INTO rustango_jobs (name, payload, max_attempts, run_at, created_at) \
                 VALUES ({}, {}, 3, {}, {})",
                d.placeholder(1),
                d.placeholder(2),
                d.placeholder(3),
                d.placeholder(4)
            ),
            vec![
                SqlValue::String(Reset::NAME.into()),
                SqlValue::Json(rows[0].clone()),
                SqlValue::DateTime(chrono::Utc::now() - chrono::Duration::seconds(5)),
                SqlValue::DateTime(chrono::Utc::now() - chrono::Duration::seconds(5)),
            ],
        )
        .await;
        let workers = jobs.start(tt.pools().clone()).await.expect("start");
        let both = wait_until(|| ran("a") && !DEAD.lock().unwrap().is_empty()).await;
        workers.shutdown().await;
        assert!(
            both,
            "ran {:?}, dead {:?}",
            RAN.lock().unwrap(),
            DEAD.lock().unwrap()
        );
        assert_eq!(RAN.lock().unwrap().len(), 1, "the copy ran");
        let dead = DEAD.lock().unwrap();
        assert_eq!(dead[0].tenant, Some(tt.tenant_slug(Side::B)));
        assert!(dead[0].error.contains(FORGED), "{}", dead[0].error);
        assert_eq!(
            dead[0].payload,
            serde_json::json!({ "$rustango_sealed": 1 })
        );
    }

    /// `reseal-jobs` re-seals each tenant's rows bound to that tenant, so
    /// its workers open them under the new key alone.
    async fn reseal_jobs_keeps_each_tenant_binding<DB: TenantDb>(tt: &TwoTenants<DB>) {
        use_key(OLD_KEY, None);
        let jobs = tenant_jobs();
        record_runs(&jobs).await;
        let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
        qa.dispatch(&reset("rotated")).await.unwrap();
        use_key(NEW_KEY, Some(OLD_KEY));
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let args = ["reseal-jobs", "--apply"].map(String::from);
        rustango::tenancy::manage::run_with_writer(
            tt.pools(),
            tt.registry_url(),
            dir.path(),
            args,
            &mut out,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out)));
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("reseal-jobs: 1 re-sealed"), "{out}");
        use_key(NEW_KEY, None);
        let workers = jobs.start(tt.pools().clone()).await.expect("start");
        let done = wait_until(|| ran("rotated")).await;
        workers.shutdown().await;
        assert!(done, "the re-sealed tenant job never ran: {out}");
    }

    async fn tenancy_manage<DB: TenantDb>(tt: &TwoTenants<DB>, args: &[&str]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let args = args.iter().map(|a| (*a).to_owned());
        let res = rustango::tenancy::manage::run_with_writer(
            tt.pools(),
            tt.registry_url(),
            dir.path(),
            args,
            &mut out,
        )
        .await;
        let out = String::from_utf8(out).unwrap();
        match res {
            Ok(()) => out,
            Err(e) => format!("{e}\n{out}"),
        }
    }

    /// While a tenant's row needs the previous key, `check --deploy` names
    /// that tenant, and a `reseal-jobs` dry run writes nothing.
    async fn tenancy_check_warns_and_a_dry_run_writes_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
        use_key(OLD_KEY, None);
        let jobs = tenant_jobs();
        record_runs(&jobs).await;
        let qa = jobs.for_org(tt.org(Side::A), tt.pools()).await.unwrap();
        qa.dispatch(&reset("dry")).await.unwrap();
        let a = tt.pool(Side::A).await.unwrap();
        let before = payloads(&a, "rustango_jobs").await;
        use_key(NEW_KEY, Some(OLD_KEY));
        let check = tenancy_manage(tt, &["check", "--deploy"]).await;
        let slug = tt.org(Side::A).slug.clone();
        assert!(
            check.contains("open only under RUSTANGO_SECRET_KEY_PREVIOUS") && check.contains(&slug),
            "{check}"
        );
        let dry = tenancy_manage(tt, &["reseal-jobs"]).await;
        assert!(
            dry.contains("reseal-jobs: 1 under the previous key"),
            "{dry}"
        );
        assert_eq!(
            payloads(&a, "rustango_jobs").await,
            before,
            "a dry run wrote"
        );
    }

    /// `reseal-tenant-secrets --apply` re-seals each tenant's job rows too.
    async fn reseal_tenant_secrets_reseals_jobs<DB: TenantDb>(tt: &TwoTenants<DB>) {
        use_key(OLD_KEY, None);
        let jobs = tenant_jobs();
        record_runs(&jobs).await;
        let qb = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
        qb.dispatch(&reset("secrets")).await.unwrap();
        use_key(NEW_KEY, Some(OLD_KEY));
        let out = tenancy_manage(tt, &["reseal-tenant-secrets", "--apply"]).await;
        assert!(out.contains("1 re-sealed"), "{out}");
        use_key(NEW_KEY, None);
        let workers = jobs.start(tt.pools().clone()).await.expect("start");
        let done = wait_until(|| ran("secrets")).await;
        workers.shutdown().await;
        assert!(done, "the re-sealed tenant job never ran: {out}");
    }

    /// A switched-off tenant keeps its queue: its jobs move to the new key
    /// too, or they are lost when the old key goes.
    async fn a_switched_off_tenants_jobs_are_resealed<DB: TenantDb>(tt: &TwoTenants<DB>) {
        use rustango::core::tenant::Org;
        use rustango::core::Column as _;
        use rustango::sql::UpdaterPool as _;
        for verb in ["reseal-tenant-secrets", "reseal-jobs"] {
            use_key(OLD_KEY, None);
            let jobs = tenant_jobs();
            record_runs(&jobs).await;
            let qb = jobs.for_org(tt.org(Side::B), tt.pools()).await.unwrap();
            qb.dispatch(&reset(verb)).await.unwrap();
            let slug = tt.org(Side::B).slug.clone();
            let registry = tt.pools().registry_pool();
            let active = |on: bool| {
                Org::objects()
                    .where_(Org::slug.eq(slug.clone()))
                    .update()
                    .set_typed(Org::active.set(on))
            };
            active(false).execute(&registry).await.expect("switch off");

            use_key(NEW_KEY, Some(OLD_KEY));
            let check = tenancy_manage(tt, &["check", "--deploy"]).await;
            assert!(
                check.contains(&format!("{slug} (1)"))
                    && check.contains("run `reseal-tenant-secrets --apply` before unsetting"),
                "{check}"
            );
            let out = tenancy_manage(tt, &[verb, "--apply"]).await;
            assert!(out.contains("1 re-sealed"), "{verb}: {out}");

            active(true).execute(&registry).await.expect("switch on");
            use_key(NEW_KEY, None);
            let workers = jobs.start(tt.pools().clone()).await.expect("start");
            let done = wait_until(|| ran(verb)).await;
            workers.shutdown().await;
            assert!(done, "the job of the switched-off tenant never ran: {out}");
        }
    }

    /// Sealed tenant URLs need the old key too, and no job row waits for it:
    /// `check --deploy` names the verb for as long as that key is set.
    async fn check_names_the_reseal_verb_while_the_old_key_is_set<DB: TenantDb>(
        tt: &TwoTenants<DB>,
    ) {
        use_key(NEW_KEY, Some(OLD_KEY));
        let set = tenancy_manage(tt, &["check", "--deploy"]).await;
        assert!(set.contains("RUSTANGO_SECRET_KEY_PREVIOUS is set"), "{set}");
        assert!(set.contains("`reseal-tenant-secrets --apply`"), "{set}");
        use_key(NEW_KEY, None);
        let unset = tenancy_manage(tt, &["check", "--deploy"]).await;
        assert!(
            !unset.contains("RUSTANGO_SECRET_KEY_PREVIOUS is set"),
            "{unset}"
        );
    }

    macro_rules! arm {
        ($name:ident, $db:ty, $ctor:ident) => {
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                std::env::set_var("RUSTANGO_HOST_GEN_CHECK_SECS", "0");
                let _guard = rustango::testkit::matrix::live_lock().lock().await;
                fresh_records();
                use_key(NEW_KEY, None);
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
        };
    }

    rows! {
        a_row_copied_to_another_tenant_fails,
        reseal_jobs_keeps_each_tenant_binding,
        tenancy_check_warns_and_a_dry_run_writes_nothing,
        reseal_tenant_secrets_reseals_jobs,
        a_switched_off_tenants_jobs_are_resealed,
        check_names_the_reseal_verb_while_the_old_key_is_set,
    }
}
