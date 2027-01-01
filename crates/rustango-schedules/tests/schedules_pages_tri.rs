//! The schedule pages on an app's one database, as signed-in staff: each
//! codename against each route, what the pages never show, and the audit log.

#![cfg(all(
    feature = "admin-staff",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::{Extension, Router};
use chrono::Utc;
use common::{clocks_of, epoch, jobs, row, run_sql, until, Ping, CLOCK};
use rustango::admin::access::ConsoleAccess;
use rustango::admin::staff::{AdminRole, AdminRolePermission, AdminUserRole};
use rustango::admin::{AdminUser, Builder};
use rustango::auth::signed_cookie::SessionSecret;
use rustango::jobs::{
    DatabaseJobQueue, HistoryMode, Job, JobError, JobQueue as _, JobRegistry as _, RunHistory,
};
use rustango::orm::audit::{self, AuditEntry, AuditFilter};
use rustango::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::tri_dialect_test;
use rustango_schedules::{ClockRow, Draft, Home, Schedule, ScheduleRow, ScheduleRun, Schedules};
use serde::{Deserialize, Serialize};
use tower::ServiceExt as _;

/// In a stored payload and a job's error; no page shows it without the right.
const MARKER: &str = "marker-7f3a";
const PASSWORD: &str = "schedule-pages-pw-1";

/// Dies with its secret in the error.
#[derive(Serialize, Deserialize)]
struct Doomed {
    secret: String,
}

impl Job for Doomed {
    const NAME: &'static str = "sched_test:doomed";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal(format!("refused {}", self.secret)))
    }
}

async fn setup(pool: &Pool) {
    rustango::testkit::migrate_framework(pool).await.unwrap();
    // `migrate` makes it in an app; without it the login refuses, as it
    // must when the second factor cannot be read.
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .unwrap();
    for table in ["rustango_jobs", "rustango_jobs_failed", "rustango_job_runs"] {
        drop_table(pool, table).await;
    }
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    fresh_table::<ScheduleRow>(pool).await;
    fresh_table::<ClockRow>(pool).await;
    fresh_table::<ScheduleRun>(pool).await;
    // Ids start again with each fresh table, so old entries would match.
    run_sql(
        pool,
        "DELETE FROM rustango_audit_log WHERE entity_table = 'sched_schedule'",
    )
    .await;
}

/// The same for every test: the pages read what the process installed last.
fn schedules() -> Schedules {
    Schedules::new().task::<Ping>().task::<Doomed>().seed(
        "nightly",
        Schedule::cron("0 3 * * *").zone("Europe/Berlin"),
        &Doomed {
            secret: MARKER.into(),
        },
    )
}

async fn queue(pool: &Pool) -> Arc<DatabaseJobQueue> {
    let queue =
        DatabaseJobQueue::with_workers(pool.clone(), 2).poll_interval(Duration::from_millis(25));
    queue.register::<Ping>().await;
    queue.register::<Doomed>().await;
    schedules().install(&queue).await.unwrap();
    Arc::new(queue)
}

fn builder(pool: &Pool) -> Builder {
    Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .console_access(ConsoleAccess::AccessAdmin)
}

/// The admin with its queue, as `Cli` hands it to handlers.
async fn app(pool: &Pool) -> Router {
    let queue = queue(pool).await;
    builder(pool).build().layer(Extension(queue))
}

struct Reply {
    status: StatusCode,
    location: String,
    cookie: Option<String>,
    body: String,
}

async fn send(app: &Router, method: &str, uri: &str, form: &str, cookie: &str) -> Reply {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
        .header("x-csrf-token", "t")
        .header(header::ACCEPT, "text/html")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let text = |name| {
        let all = res.headers().get_all(name).iter();
        all.filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let cookie = text(header::SET_COOKIE)
        .into_iter()
        .find(|v| v.starts_with("rustango_admin_session=") && !v.contains("Max-Age=0"))
        .map(|v| v.split(';').next().unwrap().to_owned());
    let location = text(header::LOCATION).pop().unwrap_or_default();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 22).await.unwrap();
    Reply {
        status,
        location,
        cookie,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// A fresh user's session: staff with these codenames of the table, or a
/// superuser for `None`. Also gives the name the audit log knows them by.
async fn login(app: &Router, pool: &Pool, codenames: Option<&[&str]>) -> (String, String) {
    let nanos = Utc::now().timestamp_nanos_opt().unwrap();
    let name = format!("sched{nanos}");
    let mut user =
        AdminUser::new_with_password(name.clone(), PASSWORD, codenames.is_none()).unwrap();
    user.insert(pool).await.unwrap();
    if let Some(codenames) = codenames {
        let mut role = AdminRole::new(format!("role{nanos}"), "");
        role.insert(pool).await.unwrap();
        let role = *role.id.get().unwrap();
        let own = codenames.iter().map(|c| match c.split_once('.') {
            Some(_) => (*c).to_owned(),
            None => format!("sched_schedule.{c}"),
        });
        for codename in own.chain(["auth.access_admin".to_owned()]) {
            let mut grant = AdminRolePermission::new(role, codename);
            grant.insert(pool).await.unwrap();
        }
        let mut member = AdminUserRole::new(*user.id.get().unwrap(), role);
        member.insert(pool).await.unwrap();
    }
    let form = format!("_csrf=t&username={name}&password={PASSWORD}");
    let r = send(app, "POST", "/login", &form, "").await;
    let cookie = r
        .cookie
        .unwrap_or_else(|| panic!("no session: {} {}", r.status, r.body));
    (cookie, format!("user:{}", user.id.get().unwrap()))
}

async fn id_of(pool: &Pool, key: &str) -> i64 {
    *row(pool, key).await.id.get().unwrap()
}

async fn entries(pool: &Pool) -> Vec<AuditEntry> {
    let filter = AuditFilter::default().with_entity_table(Some("sched_schedule".to_owned()));
    audit::list(pool, &filter, 100, 0).await.unwrap()
}

const DAILY: &str = "preset=daily&at=04%3A30&zone=UTC&enabled=on";

/// Every route against every codename: 403 without it, and never a write.
async fn each_codename_opens_its_routes(pool: &Pool) {
    let app = app(pool).await;
    let id = id_of(pool, "nightly").await;
    let ping = "task=sched_test%3Aping&payload=%7B%22n%22%3A1%7D";
    let (ok, no, see) = (StatusCode::OK, StatusCode::FORBIDDEN, StatusCode::SEE_OTHER);
    let new = format!("key=made&{DAILY}&{ping}");
    let time = format!("name=N&{DAILY}");
    let one = |s: &str| format!("/sched_schedule/{id}{s}");
    let list = "/sched_schedule".to_owned();
    let add = "/sched_schedule/new".to_owned();
    // (codenames, [(method, route, form, answer)])
    type Case<'a> = (&'a str, String, &'a str, StatusCode);
    let view: &[Case<'_>] = &[
        ("GET", list.clone(), "", ok),
        ("GET", one(""), "", ok),
        ("GET", add.clone(), "", no),
        ("POST", add.clone(), &new, no),
        ("GET", one("/edit"), "", no),
        ("POST", one("/edit"), &time, no),
        ("POST", one("/edit"), ping, no),
        ("POST", one("/disable"), "", no),
        ("POST", one("/enable"), "", no),
        ("POST", one("/run"), "seen=0", no),
        ("POST", one("/reset"), "", no),
        ("POST", one("/delete"), "", no),
    ];
    let cases: [(&[&str], &[Case<'_>]); 9] = [
        (&["view"], view),
        (&["view", "view_payload"], view),
        (
            &["run", "change", "add", "edit_task", "delete"],
            &[
                ("GET", list.clone(), "", no),
                ("GET", one(""), "", no),
                ("GET", add.clone(), "", no),
                ("POST", one("/run"), "seen=0", no),
                ("POST", one("/edit"), &time, no),
            ],
        ),
        (
            &["view", "change"],
            &[
                ("GET", one("/edit"), "", ok),
                ("POST", one("/edit"), ping, no),
                ("POST", one("/reset"), "", no),
                ("POST", one("/run"), "seen=0", no),
                ("POST", one("/delete"), "", no),
                ("POST", one("/edit"), &time, see),
                ("POST", one("/disable"), "", see),
                ("POST", one("/enable"), "", see),
            ],
        ),
        (
            &["view", "edit_task"],
            &[
                ("GET", one("/edit"), "", ok),
                ("GET", add.clone(), "", no),
                ("POST", one("/edit"), &time, no),
                ("POST", one("/disable"), "", no),
                ("POST", one("/reset"), "", no),
                ("POST", one("/edit"), ping, see),
            ],
        ),
        (
            &["view", "change", "edit_task"],
            &[("POST", one("/reset"), "", see)],
        ),
        (
            &["view", "add"],
            &[
                ("GET", add.clone(), "", no),
                ("POST", add.clone(), &new, no),
            ],
        ),
        (
            &["view", "add", "edit_task"],
            &[
                ("GET", add.clone(), "", ok),
                ("POST", add.clone(), &new, see),
            ],
        ),
        (
            &["view", "run"],
            &[
                ("POST", one("/disable"), "", no),
                ("POST", one("/run"), "seen=0", see),
            ],
        ),
    ];
    for (codenames, routes) in cases {
        let (cookie, _) = login(&app, pool, Some(codenames)).await;
        for (method, uri, form, want) in routes {
            let before = entries(pool).await.len();
            let r = send(&app, method, uri, form, &cookie).await;
            let what = format!("{codenames:?}: {method} {uri} {form}");
            assert_eq!(r.status, *want, "{what}: {}", r.body);
            let wrote = entries(pool).await.len() - before;
            assert_eq!(wrote, usize::from(*want == see), "{what}: audit rows");
        }
    }
    // The last one of the code's own cannot go; one made by hand can.
    let (cookie, _) = login(&app, pool, Some(&["view", "delete"])).await;
    let page = send(&app, "GET", "/sched_schedule", "", &cookie).await.body;
    assert!(page.contains(">Schedules</h3>"), "the menu heading: {page}");
    let r = send(&app, "POST", &one("/delete"), "", &cookie).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body.contains("switch it off"), "{}", r.body);
    let made = id_of(pool, "made").await;
    let uri = format!("/sched_schedule/{made}/delete");
    let r = send(&app, "POST", &uri, "", &cookie).await;
    assert_eq!(r.status, see, "{}", r.body);

    // Signed out: the login page, whatever the route.
    for (method, uri, form, _) in view {
        let r = send(&app, method, uri, form, "").await;
        assert!(!r.body.contains("nightly"), "{method} {uri}: {}", r.body);
        assert!(
            r.location.contains("/login"),
            "{method} {uri}: {}",
            r.status
        );
    }
}

/// The generic pages stay shut for a superuser's hand-made posts.
async fn the_generic_pages_are_closed(pool: &Pool) {
    let app = app(pool).await;
    let id = id_of(pool, "nightly").await;
    let (root, _) = login(&app, pool, None).await;
    let before = row(pool, "nightly").await;
    for (uri, form) in [
        (
            "/sched_schedule".to_owned(),
            "key=x&name=x&task=x".to_owned(),
        ),
        (format!("/sched_schedule/{id}"), "name=taken".to_owned()),
        (
            "/sched_schedule/__action".to_owned(),
            format!("action=delete_selected&_selected={id}"),
        ),
        ("/sched_clock".to_owned(), "id=2&epoch=9".to_owned()),
        ("/sched_clock/1/delete".to_owned(), String::new()),
    ] {
        let r = send(&app, "POST", &uri, &form, &root).await;
        assert!(r.status.is_client_error(), "{uri}: {}", r.status);
    }
    assert_eq!(row(pool, "nightly").await.name, before.name);
    let all = ScheduleRow::objects().fetch(pool).await.unwrap();
    assert_eq!(all.len(), 1);
    let r = send(&app, "GET", "/sched_clock", "", &root).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// The payload and a job's error, which quotes it: on no page and in no log
/// without `view_payload`.
async fn a_payload_shows_only_with_its_right(pool: &Pool) {
    let queue = queue(pool).await;
    let app = builder(pool).build().layer(Extension(queue.clone()));
    let id = id_of(pool, "nightly").await;
    let all = ["view", "change", "edit_task", "run", "add", "delete"];
    let mut blind = all.to_vec();
    blind.extend(["rustango_audit_log.view_feed"]);
    let mut seeing = blind.clone();
    seeing.extend(["view_payload", "rustango_jobs.view"]);
    // Why a job failed is the Jobs page's to show.
    let mut half = blind.clone();
    half.push("view_payload");
    let (half, _) = login(&app, pool, Some(&half)).await;
    let (blind, who) = login(&app, pool, Some(&blind)).await;
    let (seeing, _) = login(&app, pool, Some(&seeing)).await;

    queue.start().await;
    let uri = format!("/sched_schedule/{id}");
    let r = send(&app, "POST", &format!("{uri}/run"), "seen=0", &blind).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    until("the job is dead", || async {
        send(&app, "GET", &uri, "", &blind)
            .await
            .body
            .contains("failed for good")
    })
    .await;
    queue.shutdown().await;

    // A payload the task no longer reads: serde's reason quotes the value.
    let mistyped = format!(r#"{{"n":"{MARKER}"}}"#);
    let draft = Draft::new("typed", Ping::NAME, r#"{"n":1}"#, Schedule::every(HOUR));
    let home = Home::from(queue.clone());
    schedules().create(&home, draft, Utc::now()).await.unwrap();
    ScheduleRow::objects()
        .filter("key", "typed")
        .update()
        .set("payload", mistyped)
        .execute(pool)
        .await
        .unwrap();
    let typed = format!("/sched_schedule/{}", id_of(pool, "typed").await);
    let save = format!("name=T&{DAILY}&task=sched_test%3Aping&payload=");
    let preview = format!("{save}&_preview=1");
    for (method, uri, form) in [
        ("GET", "/sched_schedule".to_owned(), ""),
        ("GET", uri.clone(), ""),
        ("GET", format!("{uri}/edit"), ""),
        ("GET", typed.clone(), ""),
        ("GET", format!("{typed}/edit"), ""),
        ("POST", format!("{typed}/run"), "seen=0"),
        ("POST", format!("{typed}/edit"), &save),
        ("POST", format!("{typed}/edit"), &preview),
        ("GET", "/__audit".to_owned(), ""),
        ("GET", "/".to_owned(), ""),
    ] {
        let r = send(&app, method, &uri, form, &blind).await;
        assert_ne!(r.status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert!(!r.body.contains(MARKER), "{method} {uri}: {}", r.body);
    }
    let r = send(&app, "POST", &format!("{typed}/run"), "seen=0", &blind).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("view_payload"), "{}", r.body);

    let page = send(&app, "GET", &uri, "", &seeing).await.body;
    assert_eq!(page.matches(MARKER).count(), 2, "payload and error: {page}");
    let page = send(&app, "GET", &uri, "", &half).await.body;
    assert_eq!(page.matches(MARKER).count(), 1, "the payload only: {page}");
    assert!(page.contains("run now"), "its history: {page}");
    assert!(page.contains(&who), "who did it: {page}");
    let log = entries(pool).await;
    assert!(!log.is_empty());
    for e in log {
        assert!(!e.changes.to_string().contains(MARKER), "{e:?}");
    }
}

const HOUR: Duration = Duration::from_secs(3600);

/// One audit row per action, by the person who did it; a refused one has none.
async fn each_action_writes_one_audit_row(pool: &Pool) {
    let app = app(pool).await;
    let id = id_of(pool, "nightly").await;
    let (root, who) = login(&app, pool, None).await;
    assert!(entries(pool).await.is_empty(), "a seed is nobody's action");
    let ping = "task=sched_test%3Aping&payload=%7B%22n%22%3A1%7D";
    let new = format!("key=made&{DAILY}&{ping}");
    let edit = format!("name=Renamed&{DAILY}&{ping}");
    let one = |s: &str| format!("/sched_schedule/{id}/{s}");
    let steps: [(String, &str, &str, &str); 6] = [
        ("/sched_schedule/new".into(), &new, "create", "\"made\""),
        (one("edit"), &edit, "update", "Renamed"),
        (one("disable"), "", "update", "enabled"),
        (one("enable"), "", "update", "enabled"),
        (one("reset"), "", "action", "reset_to_code"),
        (one("run"), "seen=0", "action", "run_now"),
    ];
    for (n, (uri, form, op, says)) in steps.iter().enumerate() {
        let r = send(&app, "POST", uri, form, &root).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{uri}: {}", r.body);
        let log = entries(pool).await;
        assert_eq!(log.len(), n + 1, "{uri}");
        assert_eq!(log[0].operation, *op, "{uri}");
        assert!(log[0].changes.to_string().contains(says), "{:?}", log[0]);
        assert_eq!(log[0].source, who, "{uri}");
    }
    let made = id_of(pool, "made").await;
    let uri = format!("/sched_schedule/{made}/delete");
    let r = send(&app, "POST", &uri, "", &root).await;
    assert_eq!(r.location, "/sched_schedule?_notice=deleted");
    let log = entries(pool).await;
    assert_eq!(log[0].operation, "delete");
    assert_eq!(log[0].entity_pk, made.to_string());
    let count = log.len();

    let bad = format!("key=made&{ping}&preset=cron&cron=nope&zone=UTC");
    for (uri, form) in [
        ("/sched_schedule/new".to_owned(), &*bad),
        (one("run"), "seen=0"),
        (one("delete"), ""),
        // Already on: nothing to do.
        (one("enable"), ""),
    ] {
        send(&app, "POST", &uri, form, &root).await;
        assert_eq!(entries(pool).await.len(), count, "{uri}");
    }
}

/// Two clicks on one page start one job, also at the same moment.
async fn run_now_twice_starts_one_job(pool: &Pool) {
    let app = app(pool).await;
    let uri = format!("/sched_schedule/{}", id_of(pool, "nightly").await);
    let (cookie, _) = login(&app, pool, Some(&["view", "run"])).await;
    let page = send(&app, "GET", &uri, "", &cookie).await.body;
    assert!(page.contains(r#"name="seen" value="0""#), "{page}");
    let run = format!("{uri}/run");
    let (a, b) = tokio::join!(
        send(&app, "POST", &run, "seen=0", &cookie),
        send(&app, "POST", &run, "seen=0", &cookie),
    );
    let mut got = [a.status, b.status];
    got.sort();
    assert_eq!(got, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);
    assert_eq!(jobs(pool, Doomed::NAME).await, 1);
    let r = send(&app, "POST", &run, "seen=0", &cookie).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(r.body.contains("started since you looked"), "{}", r.body);
    assert!(r.body.contains(r#"name="seen" value="1""#), "{}", r.body);
    let r = send(&app, "POST", &run, "seen=1", &cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(jobs(pool, Doomed::NAME).await, 2);
    let r = send(&app, "POST", &run, "", &cookie).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

/// The last job links to the Jobs page only for a user who may see jobs.
async fn the_last_job_links_with_its_right(pool: &Pool) {
    let app = app(pool).await;
    let uri = format!("/sched_schedule/{}", id_of(pool, "nightly").await);
    let (runner, _) = login(&app, pool, Some(&["view", "run"])).await;
    let r = send(&app, "POST", &format!("{uri}/run"), "seen=0", &runner).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let job = row(pool, "nightly").await.last_job_id.expect("a last job");
    let link = format!(r#"href="/__jobs/{job}""#);
    let page = send(&app, "GET", &uri, "", &runner).await.body;
    assert!(page.contains(&job) && !page.contains(&link), "{page}");
    let (viewer, _) = login(&app, pool, Some(&["view", "rustango_jobs.view"])).await;
    let page = send(&app, "GET", &uri, "", &viewer).await.body;
    assert!(page.contains(&link), "{page}");
}

/// The last runs with the times of their jobs; without a job history the page
/// says how to turn it on. A job's error needs the Jobs page's right.
async fn the_last_runs_show_their_times(pool: &Pool) {
    let build = |on: bool| async move {
        let queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
            .poll_interval(Duration::from_millis(25));
        let queue = if on {
            queue.run_history(RunHistory::new())
        } else {
            queue
        };
        queue.register::<Ping>().await;
        queue.register::<Doomed>().await;
        schedules().install(&queue).await.unwrap();
        Arc::new(queue)
    };
    let uri = format!("/sched_schedule/{}", {
        build(false).await;
        id_of(pool, "nightly").await
    });
    for on in [false, true] {
        let queue = build(on).await;
        let app = builder(pool).build().layer(Extension(queue.clone()));
        let (root, _) = login(&app, pool, None).await;
        let (viewer, _) = login(&app, pool, Some(&["view"])).await;
        let page = send(&app, "GET", &uri, "", &viewer).await.body;
        assert_eq!(page.contains("None yet."), !on, "{page}");
        let seen = format!("seen={}", u8::from(on));
        let r = send(&app, "POST", &format!("{uri}/run"), &seen, &root).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        queue.start().await;
        until("no job is left", || async {
            jobs(pool, Doomed::NAME).await == 0
        })
        .await;
        queue.shutdown().await;
        run_sql(pool, "DELETE FROM rustango_jobs_failed").await;
        let page = send(&app, "GET", &uri, "", &viewer).await.body;
        assert!(page.contains("by hand"), "{page}");
        assert!(page.contains("run_history("), "{page}");
        // The first run's job left no trace, the second its history.
        assert_eq!(results(&page).contains(&"Failed"), on, "{page}");
        assert_eq!(results(&page).last(), Some(&"Not recorded"), "{page}");
        assert!(!page.contains(MARKER), "{page}");
        let page = send(&app, "GET", &uri, "", &root).await.body;
        assert_eq!(page.contains("refused marker"), on, "{page}");
    }
}

/// The results of the last runs, newest first.
fn results(page: &str) -> Vec<&str> {
    let cells = page.split(r#"<td data-label="Result"><span class="badge "#);
    cells
        .skip(1)
        .filter_map(|c| c.split(['>', '<']).nth(1))
        .collect()
}

/// What the history no longer has, or has only of an earlier try, is never
/// told as how the job ended.
async fn an_old_try_is_not_the_end(pool: &Pool) {
    let history = RunHistory::new().mode(HistoryMode::FailuresOnly);
    let queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
        .poll_interval(Duration::from_millis(25))
        .run_history(history);
    queue.register::<Ping>().await;
    queue.register::<Doomed>().await;
    schedules().install(&queue).await.unwrap();
    let queue = Arc::new(queue);
    let app = builder(pool).build().layer(Extension(queue.clone()));
    let (root, _) = login(&app, pool, None).await;
    let uri = format!("/sched_schedule/{}", id_of(pool, "nightly").await);
    let run = |seen: u8| {
        let (app, uri, root) = (&app, format!("{uri}/run"), &root);
        async move {
            let r = send(app, "POST", &uri, &format!("seen={seen}"), root).await;
            assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        }
    };
    let page = || async { send(&app, "GET", &uri, "", &root).await.body };
    const TIMES: &str = r#"<td data-label="Started"></td>"#;

    run(0).await;
    queue.start().await;
    until("no job is left", || async {
        jobs(pool, Doomed::NAME).await == 0
    })
    .await;
    queue.shutdown().await;
    run_sql(pool, "DELETE FROM rustango_jobs_failed").await;
    let shown = page().await;
    assert_eq!(results(&shown), ["Failed"], "{shown}");
    assert!(shown.contains("refused marker") && !shown.contains(TIMES));

    // As if that try had been repeated, and the good one expired.
    run_sql(pool, "UPDATE rustango_job_runs SET outcome = 'retry'").await;
    let shown = page().await;
    assert_eq!(results(&shown), ["Ended, result not recorded"], "{shown}");
    assert!(
        !shown.contains("refused marker") && shown.contains(TIMES),
        "{shown}"
    );

    // The next job runs its second try after that first one.
    run(1).await;
    run_sql(
        pool,
        "UPDATE rustango_jobs SET attempt = 2, locked_by = 'w', locked_at = created_at \
         WHERE name = 'sched_test:doomed'",
    )
    .await;
    let of = "FROM rustango_jobs WHERE name = 'sched_test:doomed'";
    let sql = format!(
        "UPDATE rustango_job_runs SET job_id = (SELECT id {of}), \
         job_created_at = (SELECT created_at {of})"
    );
    run_sql(pool, &sql).await;
    let shown = page().await;
    assert_eq!(results(&shown), ["Running", "Not recorded"], "{shown}");
    assert!(!shown.contains("refused marker"), "{shown}");
    assert_eq!(shown.matches(TIMES).count(), 2, "{shown}");

    // A good run is not kept in this mode: gone, and not queued.
    run_sql(pool, "DELETE FROM rustango_jobs").await;
    run_sql(
        pool,
        "UPDATE sched_schedule SET task = 'sched_test:ping', payload = '{\"n\":1}'",
    )
    .await;
    let queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
        .poll_interval(Duration::from_millis(25))
        .run_history(history);
    queue.register::<Ping>().await;
    run(2).await;
    queue.start().await;
    until("the good job ran", || async {
        jobs(pool, Ping::NAME).await == 0
    })
    .await;
    queue.shutdown().await;
    assert_eq!(results(&page().await)[0], "Not recorded");
}

/// Presets write their time, a refused form keeps what was typed, a preview
/// saves nothing, and an edit leaves alone what its right does not cover.
async fn a_form_saves_what_it_shows(pool: &Pool) {
    let app = app(pool).await;
    let (root, _) = login(&app, pool, None).await;
    let ping = "task=sched_test%3Aping&payload=%7B%22n%22%3A1%7D";
    let new = |key: &str, rest: &str| format!("key={key}&enabled=on&zone=UTC&{ping}&{rest}");
    for (key, fields, cron, secs) in [
        ("e", "preset=every&every=90&unit=minutes", None, Some(5400)),
        ("d", "preset=daily&at=04%3A30", Some("30 4 * * *"), None),
        (
            "w",
            "preset=weekly&at=04%3A30&weekday=1",
            Some("30 4 * * 1"),
            None,
        ),
        (
            "m",
            "preset=monthly&at=04%3A30&monthday=9",
            Some("30 4 9 * *"),
            None,
        ),
        (
            "c",
            "preset=cron&cron=*%2F5+*+*+*+*",
            Some("*/5 * * * *"),
            None,
        ),
    ] {
        let r = send(
            &app,
            "POST",
            "/sched_schedule/new",
            &new(key, fields),
            &root,
        )
        .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{key}: {}", r.body);
        let made = row(pool, key).await;
        assert_eq!(made.cron.as_deref(), cron, "{key}");
        assert_eq!(made.every_secs, secs, "{key}");
        assert!(made.next_run_at.is_some(), "{key}");
        assert!(r.location.contains("_notice=created"), "{}", r.location);
        let page = send(&app, "GET", &r.location, "", &root).await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(page.body.matches("<dd>20").count(), 5, "{}", page.body);
    }

    // Enter presses the first button of the form.
    let blank = send(&app, "GET", "/sched_schedule/new", "", &root).await;
    let (_, form) = blank.body.split_once(r#"id="schedule-form">"#).unwrap();
    let (_, first) = form.split_once("<button").unwrap();
    let (first, _) = first.split_once('>').unwrap();
    assert!(first.contains(r#"name="_save""#), "{first}");

    let r = send(
        &app,
        "POST",
        "/sched_schedule/new",
        &new("bad", "name=%3Cb%3Ekept&preset=cron&cron=61+*+*+*+*"),
        &root,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("was not saved"), "{}", r.body);
    assert!(r.body.contains("61 * * * *"), "{}", r.body);
    assert!(!r.body.contains("<b>kept"), "escaped: {}", r.body);
    let r = send(
        &app,
        "POST",
        "/sched_schedule/new",
        &new("seen", "preset=daily&at=04%3A30&_preview=1"),
        &root,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("04:30 UTC"), "{}", r.body);
    let rows = ScheduleRow::objects().fetch(pool).await.unwrap();
    assert_eq!(rows.len(), 6, "five made and the seed");

    let id = id_of(pool, "nightly").await;
    let uri = format!("/sched_schedule/{id}/edit");
    let before = row(pool, "nightly").await;
    let (cookie, _) = login(&app, pool, Some(&["view", "change"])).await;
    let form = "name=Later&preset=daily&at=05%3A00&zone=Europe%2FBerlin";
    let r = send(&app, "POST", &uri, form, &cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let after = row(pool, "nightly").await;
    assert_eq!(after.name, "Later");
    assert!(!after.enabled, "its box was empty");
    assert_eq!(after.next_run_at, None);
    assert_eq!(after.payload, before.payload);
    assert_eq!(after.task, before.task);
    assert!(after.edited);

    // An empty payload from someone who cannot see it keeps the stored one.
    let (cookie, _) = login(&app, pool, Some(&["view", "edit_task"])).await;
    let form = "task=sched_test%3Adoomed&payload=";
    let r = send(&app, "POST", &uri, form, &cookie).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let kept = row(pool, "nightly").await;
    assert_eq!(kept.payload, before.payload);
    assert_eq!((kept.name, kept.cron), (after.name, after.cron));

    let r = send(&app, "GET", "/sched_schedule/999999", "", &root).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = send(&app, "GET", "/sched_schedule/words", "", &root).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// The list names each state, and warns when runs are late.
async fn the_list_names_each_state(pool: &Pool) {
    let queue = queue(pool).await;
    let app = builder(pool).build().layer(Extension(queue.clone()));
    let home = Home::from(queue);
    let (root, _) = login(&app, pool, None).await;
    let s = schedules();
    for key in ["late", "soon", "off", "gone"] {
        let draft = Draft::new(key, Ping::NAME, r#"{"n":1}"#, Schedule::every(HOUR));
        s.create(&home, draft, Utc::now()).await.unwrap();
    }
    let off = id_of(pool, "off").await;
    s.set_enabled(&home, off, false, Utc::now()).await.unwrap();
    let page = send(&app, "GET", "/sched_schedule", "", &root).await.body;
    assert!(!page.contains("is late"), "{page}");
    // A clock handles what is due at once, so late means none ran.
    for (key, minutes) in [("late", 6), ("soon", 4)] {
        ScheduleRow::objects()
            .filter("key", key)
            .update()
            .set(
                "next_run_at",
                Utc::now() - chrono::Duration::minutes(minutes),
            )
            .execute(pool)
            .await
            .unwrap();
    }
    ScheduleRow::objects()
        .filter("key", "gone")
        .update()
        .set("task", "no:such")
        .execute(pool)
        .await
        .unwrap();
    let page = send(&app, "GET", "/sched_schedule", "", &root).await.body;
    assert!(page.contains("1 schedule is late."), "{page}");
    let state = |key: &str| {
        let cell = page.split(&format!(">{key}</a>")).nth(1).unwrap();
        let badge = cell.split("class=\"badge ").nth(1).unwrap();
        let text = badge.split('>').nth(1).unwrap();
        text.split('<').next().unwrap().to_owned()
    };
    let got = ["late", "soon", "off", "gone", "nightly"].map(state);
    assert_eq!(got, ["Late", "On", "Off", "Task missing", "On"]);
    // The seed's own zone, with UTC beside it.
    assert!(page.contains("03:00 CE"), "{page}");
}

/// Opening the page queues a clock whose job was lost.
async fn opening_the_page_repairs_the_clock(pool: &Pool) {
    let app = app(pool).await;
    let (cookie, _) = login(&app, pool, Some(&["view"])).await;
    for uri in [
        "/sched_schedule".to_owned(),
        format!("/sched_schedule/{}", id_of(pool, "nightly").await),
    ] {
        run_sql(pool, "DELETE FROM rustango_jobs").await;
        assert_eq!(clocks_of(pool, epoch(pool).await).await, 0);
        let r = send(&app, "GET", &uri, "", &cookie).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(clocks_of(pool, epoch(pool).await).await, 1, "{uri}");
        send(&app, "GET", &uri, "", &cookie).await;
        assert_eq!(jobs(pool, CLOCK).await, 1, "{uri}");
    }
}

/// A read-only admin shows everything and changes nothing, for a superuser too.
async fn a_read_only_admin_writes_nothing(pool: &Pool) {
    let queue = queue(pool).await;
    let app = builder(pool)
        .read_only(["sched_schedule"])
        .build()
        .layer(Extension(queue));
    let (root, _) = login(&app, pool, None).await;
    let uri = format!("/sched_schedule/{}", id_of(pool, "nightly").await);
    let page = send(&app, "GET", &uri, "", &root).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("Run now"), "{}", page.body);
    assert!(!page.body.contains("Switch off"), "{}", page.body);
    for (path, form) in [
        ("/run", "seen=0"),
        ("/disable", ""),
        ("/edit", "name=x"),
        ("/reset", ""),
        ("/delete", ""),
    ] {
        let r = send(&app, "POST", &format!("{uri}{path}"), form, &root).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: {}", r.body);
    }
    let r = send(&app, "POST", "/sched_schedule/new", "key=x", &root).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(entries(pool).await.is_empty());
    assert_eq!(jobs(pool, Doomed::NAME).await, 0);
}

/// A queue in a wrapper of the app: one whose type this crate cannot name.
struct Wrapped(#[allow(dead_code)] Arc<DatabaseJobQueue>);

/// The pages and their buttons work however the app hands out its queue, and a
/// job started there goes to the queue's own name.
async fn the_pages_work_with_a_wrapped_queue(pool: &Pool) {
    for (wrapped, name) in [
        (false, None),
        (true, None),
        (false, Some("reports")),
        (true, Some("reports")),
    ] {
        setup(pool).await;
        let mut queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
            .poll_interval(Duration::from_millis(25));
        if let Some(name) = name {
            queue = queue.queue_name(name);
        }
        queue.register::<Ping>().await;
        queue.register::<Doomed>().await;
        schedules().install(&queue).await.unwrap();
        // The look for the name left nothing behind.
        assert_eq!(jobs(pool, CLOCK).await, 1);
        let queue = Arc::new(queue);
        let app = builder(pool).build();
        let app = if wrapped {
            app.layer(Extension(Arc::new(Wrapped(Arc::clone(&queue)))))
        } else {
            app.layer(Extension(Arc::clone(&queue)))
        };
        let (root, _) = login(&app, pool, None).await;
        let r = send(&app, "GET", "/sched_schedule", "", &root).await;
        assert_eq!(r.status, StatusCode::OK, "{wrapped} {name:?}: {}", r.body);
        let uri = format!("/sched_schedule/{}/run", id_of(pool, "nightly").await);
        let r = send(&app, "POST", &uri, "seen=0", &root).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        assert_eq!(jobs(pool, Doomed::NAME).await, 1);
        // Only workers of the same name take it.
        queue.start().await;
        until("the job ran", || async {
            jobs(pool, Doomed::NAME).await == 0
        })
        .await;
        queue.shutdown().await;
    }
}

/// "Run now" for a job nobody handles: the app's own queue refuses it, behind a
/// wrapper it is stored and waits.
async fn run_now_needs_a_handler(pool: &Pool) {
    for wrapped in [false, true] {
        setup(pool).await;
        let queue = DatabaseJobQueue::new(pool.clone());
        schedules().install(&queue).await.unwrap();
        let queue = Arc::new(queue);
        let app = builder(pool).build();
        let app = if wrapped {
            app.layer(Extension(Arc::new(Wrapped(queue))))
        } else {
            app.layer(Extension(queue))
        };
        let (root, _) = login(&app, pool, None).await;
        let uri = format!("/sched_schedule/{}/run", id_of(pool, "nightly").await);
        let r = send(&app, "POST", &uri, "seen=0", &root).await;
        if wrapped {
            assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        } else {
            assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
            assert!(r.body.contains("has no handler"), "{}", r.body);
        }
        let stored = jobs(pool, Doomed::NAME).await;
        assert_eq!(stored, i64::from(wrapped));
    }
}

/// The admin reaches the queue's database by another address, and a queue
/// without schedules never hides or replaces those of the admin's database.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_admin_may_use_another_address() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let open = |file: &str| {
        let url = format!("sqlite://{}/{file}?mode=rwc", dir.path().display());
        async move { Pool::connect(&url).await.unwrap() }
    };
    let (pool, other) = (open("app.db").await, open("sub/../app.db").await);
    assert_ne!(pool.scope_key(), other.scope_key());
    setup(&pool).await;
    let queue = queue(&pool).await;
    let app = builder(&other).build().layer(Extension(queue));
    let (root, _) = login(&app, &other, None).await;
    let r = send(&app, "GET", "/sched_schedule", "", &root).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("nightly"), "{}", r.body);

    let empty = Arc::new(DatabaseJobQueue::new(open("empty.db").await));
    for (admin, status) in [
        (&pool, StatusCode::OK),
        (&other, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let app = builder(admin).build().layer(Extension(Arc::clone(&empty)));
        let r = send(&app, "GET", "/sched_schedule", "", &root).await;
        assert_eq!(r.status, status, "{}", r.body);
    }
}

/// A server with a queue, but where nobody called `install`, says so. Its
/// process must be its own, as nextest makes it.
async fn without_schedules_the_page_says_so(pool: &Pool) {
    let queue = Arc::new(DatabaseJobQueue::new(pool.clone()));
    let app = builder(pool).build().layer(Extension(queue));
    let (root, _) = login(&app, pool, None).await;
    let r = send(&app, "GET", "/sched_schedule", "", &root).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body.contains("runs no schedules"), "{}", r.body);
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        each_codename_opens_its_routes,
        the_generic_pages_are_closed,
        a_payload_shows_only_with_its_right,
        each_action_writes_one_audit_row,
        run_now_twice_starts_one_job,
        the_last_job_links_with_its_right,
        the_last_runs_show_their_times,
        an_old_try_is_not_the_end,
        a_form_saves_what_it_shows,
        the_list_names_each_state,
        opening_the_page_repairs_the_clock,
        a_read_only_admin_writes_nothing,
        the_pages_work_with_a_wrapped_queue,
        run_now_needs_a_handler,
        without_schedules_the_page_says_so,
    ],
}
