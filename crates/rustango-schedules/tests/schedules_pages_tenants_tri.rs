//! The schedule pages in a tenant's admin, on every backend and both storage
//! modes: its own rows, jobs and audit log, and never the app's own.

#![cfg(all(
    feature = "admin",
    feature = "tenancy",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::{Extension, Router};
use common::{clocks_of, epoch, jobs, row, Ping};
use rustango::core::Model as _;
use rustango::jobs::{DatabaseJobQueue, Job as _, JobRegistry as _, TenantJobs};
use rustango::orm::audit::{self, AuditFilter};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::{admin::TenantAdminBuilder, HeaderResolver, TenantDb, TenantPoolsConfig};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_schedules::{ClockRow, Home, Schedule, ScheduleRow, ScheduleRun, Schedules};
use tower::ServiceExt as _;

const PASSWORD: &str = "sched-pass-123";

fn schedules() -> Schedules {
    let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
    Schedules::new()
        .task::<Ping>()
        .seed("nightly", nightly, &Ping { n: 1 })
}

async fn tenant_jobs<DB: TenantDb>(tt: &TwoTenants<DB>) -> TenantJobs {
    tt.create_tables(&[ScheduleRow::SCHEMA, ClockRow::SCHEMA, ScheduleRun::SCHEMA])
        .await
        .unwrap();
    let jobs = TenantJobs::new();
    jobs.register::<Ping>().await;
    schedules().install_tenant(&jobs).await.unwrap();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&ddl).await.unwrap();
        audit::ensure_table(&ddl).await.unwrap();
        let queue = jobs.for_org(tt.org(side), tt.pools()).await.unwrap();
        let now = chrono::Utc::now();
        schedules().sync(&Home::from(queue), now).await.unwrap();
    }
    jobs
}

fn admin<DB: TenantDb>(tt: &TwoTenants<DB>) -> Router {
    TenantAdminBuilder::new(
        Arc::clone(tt.pools()),
        tt.registry_url(),
        HeaderResolver::default(),
    )
    .without_auth("test: the tenant admin without a login")
    .build()
}

async fn send<DB: TenantDb>(
    app: &Router,
    tt: &TwoTenants<DB>,
    side: Side,
    uri: &str,
    form: Option<&str>,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method(if form.is_some() { "POST" } else { "GET" })
        .uri(uri)
        .header("x-org", tt.slug(side))
        .header(header::COOKIE, "rustango_csrf=t")
        .header("x-csrf-token", "t")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.unwrap_or_default().to_owned()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn audited(pool: &Pool) -> usize {
    let filter = AuditFilter::default().with_entity_table(Some("sched_schedule".to_owned()));
    audit::list(pool, &filter, 100, 0).await.unwrap().len()
}

/// What tenant A does on its pages reaches A's rows, queue and log alone.
async fn the_pages_stay_in_their_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let app = admin(tt).layer(Extension(tenant_jobs(tt).await));
    let (a, b) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    let form = "key=only_a&name=only_a&enabled=on&preset=daily&at=04%3A30&zone=UTC\
                &spread=60&task=sched_test%3Aping&payload=%7B%22n%22%3A1%7D";
    let (status, body) = send(&app, tt, Side::A, "/sched_schedule/new", Some(form)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let (_, body) = send(&app, tt, Side::A, "/sched_schedule", None).await;
    assert!(body.contains("only_a"), "{body}");
    let (status, body) = send(&app, tt, Side::B, "/sched_schedule", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("nightly") && !body.contains("only_a"),
        "{body}"
    );

    let id = *row(&a, "nightly").await.id.get().unwrap();
    let before = epoch(&b).await;
    for (path, form) in [("run", "seen=0"), ("disable", "")] {
        let uri = format!("/sched_schedule/{id}/{path}");
        let (status, body) = send(&app, tt, Side::A, &uri, Some(form)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    }
    assert_eq!(jobs(&a, Ping::NAME).await, 1);
    assert_eq!(jobs(&b, Ping::NAME).await, 0);
    assert!(!row(&a, "nightly").await.enabled);
    assert!(row(&b, "nightly").await.enabled);
    assert_eq!(epoch(&b).await, before);
    assert_eq!(clocks_of(&a, epoch(&a).await).await, 1);
    assert_eq!((audited(&a).await, audited(&b).await), (3, 0));

    // Its own place in the spread, as stored and as shown.
    let shown = send(&app, tt, Side::B, "/sched_schedule", None).await.1;
    let next = row(&b, "nightly").await.next_run_at.unwrap();
    let next = next.format("%Y-%m-%d %H:%M UTC").to_string();
    assert!(shown.contains(&next), "{next}: {shown}");
    tt.assert_not_in_registry("sched_schedule").await;
}

/// With only the app's own queue on the server, a tenant's page shows nothing
/// of that database.
async fn a_tenant_never_gets_the_apps_own<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tenant_jobs(tt).await;
    let (a, b) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    // B's database stands in for the app's.
    let queue = DatabaseJobQueue::new(b.clone());
    queue.register::<Ping>().await;
    schedules().install(&queue).await.unwrap();
    let app = admin(tt).layer(Extension(Arc::new(queue)));
    let id = *row(&b, "nightly").await.id.get().unwrap();
    let uri = format!("/sched_schedule/{id}/run");
    for (uri, form) in [("/sched_schedule", None), (&*uri, Some("seen=0"))] {
        let (status, body) = send(&app, tt, Side::A, uri, form).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(!body.contains("nightly"), "{body}");
    }
    for pool in [&a, &b] {
        assert_eq!(jobs(pool, Ping::NAME).await, 0);
        let rows = ScheduleRow::objects().fetch(pool).await.unwrap();
        assert_eq!(rows.len(), 1);
    }
}

/// The whole server, not the bare tenant admin: its router hands the pages
/// the tenant queue, and a login opens them.
async fn the_server_serves_the_pages<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let jobs = tenant_jobs(tt).await;
    let registry = DB::connect_registry(tt.registry_url()).await.unwrap();
    let app = rustango::server::Builder::<DB>::from_pool(registry, tt.registry_url(), "localhost")
        // The fixture's key for the tenant logins is its own.
        .tenant_pools(TenantPoolsConfig::default().with_schema_tenant_roles(false))
        .into_router()
        .await
        .unwrap()
        // As `serve` does with `Builder::tenant_jobs`.
        .layer(Extension(jobs));
    let hash = rustango::auth::passwords::hash(PASSWORD).unwrap();
    for (side, own, other) in [(Side::A, "only_a", "only_b"), (Side::B, "only_b", "only_a")] {
        let pool = tt.pool(side).await.unwrap();
        let mut user = rustango::auth::User::new("root".to_owned(), hash.clone());
        user.is_superuser = true;
        user.insert(&pool).await.unwrap();
        let ask = |method: &str, uri: &str, cookie: &str, form: String| {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, tt.host(side))
                .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap();
            app.clone().oneshot(req)
        };
        let form = format!("_csrf=t&username=root&password={PASSWORD}");
        let r = ask("POST", "/login", "", form).await.unwrap();
        let cookies = r.headers().get_all(header::SET_COOKIE).iter();
        let cookie = cookies
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .filter(|v| !v.starts_with("rustango_csrf="))
            .collect::<Vec<_>>()
            .join("; ");
        let form = format!(
            "key={own}&enabled=on&preset=daily&at=04%3A30&zone=UTC\
             &task=sched_test%3Aping&payload=%7B%22n%22%3A1%7D"
        );
        let r = ask("POST", "/admin/sched_schedule/new", &cookie, form);
        let r = r.await.unwrap();
        let status = r.status();
        let bytes = to_bytes(r.into_body(), 1 << 22).await.unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert_eq!(status, StatusCode::SEE_OTHER, "{own}: {body}");
        let r = ask("GET", "/admin/sched_schedule", &cookie, String::new());
        let r = r.await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = to_bytes(r.into_body(), 1 << 22).await.unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains(own) && !body.contains(other), "{body}");
    }
}

rustango::two_tenants_test! {
    scenarios: [
        the_server_serves_the_pages,
        the_pages_stay_in_their_tenant,
        a_tenant_never_gets_the_apps_own,
    ],
}
