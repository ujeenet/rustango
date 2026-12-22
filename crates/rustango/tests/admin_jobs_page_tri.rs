//! The admin's Jobs page (`/__jobs`): who sees what, each action's gate,
//! retry under the job's own id, escaping, keyset paging, races. Single
//! databases on every backend, then two tenants through one router.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin",
    feature = "jobs-postgres",
    feature = "testkit"
))]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use rustango::core::SqlValue;
use rustango::jobs::pg::PgJobQueue;
use rustango::jobs::{
    Dispatch, Job, JobCtx, JobError, JobLimit, JobQueue, JobRegistry, JobSink, UniqueKey,
};
use rustango::orm::audit::AuditLog;
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};
use tower::ServiceExt as _;

#[derive(Serialize, Deserialize)]
struct Mail {
    to: String,
}

impl Job for Mail {
    const NAME: &'static str = "ajp:mail";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Fails for good while `FAIL` is set; records each run's id and attempt.
#[derive(Serialize, Deserialize)]
struct Flaky {
    n: u32,
}

impl Job for Flaky {
    const NAME: &'static str = "ajp:flaky";
    const MAX_ATTEMPTS: u32 = 3;
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// Never works; three quick runs, then dead.
#[derive(Serialize, Deserialize)]
struct Stubborn {}

impl Job for Stubborn {
    const NAME: &'static str = "ajp:stubborn";
    const MAX_ATTEMPTS: u32 = 3;
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(1)
    }
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Retryable("again".into()))
    }
}

static FAIL: AtomicBool = AtomicBool::new(true);
static RUNS: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());
static MAIL_RUNS: AtomicU32 = AtomicU32::new(0);

const PAGE: &str = "/__jobs";

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    drop_table(pool, "rustango_jobs").await;
    drop_table(pool, "rustango_jobs_failed").await;
    drop_table(pool, "rustango_job_runs").await;
    PgJobQueue::ensure_table(pool).await.expect("job tables");
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    AuditLog::delete_where("entity_table", "rustango_jobs", pool)
        .await
        .expect("clear audit rows");
    FAIL.store(true, Ordering::SeqCst);
    RUNS.lock().unwrap().clear();
}

fn app(pool: &Pool) -> Router {
    rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build()
}

fn app_with(pool: &Pool, perms: &[&str]) -> Router {
    rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .with_user_perms(perms.iter().map(|p| (*p).to_owned()))
        .build()
}

struct Reply {
    status: StatusCode,
    body: String,
    location: String,
}

async fn send(app: &Router, method: &str, uri: &str) -> Reply {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT, "text/html")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let location = res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        location,
    }
}

async fn get(app: &Router, uri: &str) -> Reply {
    send(app, "GET", uri).await
}

async fn post(app: &Router, uri: &str) -> Reply {
    send(app, "POST", uri).await
}

async fn exec(pool: &Pool, sql: &str, binds: Vec<SqlValue>) {
    rustango::sql::raw_execute_pool(sql, binds, pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn ph(pool: &Pool, n: usize) -> String {
    pool.dialect().placeholder(n)
}

fn at(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap()
}

/// A recent enqueue time, `n` µs apart per row.
fn created(n: i64) -> DateTime<Utc> {
    at(1_766_000_000_000_000 + n)
}

struct DeadRow<'a> {
    job_id: i64,
    name: &'a str,
    error: &'a str,
    created: Option<DateTime<Utc>>,
    failed: DateTime<Utc>,
    attempts: i32,
    max: Option<i32>,
    unique: Option<&'a str>,
    payload: serde_json::Value,
}

impl Default for DeadRow<'_> {
    fn default() -> Self {
        Self {
            job_id: 1,
            name: Mail::NAME,
            error: "boom",
            created: Some(created(1)),
            failed: Utc::now(),
            attempts: 1,
            max: Some(5),
            unique: None,
            payload: serde_json::json!({ "to": "ann@example.com" }),
        }
    }
}

/// Insert a dead row; its job id as the page writes it.
async fn dead(pool: &Pool, r: DeadRow<'_>) -> String {
    let cols =
        "job_id, name, payload, attempts, error, created_at, failed_at, max_attempts, unique_key";
    let marks: Vec<String> = (1..=9).map(|n| ph(pool, n)).collect();
    let sql = format!(
        "INSERT INTO rustango_jobs_failed ({cols}) VALUES ({})",
        marks.join(", ")
    );
    let opt_dt = |d: Option<DateTime<Utc>>| d.map_or(SqlValue::Null, SqlValue::DateTime);
    exec(
        pool,
        &sql,
        vec![
            SqlValue::I64(r.job_id),
            SqlValue::String(r.name.into()),
            SqlValue::Json(r.payload),
            SqlValue::I32(r.attempts),
            SqlValue::String(r.error.into()),
            opt_dt(r.created),
            SqlValue::DateTime(r.failed),
            r.max.map_or(SqlValue::Null, SqlValue::I32),
            r.unique
                .map_or(SqlValue::Null, |u| SqlValue::String(u.into())),
        ],
    )
    .await;
    match r.created {
        Some(c) => format!("{}-{}", r.job_id, c.timestamp_micros()),
        None => r.job_id.to_string(),
    }
}

fn queue(pool: &Pool) -> PgJobQueue {
    PgJobQueue::new(pool.clone())
        .allow_unregistered_dispatch()
        .poll_interval(Duration::from_millis(50))
}

/// A waiting job's id.
async fn waiting(pool: &Pool, to: &str) -> String {
    queue(pool)
        .enqueue(&Mail { to: to.into() }, Dispatch::now())
        .await
        .expect("dispatch")
        .id()
        .as_str()
        .to_owned()
}

fn row_id(job: &str) -> i64 {
    job.split('-').next().unwrap().parse().unwrap()
}

/// Lock a waiting row as a worker would.
async fn hold(pool: &Pool, job: &str) {
    let sql = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'w1' WHERE id = {}",
        ph(pool, 1),
        ph(pool, 2)
    );
    exec(
        pool,
        &sql,
        vec![SqlValue::DateTime(Utc::now()), SqlValue::I64(row_id(job))],
    )
    .await;
}

async fn count(pool: &Pool, table: &str, filter: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}{filter}");
    let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, vec![], pool)
        .await
        .unwrap();
    rows[0].0
}

async fn audit_rows(pool: &Pool) -> Vec<(String, serde_json::Value)> {
    AuditLog::objects()
        .filter("entity_table", "rustango_jobs")
        .fetch(pool)
        .await
        .expect("audit rows")
        .into_iter()
        .map(|r| (r.entity_pk, r.changes))
        .collect()
}

async fn wait_until(f: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    f()
}

// ----------------------------------------------------------------- scenarios

/// Each state lists its own rows; the detail page finds a dead job by its
/// job id, not the dead row's own id; garbage and a wrong time are 404.
async fn lists_and_details_find_each_state(pool: &Pool) {
    let w = waiting(pool, "w@example.com").await;
    let r = waiting(pool, "r@example.com").await;
    hold(pool, &r).await;
    // The dead row's own id is 1; its job id is 777.
    let d = dead(
        pool,
        DeadRow {
            job_id: 777,
            error: "smtp refused",
            ..Default::default()
        },
    )
    .await;
    let app = app(pool);
    let list = |state: &'static str| {
        let app = app.clone();
        async move { get(&app, &format!("{PAGE}?state={state}")).await }
    };
    let page = list("waiting").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains(&w) && !page.body.contains(&r),
        "{}",
        page.body
    );
    let page = list("running").await;
    assert!(
        page.body.contains(&r) && !page.body.contains(&w),
        "{}",
        page.body
    );
    // A heartbeat moves `locked_at`, so neither view may call it the start.
    let running = get(&app, &format!("{PAGE}/{r}")).await;
    for body in [&page.body, &running.body] {
        assert!(
            body.contains("Last seen") && !body.contains("Started"),
            "{body}"
        );
    }
    let page = get(&app, PAGE).await;
    assert!(
        page.body.contains(&d) && page.body.contains("smtp refused"),
        "dead is the default"
    );
    assert!(
        !page.body.contains("ann@example.com"),
        "a payload in the list"
    );

    let detail = get(&app, &format!("{PAGE}/{d}")).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.body);
    assert!(detail.body.contains("smtp refused") && detail.body.contains("ann@example.com"));
    let wrong_time = format!("777-{}", created(2).timestamp_micros());
    let own_id = format!("1-{}", created(1).timestamp_micros());
    for bad in [
        "x",
        "0",
        "777-",
        "777-x",
        wrong_time.as_str(),
        own_id.as_str(),
    ] {
        let r = get(&app, &format!("{PAGE}/{bad}")).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{bad}");
    }
    // The sidebar links the page.
    assert!(page.body.contains("href=\"/__jobs\""), "no sidebar link");
}

/// `view` alone: no payload, no buttons, no sidebar link without it. An
/// allow list of model tables does not hide the page.
async fn codenames_decide_what_a_user_sees(pool: &Pool) {
    let d = dead(pool, DeadRow::default()).await;
    let viewer = app_with(pool, &["rustango_jobs.view"]);
    let page = get(&viewer, &format!("{PAGE}/{d}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        !page.body.contains("ann@example.com"),
        "payload without view_payload"
    );
    assert!(page.body.contains("Hidden"), "{}", page.body);
    assert!(!page.body.contains("/retry") && !page.body.contains("/delete"));
    let reader = app_with(pool, &["rustango_jobs.view", "rustango_jobs.view_payload"]);
    assert!(get(&reader, &format!("{PAGE}/{d}"))
        .await
        .body
        .contains("ann@example.com"));

    let none = app_with(pool, &["other.view"]);
    assert_eq!(get(&none, PAGE).await.status, StatusCode::FORBIDDEN);
    let home = get(&none, "/").await;
    assert!(
        !home.body.contains("href=\"/__jobs\""),
        "link without the codename"
    );

    let shown_only = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .show_only(["some_model"])
        .build();
    assert_eq!(get(&shown_only, PAGE).await.status, StatusCode::OK);
}

/// Never works, and says so with markup in it.
#[derive(Serialize, Deserialize)]
struct Loud;

impl Job for Loud {
    const NAME: &'static str = "ajp:loud";
    const MAX_ATTEMPTS: u32 = 2;
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(1)
    }
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Retryable("<b>loud</b> cause".into()))
    }
}

/// The History tab lists ended runs, by type and result, with a summary;
/// a finished job opens from it, without its payload or a button.
async fn the_history_shows_what_ran(pool: &Pool) {
    let q = queue(pool).run_history(rustango::jobs::RunHistory::new());
    q.register::<Mail>().await;
    q.register::<Loud>().await;
    let mail = Mail {
        to: "ann@example.com".into(),
    };
    let done = q.enqueue(&mail, Dispatch::now()).await.unwrap();
    let done = done.id().as_str().to_owned();
    let loud = q.enqueue(&Loud, Dispatch::now()).await.unwrap();
    let loud = loud.id().as_str().to_owned();
    let app = app(pool);
    let empty = get(&app, &format!("{PAGE}?state=history")).await.body;
    assert!(
        empty.contains("No runs") && empty.contains("run_history("),
        "{empty}"
    );
    q.start().await;
    let end = Instant::now() + Duration::from_secs(10);
    while count(pool, "rustango_job_runs", "").await < 3 {
        assert!(Instant::now() < end, "three runs never ended");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    q.shutdown().await;

    let all = get(&app, &format!("{PAGE}?state=history")).await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.body);
    for word in [
        &done,
        &loud,
        "Failed, tries left",
        "By type",
        "3 runs",
        "No waiting job is overdue",
    ] {
        assert!(all.body.contains(word), "no {word}: {}", all.body);
    }
    assert!(!all.body.contains("<b>loud"), "an error is not escaped");
    let failed = get(&app, &format!("{PAGE}?state=history&result=failed"))
        .await
        .body;
    assert!(failed.contains("1 matching run."), "{failed}");
    assert!(
        failed.contains(&loud) && !failed.contains(&done),
        "{failed}"
    );
    let typed = get(&app, &format!("{PAGE}?state=history&type=ajp:mail"))
        .await
        .body;
    assert!(typed.contains(&done) && !typed.contains(&loud), "{typed}");

    let page = get(&app, &format!("{PAGE}/{done}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Finished") && page.body.contains("This job is done"));
    assert!(!page.body.contains("<h2>Payload</h2>") && !page.body.contains("/retry"));
    for action in ["retry", "cancel", "delete"] {
        let r = post(&app, &format!("{PAGE}/{done}/{action}")).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{action}");
    }
    let page = get(&app, &format!("{PAGE}/{loud}")).await.body;
    assert_eq!(page.matches("data-label=\"Result\"").count(), 2, "{page}");
    assert!(page.contains("/retry") && page.contains("<h2>Payload</h2>"));

    // Deleting the job blanks why it failed; when it ran stays.
    let r = post(&app, &format!("{PAGE}/{loud}/delete")).await;
    assert!(r.location.contains("_notice=deleted"), "{}", r.location);
    let page = get(&app, &format!("{PAGE}/{loud}")).await.body;
    assert!(page.contains("This job is gone"), "{page}");
    assert_eq!(page.matches("data-label=\"Result\"").count(), 2, "{page}");
    assert!(
        !page.contains("loud&lt;") && !page.contains(" cause"),
        "{page}"
    );
    assert_eq!(
        count(pool, "rustango_job_runs", " WHERE error IS NOT NULL").await,
        0
    );

    let none = app_with(pool, &["other.view"]);
    for uri in [format!("{PAGE}?state=history"), format!("{PAGE}/{done}")] {
        assert_eq!(get(&none, &uri).await.status, StatusCode::FORBIDDEN);
    }
}

/// Every job link of the history from `uri` on, following "next".
async fn walk(app: &Router, uri: &str) -> Vec<String> {
    let (mut uri, mut seen) = (uri.to_owned(), Vec::new());
    for _ in 0..20 {
        let body = get(app, &uri).await.body.replace("&#x2F;", "/");
        let links = body.split(r#"<td data-label="Job"><a class="mono" href=""#);
        seen.extend(
            links
                .skip(1)
                .map(|l| l.split('"').next().unwrap().to_owned()),
        );
        let Some(next) = body.split(r#"rel="next" href=""#).nth(1) else {
            return seen;
        };
        uri = next.split('"').next().unwrap().replace("&amp;", "&");
    }
    panic!("the pages never end");
}

/// The pages show each run once, newest first, with a filter too, also when
/// what it looks for is beyond the rows one page searches.
async fn the_history_pages_lose_no_run(pool: &Pool) {
    let add = |job: i64, outcome: &'static str| async move {
        let sql = format!(
            "INSERT INTO rustango_job_runs (job_id, job_created_at, attempt, name, outcome, \
             started_at, finished_at, duration_us, worker) \
             VALUES ({job}, {}, 1, 'ajp:mail', '{outcome}', {}, {}, 5, 'w')",
            ph(pool, 1),
            ph(pool, 2),
            ph(pool, 3),
        );
        let time = SqlValue::DateTime(created(job));
        exec(pool, &sql, vec![time.clone(), time.clone(), time]).await;
    };
    let link = |job: i64| format!("{PAGE}/{job}-{}", created(job).timestamp_micros());
    let app = app(pool);
    for job in 1..=130 {
        add(job, if job % 2 == 0 { "failed" } else { "ok" }).await;
    }
    let all: Vec<String> = (1..=130).rev().map(link).collect();
    assert_eq!(walk(&app, &format!("{PAGE}?state=history")).await, all);
    let failed: Vec<String> = (1..=130).rev().filter(|j| j % 2 == 0).map(link).collect();
    let only = format!("{PAGE}?state=history&result=failed");
    assert_eq!(walk(&app, &only).await, failed);

    for _ in 0..6 {
        let sql = "INSERT INTO rustango_job_runs (job_id, job_created_at, attempt, name, outcome, \
                   started_at, finished_at, duration_us, worker) \
                   SELECT job_id, job_created_at, attempt, name, outcome, started_at, \
                   finished_at, duration_us, worker FROM rustango_job_runs WHERE outcome = 'ok'";
        exec(pool, sql, vec![]).await;
    }
    add(131, "failed").await;
    let failed: Vec<String> = std::iter::once(link(131)).chain(failed).collect();
    assert_eq!(walk(&app, &only).await, failed, "past 4,095 good runs");
}

/// A recorded run's start stands beside its heartbeat, and an overdue job
/// beside the history: stopped workers write no runs.
async fn a_start_and_an_overdue_job_show(pool: &Pool) {
    let r = waiting(pool, "r@example.com").await;
    hold(pool, &r).await;
    let sql = format!("UPDATE rustango_jobs SET started_at = {}", ph(pool, 1));
    exec(pool, &sql, vec![SqlValue::DateTime(created(0))]).await;
    waiting(pool, "w@example.com").await;
    let sql = format!(
        "UPDATE rustango_jobs SET run_at = {} WHERE locked_at IS NULL",
        ph(pool, 1)
    );
    let due = Utc::now() - chrono::Duration::minutes(125);
    exec(pool, &sql, vec![SqlValue::DateTime(due)]).await;
    let app = app(pool);
    for uri in [format!("{PAGE}?state=running"), format!("{PAGE}/{r}")] {
        let body = get(&app, &uri).await.body;
        assert!(
            body.contains("Last seen") && body.contains("Started"),
            "{body}"
        );
        let start = created(0).format("%Y-%m-%d %H:%M:%S UTC").to_string();
        assert!(body.contains(&start), "{body}");
    }
    let history = get(&app, &format!("{PAGE}?state=history")).await.body;
    assert!(history.contains("due for 2 h 5 min"), "{history}");
    rustango::testkit::matrix::drop_table(pool, "rustango_job_runs").await;
    let older = get(&app, &format!("{PAGE}?state=history")).await;
    assert_eq!(older.status, StatusCode::OK);
    assert!(
        !older.body.contains("state=history"),
        "a tab without a table"
    );
}

/// Every action: no codename 403, read-only 403, garbage or wrong time 404.
async fn every_action_checks_its_codename_and_read_only(pool: &Pool) {
    let d = dead(pool, DeadRow::default()).await;
    let w = waiting(pool, "x@example.com").await;
    let viewer = app_with(pool, &["rustango_jobs.view"]);
    let read_only = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .read_only(["rustango_jobs"])
        .build();
    let full = app(pool);
    let wrong = format!("1-{}", created(9).timestamp_micros());
    for (action, job) in [("retry", &d), ("cancel", &w), ("delete", &d)] {
        let uri = format!("{PAGE}/{job}/{action}");
        assert_eq!(
            post(&viewer, &uri).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
        assert_eq!(
            post(&read_only, &uri).await.status,
            StatusCode::FORBIDDEN,
            "{uri} read-only"
        );
        for bad in ["nope", wrong.as_str()] {
            let r = post(&full, &format!("{PAGE}/{bad}/{action}")).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{action} {bad}");
        }
    }
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 1);
    assert_eq!(count(pool, "rustango_jobs", "").await, 1);
    assert!(audit_rows(pool).await.is_empty());
}

/// Cancel drops a waiting job of any queue; a running one stays.
async fn cancel_drops_only_a_waiting_job(pool: &Pool) {
    let w = waiting(pool, "w@example.com").await;
    let r = waiting(pool, "r@example.com").await;
    hold(pool, &r).await;
    let app = app(pool);
    let done = post(&app, &format!("{PAGE}/{w}/cancel")).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert!(
        done.location.contains("_notice=job_cancelled"),
        "{}",
        done.location
    );
    let started = post(&app, &format!("{PAGE}/{r}/cancel")).await;
    assert!(
        started.location.contains("_notice=job_started"),
        "{}",
        started.location
    );
    assert_eq!(
        count(pool, "rustango_jobs", "").await,
        1,
        "the running job went"
    );
    let audit = audit_rows(pool).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, w);
    assert_eq!(audit[0].1["__action"], "cancel");
}

/// Delete takes the dead row by its job id; a live job only out of attempts.
async fn delete_hits_the_right_row(pool: &Pool) {
    let first = dead(
        pool,
        DeadRow {
            job_id: 50,
            ..Default::default()
        },
    )
    .await;
    let second = dead(
        pool,
        DeadRow {
            job_id: 1,
            created: Some(created(2)),
            ..Default::default()
        },
    )
    .await;
    let app = app(pool);
    // The second dead row's own id is 2; job 50's own id is 1.
    let r = post(&app, &format!("{PAGE}/{first}/delete")).await;
    assert!(r.location.contains("_notice=deleted"), "{}", r.location);
    let left: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT job_id FROM rustango_jobs_failed", vec![], pool)
            .await
            .unwrap();
    assert_eq!(left, [(1,)], "deleted the wrong dead row");
    let _ = second;

    let fresh = waiting(pool, "f@example.com").await;
    let r = post(&app, &format!("{PAGE}/{fresh}/delete")).await;
    assert!(
        r.location.contains("_notice=job_has_attempts"),
        "{}",
        r.location
    );
    let spent = waiting(pool, "s@example.com").await;
    let sql = format!(
        "UPDATE rustango_jobs SET attempt = max_attempts WHERE id = {}",
        ph(pool, 1)
    );
    exec(pool, &sql, vec![SqlValue::I64(row_id(&spent))]).await;
    hold(pool, &spent).await;
    let page = get(&app, &format!("{PAGE}?state=running")).await;
    assert!(page.body.contains("out of attempts"), "{}", page.body);
    let detail = get(&app, &format!("{PAGE}/{spent}")).await.body;
    assert!(
        !detail.contains("/delete"),
        "a held job offers delete: {detail}"
    );
    let r = post(&app, &format!("{PAGE}/{spent}/delete")).await;
    assert!(r.location.contains("_notice=job_running"), "{}", r.location);
    // Its worker is gone: the lock is older than any lease.
    let sql = format!(
        "UPDATE rustango_jobs SET locked_at = {} WHERE id = {}",
        ph(pool, 1),
        ph(pool, 2)
    );
    let old = Utc::now() - chrono::Duration::hours(1);
    exec(
        pool,
        &sql,
        vec![SqlValue::DateTime(old), SqlValue::I64(row_id(&spent))],
    )
    .await;
    let detail = get(&app, &format!("{PAGE}/{spent}")).await.body;
    assert!(detail.contains("/delete"), "{detail}");
    let r = post(&app, &format!("{PAGE}/{spent}/delete")).await;
    assert!(r.location.contains("_notice=deleted"), "{}", r.location);
    assert_eq!(count(pool, "rustango_jobs", "").await, 1);
    let audit = audit_rows(pool).await;
    assert_eq!(audit.len(), 2);
    for (_, changes) in &audit {
        assert_eq!(changes["__action"], "delete");
        assert!(changes.get("error").is_none() && changes["error_sha256"].is_string());
        assert!(!changes.to_string().contains("boom") && !changes.to_string().contains("ann@"));
    }
}

/// A live row with the dead job's id, and no holder of its unique key: the
/// id clashed, whatever MySQL's error says.
async fn a_clashing_id_is_not_called_a_unique_key(pool: &Pool) {
    issued_up_to(pool, 100).await;
    let d = dead(
        pool,
        DeadRow {
            job_id: 60,
            unique: Some("k-60"),
            ..Default::default()
        },
    )
    .await;
    let sql = format!(
        "INSERT INTO rustango_jobs (id, name, payload, attempt, max_attempts, run_at, created_at) \
         VALUES (60, 'ajp:other', {}, 0, 1, {}, {})",
        ph(pool, 1),
        ph(pool, 2),
        ph(pool, 3)
    );
    let now = SqlValue::DateTime(Utc::now());
    exec(
        pool,
        &sql,
        vec![SqlValue::Json(serde_json::json!({})), now.clone(), now],
    )
    .await;
    let r = post(&app(pool), &format!("{PAGE}/{d}/retry")).await;
    assert!(
        r.location.contains("_notice=job_id_taken"),
        "{}",
        r.location
    );
}

/// A job that may try for ever shows its tries, not the largest number.
async fn a_job_without_a_limit_shows_none(pool: &Pool) {
    let q = queue(pool);
    let done = q.enqueue(&Stubborn {}, Dispatch::now()).await.unwrap();
    let id = done.id().as_str().to_owned();
    let app = app(pool);
    let one = get(&app, &format!("{PAGE}/{id}")).await.body;
    assert!(one.contains("0 of 3"), "{one}");
    exec(
        pool,
        "UPDATE rustango_jobs SET max_attempts = 2147483647",
        vec![],
    )
    .await;
    for path in [format!("{PAGE}/{id}"), format!("{PAGE}?state=waiting")] {
        let r = get(&app, &path).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert!(!r.body.contains("2147483647"), "{path}: {}", r.body);
    }
}

/// Every retry gives the original three runs, not all the runs so far.
async fn each_retry_gives_the_original_runs(pool: &Pool) {
    let q = queue(pool);
    q.register::<Stubborn>().await;
    q.start().await;
    let done = q.enqueue(&Stubborn {}, Dispatch::now()).await.unwrap();
    let id = done.id().as_str().to_owned();
    let app = app(pool);
    let mut deaths = Vec::new();
    for round in 0..3 {
        if round > 0 {
            let r = post(&app, &format!("{PAGE}/{id}/retry")).await;
            assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
        }
        let start = Instant::now();
        while count(pool, "rustango_jobs_failed", "").await == 0 {
            assert!(start.elapsed() < Duration::from_secs(20), "round {round}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let dead: Vec<(i32, Option<i32>)> = rustango::sql::raw_query_pool(
            "SELECT attempts, budget FROM rustango_jobs_failed",
            vec![],
            pool,
        )
        .await
        .unwrap();
        deaths.extend(dead);
    }
    q.shutdown().await;
    assert_eq!(deaths, [(3, None), (6, Some(3)), (9, Some(3))]);
}

/// A retried limited job keeps its limit: listed as waiting, it runs only
/// once the seat another process holds is free.
async fn a_retried_job_still_obeys_its_limit(pool: &Pool) {
    let limit = || JobLimit::new("one-at-a-time", std::num::NonZeroU32::MIN).unwrap();
    let q = queue(pool);
    q.register_with(|_: Flaky, _| async move {
        if FAIL.load(Ordering::SeqCst) {
            return Err(JobError::Fatal("down".into()));
        }
        Ok(())
    })
    .await;
    let done = q
        .enqueue(&Flaky { n: 1 }, Dispatch::now().limit(limit()))
        .await
        .unwrap();
    let id = done.id().as_str().to_owned();
    q.start().await;
    let start = Instant::now();
    while count(pool, "rustango_jobs_failed", "").await == 0 {
        assert!(start.elapsed() < Duration::from_secs(20), "never died");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    FAIL.store(false, Ordering::SeqCst);
    // Another process runs a job of the same key.
    let held = queue(pool)
        .enqueue(
            &Mail { to: "x".into() },
            Dispatch::after(Duration::from_secs(3600)).limit(limit()),
        )
        .await
        .unwrap();
    hold(pool, held.id().as_str()).await;

    let app = app(pool);
    let r = post(&app, &format!("{PAGE}/{id}/retry")).await;
    assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let live: Vec<(Option<String>, Option<i32>)> = rustango::sql::raw_query_pool(
        "SELECT limit_key, limit_max FROM rustango_jobs WHERE locked_at IS NULL",
        vec![],
        pool,
    )
    .await
    .unwrap();
    assert_eq!(live, [(Some("one-at-a-time".to_owned()), Some(1))]);
    let page = get(&app, &format!("{PAGE}?state=waiting")).await.body;
    assert!(page.contains(&id), "{page}");

    exec(
        pool,
        "DELETE FROM rustango_jobs WHERE locked_by = 'w1'",
        vec![],
    )
    .await;
    let start = Instant::now();
    while count(pool, "rustango_jobs", "").await > 0 {
        assert!(start.elapsed() < Duration::from_secs(20), "never ran");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    q.shutdown().await;
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 0);
}

/// Two very old dead rows of one job id: a delete takes one of them.
async fn a_delete_without_an_enqueue_time_takes_one_row(pool: &Pool) {
    for _ in 0..2 {
        dead(
            pool,
            DeadRow {
                job_id: 77,
                created: None,
                ..Default::default()
            },
        )
        .await;
    }
    let r = post(&app(pool), &format!("{PAGE}/77/delete")).await;
    assert!(r.location.contains("_notice=deleted"), "{}", r.location);
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 1);
}

/// A job that died runs again under its own id: the attempt keeps rising,
/// the budget is the stored one again, and the audit feed links the page.
async fn retry_keeps_the_job_id_and_the_budget(pool: &Pool) {
    let q = queue(pool);
    q.register_with(|j: Flaky, ctx: JobCtx| async move {
        RUNS.lock()
            .unwrap()
            .push((ctx.id().as_str().to_owned(), ctx.attempt()));
        if FAIL.load(Ordering::SeqCst) {
            return Err(JobError::Fatal(format!("down for <b>{}</b>", j.n)));
        }
        Ok(())
    })
    .await;
    let id = q
        .enqueue(&Flaky { n: 1 }, Dispatch::now())
        .await
        .unwrap()
        .id()
        .clone();
    q.start().await;
    assert!(
        wait_until(|| !RUNS.lock().unwrap().is_empty()).await,
        "never ran"
    );
    let start = Instant::now();
    while count(pool, "rustango_jobs_failed", "").await == 0
        && start.elapsed() < Duration::from_secs(10)
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let max: Vec<(Option<i32>, i32)> = rustango::sql::raw_query_pool(
        "SELECT max_attempts, attempts FROM rustango_jobs_failed",
        vec![],
        pool,
    )
    .await
    .unwrap();
    assert_eq!(max, [(Some(3), 1)], "bury keeps the budget");

    FAIL.store(false, Ordering::SeqCst);
    let app = app(pool);
    let r = post(&app, &format!("{PAGE}/{}/retry", id.as_str())).await;
    assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
    assert!(
        wait_until(|| RUNS.lock().unwrap().len() == 2).await,
        "the retried job never ran"
    );
    q.shutdown().await;
    let runs = RUNS.lock().unwrap().clone();
    assert_eq!(runs[0].0, id.as_str());
    assert_eq!(
        runs[1],
        (id.as_str().to_owned(), 2),
        "same id, attempt rising"
    );
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 0);

    let audit = audit_rows(pool).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, id.as_str());
    assert_eq!(audit[0].1["__action"], "retry");
    assert_eq!(audit[0].1["max_attempts_after"], 4);
    assert!(
        !audit[0].1.to_string().contains("down for"),
        "error text in the audit log"
    );
    let feed = get(&app, "/__audit").await;
    assert!(
        feed.body
            .contains(&format!("href=\"/__jobs/{}\"", id.as_str())),
        "the feed links the job: {}",
        feed.body
    );
}

/// An old row without a budget gets one more run; one without an enqueue
/// time cannot come back; a taken unique key keeps the dead row.
async fn retry_refusals_keep_the_dead_row(pool: &Pool) {
    let app = app(pool);
    let old = dead(
        pool,
        DeadRow {
            job_id: 3,
            attempts: 4,
            max: None,
            ..Default::default()
        },
    )
    .await;
    let r = post(&app, &format!("{PAGE}/{old}/retry")).await;
    if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        // The id is above what the sequence handed out.
        assert!(
            r.location.contains("_notice=job_id_ahead"),
            "{}",
            r.location
        );
        assert_eq!(count(pool, "rustango_jobs_failed", "").await, 1);
        issued_up_to(pool, 100).await;
        let r = post(&app, &format!("{PAGE}/{old}/retry")).await;
        assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
    } else {
        assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
    }
    let live: Vec<(i64, i32, i32)> = rustango::sql::raw_query_pool(
        "SELECT id, attempt, max_attempts FROM rustango_jobs",
        vec![],
        pool,
    )
    .await
    .unwrap();
    assert_eq!(live, [(3, 4, 5)], "one more run for a row without a budget");

    let no_time = dead(
        pool,
        DeadRow {
            job_id: 4,
            created: None,
            ..Default::default()
        },
    )
    .await;
    let r = post(&app, &format!("{PAGE}/{no_time}/retry")).await;
    assert!(r.location.contains("_notice=job_no_time"), "{}", r.location);

    let holder = queue(pool)
        .enqueue(
            &Mail { to: "h".into() },
            Dispatch::now().unique(UniqueKey::new("k-1").unwrap()),
        )
        .await
        .unwrap()
        .id()
        .as_str()
        .to_owned();
    let keyed = dead(
        pool,
        DeadRow {
            job_id: 2,
            unique: Some("k-1"),
            created: Some(created(5)),
            ..Default::default()
        },
    )
    .await;
    let r = post(&app, &format!("{PAGE}/{keyed}/retry")).await;
    assert!(r.location.contains("_notice=job_unique"), "{}", r.location);
    assert!(
        r.location.contains(&holder),
        "links the holder: {}",
        r.location
    );
    assert_eq!(
        count(pool, "rustango_jobs_failed", "").await,
        2,
        "the refusals dropped a dead row"
    );
}

/// MySQL and SQLite raise their counter past an explicit id, so a new
/// dispatch never takes a retried job's id.
async fn a_retried_id_is_not_handed_out_again(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        return;
    }
    let d = dead(
        pool,
        DeadRow {
            job_id: 1_000,
            ..Default::default()
        },
    )
    .await;
    let r = post(&app(pool), &format!("{PAGE}/{d}/retry")).await;
    assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
    let next = waiting(pool, "n@example.com").await;
    assert!(row_id(&next) > 1_000, "{next}");
}

/// A sealed payload shows its key and size, never its ciphertext.
async fn a_sealed_payload_stays_sealed(pool: &Pool) {
    let ct = "U0VDUkVULUNJUEhFUlRFWFQtYnl0ZXM=";
    let d = dead(
        pool,
        DeadRow {
            payload: serde_json::json!({ "$rustango_sealed": 1, "kid": "kid-7", "ct": ct }),
            ..Default::default()
        },
    )
    .await;
    let page = get(&app(pool), &format!("{PAGE}/{d}")).await;
    assert!(
        page.body.contains("kid-7") && page.body.contains("sealed"),
        "{}",
        page.body
    );
    assert!(!page.body.contains(ct), "the ciphertext reached the page");
}

/// A job type and an error holding markup render escaped in the list, the
/// paging links and the detail.
async fn markup_in_a_job_is_escaped(pool: &Pool) {
    let evil = "<script>alert(1)</script>";
    let d = dead(
        pool,
        DeadRow {
            name: evil,
            error: evil,
            ..Default::default()
        },
    )
    .await;
    let app = app(pool);
    let list = get(
        &app,
        &format!(
            "{PAGE}?type={}",
            rustango::http::url_codec::url_encode(evil)
        ),
    )
    .await;
    let detail = get(&app, &format!("{PAGE}/{d}")).await;
    for page in [&list, &detail] {
        assert_eq!(page.status, StatusCode::OK);
        assert!(!page.body.contains(evil), "raw markup: {}", page.body);
        assert!(page.body.contains("&lt;script&gt;"), "{}", page.body);
    }
}

/// Paging over rows with equal times skips and repeats none.
async fn keyset_paging_with_equal_times(pool: &Pool) {
    let same = Utc::now();
    let mut want = Vec::new();
    for n in 0..120 {
        want.push(
            dead(
                pool,
                DeadRow {
                    job_id: 10_000 + n,
                    created: Some(created(n)),
                    failed: same,
                    ..Default::default()
                },
            )
            .await,
        );
    }
    // Running rows share a millisecond `locked_at` too.
    for _ in 0..60 {
        let j = waiting(pool, "p").await;
        want.push(j);
    }
    let lock = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'w'",
        ph(pool, 1)
    );
    exec(pool, &lock, vec![SqlValue::DateTime(same)]).await;
    let app = app(pool);
    let mut seen = Vec::new();
    for state in ["dead", "running"] {
        let mut uri = format!("{PAGE}?state={state}");
        for _ in 0..10 {
            let page = get(&app, &uri).await;
            assert_eq!(page.status, StatusCode::OK);
            for id in want
                .iter()
                .filter(|id| page.body.contains(&format!(">{id}<")))
            {
                seen.push(id.clone());
            }
            let Some(next) = page.body.split("rel=\"next\" href=\"").nth(1) else {
                break;
            };
            uri = next.split('"').next().unwrap().replace("&amp;", "&");
        }
    }
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), seen.len(), "a row repeated");
    assert_eq!(seen.len(), want.len(), "a row skipped");
}

/// A filter reads a window in index order and says so when it fills.
async fn a_filter_searches_a_window(pool: &Pool) {
    let d = dead(
        pool,
        DeadRow {
            job_id: 5,
            name: "ajp:needle",
            ..Default::default()
        },
    )
    .await;
    let app = app(pool);
    let page = get(&app, &format!("{PAGE}?state=dead&type=ajp:needle")).await;
    assert!(
        page.body.contains(&d) && page.body.contains("1 matching"),
        "{}",
        page.body
    );
    let page = get(&app, &format!("{PAGE}?state=dead&type=AJP:NEEDLE")).await;
    assert!(!page.body.contains(&d), "a filter is exact: {}", page.body);
}

/// Without job tables the page says so.
async fn no_job_tables_is_a_notice(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    drop_table(pool, "rustango_jobs").await;
    drop_table(pool, "rustango_jobs_failed").await;
    let page = get(&app(pool), PAGE).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("No job tables in this database."),
        "{}",
        page.body
    );
    PgJobQueue::ensure_table(pool).await.unwrap();
}

/// On PostgreSQL, let the live table's sequence pass `id`, so a retry of
/// an id at or below it is allowed.
async fn issued_up_to(pool: &Pool, id: i64) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        let sql = format!("SELECT setval(pg_get_serial_sequence('rustango_jobs', 'id'), {id})");
        exec(pool, &sql, vec![]).await;
    }
}

/// The live table lost `context`: a dead row holding one waits for `migrate`.
async fn drop_live_context(pool: &Pool) -> String {
    let d = dead(pool, DeadRow::default()).await;
    exec(
        pool,
        "UPDATE rustango_jobs_failed SET context = '{\"a\": 1}'",
        vec![],
    )
    .await;
    exec(
        pool,
        "ALTER TABLE rustango_jobs DROP COLUMN context",
        vec![],
    )
    .await;
    d
}

/// A dead row with a value the live table cannot hold is refused and kept.
async fn a_row_needing_a_missing_column_waits_for_migrate(pool: &Pool) {
    let d = drop_live_context(pool).await;
    issued_up_to(pool, 100).await;
    let r = post(&app(pool), &format!("{PAGE}/{d}/retry")).await;
    assert!(r.location.contains("_notice=job_migrate"), "{}", r.location);
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 1);
}

/// Purged while the retry waits for its lock: the job is gone, not stranded.
async fn a_purge_under_a_stranded_retry_says_gone(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return; // No row locks to wait on.
    }
    let d = drop_live_context(pool).await;
    let holder = pool.clone();
    let purge = tokio::spawn(async move {
        rustango::sql::atomic(&holder, |tx| {
            Box::pin(async move {
                let mut tx = tx.lock().await?;
                let _: Vec<(i64,)> = rustango::sql::raw_query_tx(
                    "SELECT id FROM rustango_jobs_failed FOR UPDATE",
                    vec![],
                    &mut tx,
                )
                .await?;
                tokio::time::sleep(Duration::from_millis(600)).await;
                rustango::sql::raw_execute_tx("DELETE FROM rustango_jobs_failed", vec![], &mut tx)
                    .await?;
                Ok::<_, rustango::sql::ExecError>(())
            })
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let r = post(&app(pool), &format!("{PAGE}/{d}/retry")).await;
    purge.await.unwrap().expect("purge");
    assert!(r.location.contains("_notice=job_gone"), "{}", r.location);
}

/// A purge that meets a retry's row lock waits; neither side is rolled back.
async fn a_purge_behind_a_retry_does_not_deadlock(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return; // One writer at a time.
    }
    for n in 0..200 {
        dead(
            pool,
            DeadRow {
                job_id: 1_000 + n,
                failed: Utc::now(),
                ..Default::default()
            },
        )
        .await;
    }
    dead(
        pool,
        DeadRow {
            job_id: 40,
            failed: at(1_000),
            ..Default::default()
        },
    )
    .await;
    let (locked, holding) = tokio::sync::oneshot::channel::<()>();
    let holder = pool.clone();
    // The retry's lock order: the row by its key, then its index entries.
    let retry = tokio::spawn(async move {
        rustango::sql::atomic(&holder, move |tx| {
            Box::pin(async move {
                let mut tx = tx.lock().await?;
                let row: Vec<(i64,)> = rustango::sql::raw_query_tx(
                    "SELECT id FROM rustango_jobs_failed WHERE job_id = 40",
                    vec![],
                    &mut tx,
                )
                .await?;
                let by_key = format!(" FROM rustango_jobs_failed WHERE id = {}", row[0].0);
                let _: Vec<(i64,)> = rustango::sql::raw_query_tx(
                    &format!("SELECT id{by_key} FOR UPDATE"),
                    vec![],
                    &mut tx,
                )
                .await?;
                let _ = locked.send(());
                tokio::time::sleep(Duration::from_millis(600)).await;
                rustango::sql::raw_execute_tx(&format!("DELETE{by_key}"), vec![], &mut tx).await?;
                Ok::<_, rustango::sql::ExecError>(())
            })
        })
        .await
    });
    holding.await.unwrap();
    let purged = PgJobQueue::purge_failed_jobs(pool, Duration::from_secs(3_600)).await;
    retry.await.unwrap().expect("retry");
    assert_eq!(purged.expect("purge"), 0);
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 200);
}

/// Two retries at once: one moves the job, the other finds it gone.
async fn two_retries_at_once_move_it_once(pool: &Pool) {
    let app = app(pool);
    issued_up_to(pool, 100).await;
    for n in 0..10 {
        let d = dead(
            pool,
            DeadRow {
                job_id: 20 + n,
                created: Some(created(n)),
                ..Default::default()
            },
        )
        .await;
        let uri = format!("{PAGE}/{d}/retry");
        let (a, b) = tokio::join!(post(&app, &uri), post(&app, &uri));
        let done = [&a, &b]
            .iter()
            .filter(|r| r.location.contains("_notice=job_retried"))
            .count();
        assert_eq!(done, 1, "{} / {}", a.location, b.location);
    }
    assert_eq!(count(pool, "rustango_jobs", "").await, 10);
    assert_eq!(count(pool, "rustango_jobs_failed", "").await, 0);
    assert_eq!(audit_rows(pool).await.len(), 10);
}

/// A retry racing a purge: either the job is back or it is purged.
async fn retry_racing_a_purge_ends_one_way(pool: &Pool) {
    let app = app(pool);
    issued_up_to(pool, 100).await;
    for n in 0..10 {
        let d = dead(
            pool,
            DeadRow {
                job_id: 40 + n,
                created: Some(created(n)),
                failed: at(1_000),
                ..Default::default()
            },
        )
        .await;
        let uri = format!("{PAGE}/{d}/retry");
        let (r, purged) = tokio::join!(
            post(&app, &uri),
            PgJobQueue::purge_failed_jobs(pool, Duration::ZERO)
        );
        let back = r.location.contains("_notice=job_retried");
        assert_eq!(back, purged.unwrap() == 0, "{}", r.location);
        let live = count(pool, "rustango_jobs", &format!(" WHERE id = {}", 40 + n)).await;
        assert_eq!(live == 1, back);
    }
}

/// Cancel racing a worker's claim: exactly one of them wins, every time.
async fn cancel_racing_a_claim_has_one_winner(pool: &Pool) {
    let q = queue(pool);
    q.register_with(|_: Mail, _| async move {
        MAIL_RUNS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
    .await;
    let app = app(pool);
    let before = MAIL_RUNS.load(Ordering::SeqCst);
    let mut ids = Vec::new();
    for n in 0..50 {
        let id = q
            .enqueue(&Mail { to: format!("{n}") }, Dispatch::now())
            .await
            .unwrap()
            .id()
            .as_str()
            .to_owned();
        ids.push(id);
    }
    // The workers start as the 50 cancels go out.
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(ids.len() + 1));
    let cancels = ids.iter().map(|id| {
        let (barrier, app) = (barrier.clone(), app.clone());
        async move {
            barrier.wait().await;
            post(&app, &format!("{PAGE}/{id}/cancel")).await
        }
    });
    let start = async {
        barrier.wait().await;
        q.start().await;
    };
    let (replies, ()) = tokio::join!(futures_util::future::join_all(cancels), start);
    let mut cancelled = 0;
    for r in replies {
        if r.location.contains("_notice=job_cancelled") {
            cancelled += 1;
        } else {
            // Claimed first: running, or already done and gone.
            assert!(
                r.location.contains("_notice=job_started")
                    || r.location.contains("_notice=job_gone")
                    || r.status == StatusCode::NOT_FOUND,
                "{} {}",
                r.status,
                r.location
            );
        }
    }
    let ran = || MAIL_RUNS.load(Ordering::SeqCst) - before;
    assert!(
        wait_until(|| ran() + cancelled == 50).await,
        "ran {} + cancelled {cancelled} != 50",
        ran()
    );
    q.shutdown().await;
    assert_eq!(ran() + cancelled, 50);
}

/// A cancel that saw the job waiting, then waits behind a claim: the claim
/// wins and the row stays.
async fn a_cancel_behind_a_claim_loses(pool: &Pool) {
    let id = waiting(pool, "c@example.com").await;
    let sql = format!(
        "UPDATE rustango_jobs SET locked_at = {}, locked_by = 'w1' WHERE id = {}",
        ph(pool, 1),
        ph(pool, 2)
    );
    let binds = vec![SqlValue::DateTime(Utc::now()), SqlValue::I64(row_id(&id))];
    let (claimed, claiming) = tokio::sync::oneshot::channel::<()>();
    let claimer = pool.clone();
    let claim = tokio::spawn(async move {
        rustango::sql::atomic(&claimer, move |tx| {
            Box::pin(async move {
                let mut tx = tx.lock().await?;
                rustango::sql::raw_execute_tx(&sql, binds, &mut tx).await?;
                let _ = claimed.send(());
                tokio::time::sleep(Duration::from_millis(700)).await;
                Ok::<_, rustango::sql::ExecError>(())
            })
        })
        .await
    });
    claiming.await.unwrap();
    let start = Instant::now();
    let r = post(&app(pool), &format!("{PAGE}/{id}/cancel")).await;
    assert!(
        start.elapsed() > Duration::from_millis(400),
        "it never waited"
    );
    claim.await.unwrap().unwrap();
    assert!(r.location.contains("_notice=job_started"), "{}", r.location);
    assert_eq!(count(pool, "rustango_jobs", "").await, 1);
}

/// A retry holding its dead row does not hold up another job's burial: the
/// retry waits inside its transaction while a worker buries a job.
async fn a_retry_does_not_block_a_bury(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return; // One writer: everything waits on everything.
    }
    let d = dead(
        pool,
        DeadRow {
            job_id: 900,
            ..Default::default()
        },
    )
    .await;
    issued_up_to(pool, 1_000).await;
    let q = queue(pool);
    q.register_with(|_: Flaky, _| async move { Err(JobError::Fatal("no".into())) })
        .await;
    q.enqueue(&Flaky { n: 2 }, Dispatch::now()).await.unwrap();
    // An open insert of id 900 makes the retry wait after its row lock.
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let (blocked, holding) = tokio::sync::oneshot::channel::<()>();
    let sql = format!(
        "INSERT INTO rustango_jobs (id, name, payload, attempt, max_attempts, run_at, created_at) \
         VALUES (900, 'ajp:holder', {}, 0, 1, {}, {})",
        ph(pool, 1),
        ph(pool, 2),
        ph(pool, 3)
    );
    let holder = pool.clone();
    let hold = tokio::spawn(async move {
        rustango::sql::atomic(&holder, move |tx| {
            Box::pin(async move {
                let mut tx = tx.lock().await?;
                let now = SqlValue::DateTime(Utc::now());
                let binds = vec![SqlValue::Json(serde_json::json!({})), now.clone(), now];
                rustango::sql::raw_execute_tx(&sql, binds, &mut tx).await?;
                let _ = blocked.send(());
                let _ = tokio::time::timeout(Duration::from_secs(8), held).await;
                Err::<(), _>(rustango::sql::ExecError::AtomicAborted)
            })
        })
        .await
    });
    holding.await.unwrap();
    let app = app(pool);
    let retry = tokio::spawn(async move { post(&app, &format!("{PAGE}/{d}/retry")).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let start = Instant::now();
    q.start().await;
    while count(
        pool,
        "rustango_jobs_failed",
        &format!(" WHERE name = '{}'", Flaky::NAME),
    )
    .await
        == 0
    {
        assert!(start.elapsed() < Duration::from_secs(5), "bury waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!retry.is_finished(), "the retry did not wait");
    let _ = release.send(());
    let _ = hold.await.unwrap();
    let r = retry.await.unwrap();
    q.shutdown().await;
    assert!(r.location.contains("_notice=job_retried"), "{}", r.location);
}

/// PostgreSQL: an index a crashed concurrent build left invalid is built
/// again, on an empty table and on one with rows.
async fn an_invalid_index_is_built_again(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    for rows in [0, 3] {
        for n in 0..rows {
            dead(
                pool,
                DeadRow {
                    job_id: 300 + n,
                    ..Default::default()
                },
            )
            .await;
        }
        exec(
            pool,
            "UPDATE pg_index SET indisvalid = false \
             WHERE indexrelid = to_regclass('rustango_jobs_failed_job_idx')",
            vec![],
        )
        .await;
        assert!(!index_valid(pool, "rustango_jobs_failed_job_idx").await);
        PgJobQueue::ensure_table(pool).await.unwrap();
        assert!(
            index_valid(pool, "rustango_jobs_failed_job_idx").await,
            "still invalid with {rows} rows"
        );
    }
}

/// PostgreSQL: a boot starting while another builds an index returns only
/// once the index is there and valid.
async fn two_boots_build_an_index_once(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    exec(
        pool,
        "INSERT INTO rustango_jobs_failed (job_id, name, payload, attempts, error, failed_at) \
         SELECT g, 'ajp:bulk', '{}', 1, 'x', NOW() FROM generate_series(1, 1000000) g",
        vec![],
    )
    .await;
    exec(pool, "DROP INDEX rustango_jobs_failed_job_idx", vec![]).await;
    let boot = || async {
        PgJobQueue::ensure_table(pool).await.unwrap();
        index_valid(pool, "rustango_jobs_failed_job_idx").await
    };
    let late = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        boot().await
    };
    let (a, b) = tokio::join!(boot(), late);
    assert!(
        a && b,
        "a boot returned before the index was valid: {a} {b}"
    );
    let n: Vec<(i64,)> = rustango::sql::raw_query_pool(
        "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'rustango_jobs_failed_job_idx'",
        vec![],
        pool,
    )
    .await
    .unwrap();
    assert_eq!(n, [(1,)]);
}

/// The index exists and PostgreSQL may use it.
async fn index_valid(pool: &Pool, name: &str) -> bool {
    let sql = format!("SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass('{name}')");
    let rows: Vec<(bool,)> = rustango::sql::raw_query_pool(&sql, vec![], pool)
        .await
        .unwrap();
    rows.first().is_some_and(|r| r.0)
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        lists_and_details_find_each_state,
        codenames_decide_what_a_user_sees,
        the_history_shows_what_ran,
        a_start_and_an_overdue_job_show,
        the_history_pages_lose_no_run,
        every_action_checks_its_codename_and_read_only,
        cancel_drops_only_a_waiting_job,
        delete_hits_the_right_row,
        retry_keeps_the_job_id_and_the_budget,
        retry_refusals_keep_the_dead_row,
        a_retried_id_is_not_handed_out_again,
        a_sealed_payload_stays_sealed,
        markup_in_a_job_is_escaped,
        keyset_paging_with_equal_times,
        a_filter_searches_a_window,
        no_job_tables_is_a_notice,
        two_retries_at_once_move_it_once,
        a_row_needing_a_missing_column_waits_for_migrate,
        a_purge_under_a_stranded_retry_says_gone,
        a_purge_behind_a_retry_does_not_deadlock,
        retry_racing_a_purge_ends_one_way,
        cancel_racing_a_claim_has_one_winner,
        a_cancel_behind_a_claim_loses,
        each_retry_gives_the_original_runs,
        a_retried_job_still_obeys_its_limit,
        a_retry_does_not_block_a_bury,
        a_delete_without_an_enqueue_time_takes_one_row,
        a_clashing_id_is_not_called_a_unique_key,
        a_job_without_a_limit_shows_none,
        an_invalid_index_is_built_again,
        two_boots_build_an_index_once,
    ],
}

// ------------------------------------------------------------------ tenants

#[cfg(feature = "tenancy")]
mod tenants {
    use super::*;
    use rustango::tenancy::{admin::TenantAdminBuilder, HeaderResolver, TenantDb};
    use rustango::testkit::two_tenants::{Side, TwoTenants};
    use std::sync::Arc;

    fn router<DB: TenantDb>(tt: &TwoTenants<DB>) -> Router {
        TenantAdminBuilder::new(
            Arc::clone(tt.pools()),
            tt.registry_url(),
            HeaderResolver::default(),
        )
        .without_auth("test: the tenant admin without a login")
        .build()
    }

    async fn call<DB: TenantDb>(
        app: &Router,
        tt: &TwoTenants<DB>,
        side: Side,
        method: &str,
        uri: &str,
    ) -> Reply {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-org", tt.slug(side))
            .header(header::ACCEPT, "text/html")
            .header(header::COOKIE, "rustango_csrf=t")
            .header("x-csrf-token", "t")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let location = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
            location,
        }
    }

    /// The tenant's pool; its job tables built by the owner, as migrations do.
    async fn tenant_pool<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> Pool {
        PgJobQueue::ensure_table(&ddl(tt, side).await)
            .await
            .expect("job tables");
        let pool = tt.pool(side).await.expect("tenant pool");
        exec(&pool, "DELETE FROM rustango_jobs_failed", vec![]).await;
        pool
    }

    async fn ddl<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> Pool {
        tt.pools().ddl_pool(tt.org(side)).await.expect("ddl pool")
    }

    /// One router serves both tenants, each its own jobs and its own table
    /// shape; another tenant's job is a 404 for every action. In schema
    /// mode a job in `public` never shows.
    async fn each_tenant_sees_only_its_jobs<DB: TenantDb>(tt: &TwoTenants<DB>) {
        let a = tenant_pool(tt, Side::A).await;
        let b = tenant_pool(tt, Side::B).await;
        let ja = dead(
            &a,
            DeadRow {
                job_id: 7,
                name: "ajp:only-a",
                created: Some(created(1)),
                ..Default::default()
            },
        )
        .await;
        let jb = dead(
            &b,
            DeadRow {
                job_id: 7,
                name: "ajp:only-b",
                created: Some(created(2)),
                ..Default::default()
            },
        )
        .await;
        // B's dead table is an older one: no `max_attempts`.
        exec(
            &ddl(tt, Side::B).await,
            "ALTER TABLE rustango_jobs_failed DROP COLUMN max_attempts",
            vec![],
        )
        .await;
        let registry = tt.registry();
        PgJobQueue::ensure_table(&registry)
            .await
            .expect("registry job tables");
        let jp = dead(
            &registry,
            DeadRow {
                job_id: 8,
                name: "ajp:in-public",
                created: Some(created(3)),
                ..Default::default()
            },
        )
        .await;

        let app = router(tt);
        for _ in 0..2 {
            let pa = call(&app, tt, Side::A, "GET", PAGE).await;
            assert_eq!(pa.status, StatusCode::OK, "{}", pa.body);
            assert!(
                pa.body.contains("ajp:only-a") && !pa.body.contains("ajp:only-b"),
                "{}",
                pa.body
            );
            assert!(
                !pa.body.contains("ajp:in-public"),
                "public's job on a tenant"
            );
            let pb = call(&app, tt, Side::B, "GET", &format!("{PAGE}/{jb}")).await;
            assert_eq!(pb.status, StatusCode::OK, "B's older shape: {}", pb.body);
            assert!(pb.body.contains("ajp:only-b"));
        }
        for (action, job) in [("retry", &ja), ("delete", &ja), ("cancel", &ja)] {
            let r = call(&app, tt, Side::B, "POST", &format!("{PAGE}/{job}/{action}")).await;
            assert_eq!(
                r.status,
                StatusCode::NOT_FOUND,
                "{action} reached A's job from B"
            );
        }
        assert_eq!(
            call(&app, tt, Side::A, "GET", &format!("{PAGE}/{jp}"))
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(count(&a, "rustango_jobs_failed", "").await, 1);
        rustango::testkit::matrix::drop_table(&registry, "rustango_jobs_failed").await;
        rustango::testkit::matrix::drop_table(&registry, "rustango_jobs").await;
    }

    /// A tenant retry moves the job inside that tenant only.
    async fn a_tenant_retry_stays_in_its_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
        let a = tenant_pool(tt, Side::A).await;
        let b = tenant_pool(tt, Side::B).await;
        exec(&a, "DELETE FROM rustango_jobs", vec![]).await;
        exec(&b, "DELETE FROM rustango_jobs", vec![]).await;
        let id = queue(&a)
            .enqueue(&Mail { to: "a".into() }, Dispatch::now())
            .await
            .unwrap()
            .id()
            .as_str()
            .to_owned();
        let sql = "INSERT INTO rustango_jobs_failed (job_id, name, payload, attempts, error, created_at, failed_at) \
                   SELECT id, name, payload, attempt, 'x', created_at, run_at FROM rustango_jobs";
        exec(&a, sql, vec![]).await;
        exec(&a, "DELETE FROM rustango_jobs", vec![]).await;
        let app = router(tt);
        let r = call(&app, tt, Side::A, "POST", &format!("{PAGE}/{id}/retry")).await;
        assert!(
            r.location.contains("_notice=job_retried"),
            "{} {}",
            r.status,
            r.location
        );
        assert_eq!(count(&a, "rustango_jobs", "").await, 1);
        assert_eq!(
            count(&b, "rustango_jobs", "").await,
            0,
            "the retry landed in B"
        );
    }

    rustango::two_tenants_test! {
        scenarios: [
            each_tenant_sees_only_its_jobs,
            a_tenant_retry_stays_in_its_tenant,
        ],
    }
}
