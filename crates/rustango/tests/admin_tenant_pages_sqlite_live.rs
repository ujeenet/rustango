//! The registry admin's tenant pages: New tenant, Rerun setup and Purge
//! POSTs, under the codenames they need and the admin's row scope.

#![cfg(all(
    feature = "admin",
    feature = "tenancy",
    feature = "testkit",
    feature = "sqlite"
))]

use axum::http::request::Parts;
use rustango::admin::{AdminUser, Builder};
use rustango::auth::signed_cookie::SessionSecret;
use rustango::orm::audit::AuditLog;
use rustango::testkit;
use serde_json::Value;
use std::sync::atomic::AtomicUsize;
use std::sync::{atomic, Arc};
use std::{env, fs};
use tokio::sync::Mutex;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::core::tenant::{BackendKind, Org};
use rustango::core::{Column as _, Filter, Op, SqlValue};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::provision::{set_admin_provisioner, Provisioner};
use rustango::tenancy::{db_server, DbServerSpec, TenantPools};
use tower::ServiceExt as _;

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;

/// Orgs named `hidden-*` are out of every admin user's scope.
fn not_hidden(_: &Parts) -> Vec<Filter> {
    vec![Filter::new(
        "slug",
        Op::NotLike,
        SqlValue::String("hidden-%".into()),
    )]
}
rustango::register_queryset_scope!("rustango_orgs", not_hidden);

/// The `delete` hook refuses `locked-*` orgs.
fn not_locked(_: &Parts, row: Option<&Value>) -> bool {
    row.and_then(|r| r["slug"].as_str())
        .is_none_or(|s| !s.starts_with("locked-"))
}
rustango::register_object_permission!("rustango_orgs", "delete", not_locked);

/// The `add` hook refuses a request with `?frozen`.
fn not_frozen(parts: &Parts, _: Option<&Value>) -> bool {
    parts.uri.query() != Some("frozen")
}
rustango::register_object_permission!("rustango_orgs", "add", not_frozen);

/// The provisioner and the stop point of a purge belong to the process.
static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());

struct Booted {
    _one: tokio::sync::MutexGuard<'static, ()>,
    registry: Pool,
    _tmp: tempfile::TempDir,
}

/// A SQLite registry, a saved server (a directory), and the admin's
/// provisioner, with a setup hook that counts its runs.
async fn boot(setups: Arc<AtomicUsize>) -> Booted {
    let one = ONE_AT_A_TIME.lock().await;
    testkit::skip_purge_settle();
    // A name-only tenant answers on `<slug>.localhost`. One process per test.
    env::set_var("RUSTANGO_APEX_DOMAIN", "localhost");
    let tmp = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url).await.unwrap();
    let registry = Pool::Sqlite(pool.clone());
    testkit::migrate_framework(&registry).await.unwrap();
    let tenants = tmp.path().join("tenants");
    fs::create_dir_all(&tenants).unwrap();
    let spec = DbServerSpec::default()
        .with_name("files".into())
        .with_backend(BackendKind::Sqlite)
        .with_active(true)
        .with_sqlite_dir(Some(tenants.display().to_string()));
    db_server::add(&registry, &spec, None).await.unwrap();
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).unwrap();
    let pools = TenantPools::new(pool).on_tenant_provisioned(move |_ctx| {
        let setups = setups.clone();
        async move {
            setups.fetch_add(1, atomic::Ordering::SeqCst);
            Ok(())
        }
    });
    set_admin_provisioner(Provisioner::new(Arc::new(pools), url, migrations).erased());
    Booted {
        _one: one,
        registry,
        _tmp: tmp,
    }
}

async fn post(b: &Booted, perms: &[&str], uri: &str, form: &str) -> (StatusCode, String) {
    let app = Builder::new(b.registry.clone())
        .admin_prefix("")
        .registry_mode()
        .with_user_perms(perms.iter().map(|p| (*p).to_owned()))
        .build();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::HOST, "admin.localhost")
                .body(Body::from(form.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn org(b: &Booted, slug: &str) -> Option<Org> {
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .first(&b.registry)
        .await
        .unwrap()
}

const ALL: &[&str] = &[
    "rustango_orgs.view",
    "rustango_orgs.add",
    "rustango_orgs.change",
    "rustango_orgs.delete",
];

#[tokio::test]
async fn the_admin_creates_reruns_and_purges_a_tenant() {
    let setups = Arc::new(AtomicUsize::new(0));
    let b = boot(setups.clone()).await;

    // `add` is needed to create.
    let (status, _) = post(
        &b,
        &["rustango_orgs.view"],
        "/rustango_orgs/provision",
        "name=Acme+Admin",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(org(&b, "acme-admin").await.is_none());

    let (status, html) = post(&b, ALL, "/rustango_orgs/provision", "name=Acme+Admin").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let acme = org(&b, "acme-admin").await.expect("the tenant");
    assert!(acme.active);
    assert_eq!(setups.load(atomic::Ordering::SeqCst), 1);
    let id = acme.id.get().copied().unwrap();

    // `change` is needed to rerun.
    let rerun = format!("/rustango_orgs/{id}/setup");
    let (status, _) = post(&b, &["rustango_orgs.view"], &rerun, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, html) = post(&b, ALL, &rerun, "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(setups.load(atomic::Ordering::SeqCst), 2);

    // `delete` and the typed slug are needed to purge.
    let purge = format!("/rustango_orgs/{id}/purge");
    let (status, _) = post(&b, &["rustango_orgs.view"], &purge, "confirm=acme-admin").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = post(&b, ALL, &purge, "confirm=wrong").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(org(&b, "acme-admin").await.is_some());
    let (status, html) = post(&b, ALL, &purge, "confirm=acme-admin&purge_database=on").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(org(&b, "acme-admin").await.is_none(), "purged");
}

/// Create, setup and purge each leave one row, as the console's do, naming
/// the signed-in user.
#[tokio::test]
async fn the_tenant_pages_leave_an_audit_row_each() {
    let b = boot(Arc::default()).await;
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&b.registry)
        .await
        .unwrap();
    let password = secrets::password("tenant-pages");
    let mut user = AdminUser::new_with_password("pages-admin", &password, true).unwrap();
    user.insert(&b.registry).await.unwrap();
    let uid = user.id.get().copied().unwrap();
    let app = Builder::new(b.registry.clone())
        .admin_prefix("")
        .registry_mode()
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build();
    let send = |uri: String, cookie: String, form: String| {
        let req = Request::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::HOST, "admin.localhost")
            .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
            .body(Body::from(format!("_csrf=t&{form}")))
            .unwrap();
        app.clone().oneshot(req)
    };
    let login = format!("username=pages-admin&password={password}");
    let resp = send("/login".into(), String::new(), login).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "signed in");
    let cookie = resp.headers().get_all(header::SET_COOKIE).iter();
    let cookie = cookie
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .find(|v| v.starts_with("rustango_admin_session="))
        .expect("a session")
        .to_owned();
    let new = "/rustango_orgs/provision".to_owned();
    let made = send(new.clone(), cookie.clone(), "name=Audit+Me".into()).await;
    assert_eq!(made.unwrap().status(), StatusCode::OK);
    // The slug is taken: a create that failed.
    let again = send(new, cookie.clone(), "name=Audit+Me&slug=audit-me".into()).await;
    assert_eq!(again.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
    let id = org(&b, "audit-me").await.unwrap().id.get().copied();
    let id = id.unwrap();
    for (page, form) in [
        ("setup", ""),
        ("purge", "confirm=audit-me&purge_database=on"),
    ] {
        let uri = format!("/rustango_orgs/{id}/{page}");
        let resp = send(uri, cookie.clone(), form.into()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{page}");
    }
    let rows = AuditLog::objects()
        .filter("entity_table", "rustango_orgs")
        .order_by(&[("id", false)])
        .fetch(&b.registry)
        .await
        .unwrap();
    let actions: Vec<_> = rows
        .iter()
        .map(|r| r.changes["action"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        actions,
        ["create", "create_failed", "rerun_setup", "tenant_purge"]
    );
    for row in &rows {
        assert_eq!(row.entity_pk, "audit-me");
        assert_eq!(row.source, format!("user:{uid}"));
        assert!(!row.changes.to_string().contains("://"), "{row:?}");
    }
    assert!(rows[0].changes["run_id"].is_i64(), "{:?}", rows[0]);
}

/// A double click makes one tenant; another name in the same page, after
/// Back, makes another.
#[tokio::test]
async fn one_form_sent_twice_makes_one_tenant() {
    let b = boot(Arc::default()).await;
    let new = "/rustango_orgs/provision";
    let (first, second) = tokio::join!(
        post(&b, ALL, new, "name=Twice+Sent&form_token=t1"),
        post(&b, ALL, new, "name=Twice+Sent&form_token=t1"),
    );
    let (third, html) = post(&b, ALL, new, "name=Twice+Sent&form_token=t1").await;
    assert_eq!(
        (first.0, second.0, third),
        (StatusCode::OK, StatusCode::OK, StatusCode::OK)
    );
    assert!(html.contains("already sent"), "{html}");
    assert!(org(&b, "twice-sent").await.is_some());
    assert!(org(&b, "twice-sent-2").await.is_none(), "a second tenant");

    post(&b, ALL, new, "name=Other&form_token=t1").await;
    assert!(org(&b, "other").await.is_some());
    // A new page: the same name is a second tenant, as asked.
    post(&b, ALL, new, "name=Twice+Sent&form_token=t2").await;
    assert!(org(&b, "twice-sent-2").await.is_some());
}

/// The steps of a stopped purge leave out the media list it keeps for the
/// next one.
#[cfg(feature = "media")]
#[tokio::test]
async fn a_stopped_purge_shows_no_raw_media_list() {
    use rustango::sql::FetcherPool as _;
    use rustango::tenancy::provision_store::ProvisioningEvent;
    let b = boot(Arc::default()).await;
    let (status, html) = post(&b, ALL, "/rustango_orgs/provision", "name=Acme+Admin").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let id = org(&b, "acme-admin").await.unwrap().id.get().copied();
    let purge = format!("/rustango_orgs/{}/purge", id.unwrap());
    let form = "confirm=acme-admin&purge_database=on";
    env::set_var("RUSTANGO_PURGE_FAIL_AT", "drop_database:0");
    let (_, html) = post(&b, ALL, &purge, form).await;
    env::remove_var("RUSTANGO_PURGE_FAIL_AT");
    assert!(html.contains("<code>list_media</code>"), "{html}");
    assert!(!html.contains("media_list"), "{html}");
    let kept = ProvisioningEvent::objects()
        .where_(ProvisioningEvent::step.eq("media_list".to_owned()))
        .fetch(&b.registry)
        .await
        .unwrap();
    assert!(!kept.is_empty(), "the purge kept no media list");
}

#[tokio::test]
async fn the_tenant_pages_keep_to_the_row_scope() {
    let setups = Arc::new(AtomicUsize::new(0));
    let b = boot(setups.clone()).await;
    for slug in ["hidden-one", "locked-one"] {
        let (status, html) = post(
            &b,
            ALL,
            "/rustango_orgs/provision",
            &format!("name={slug}&slug={slug}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{html}");
    }
    let hidden = org(&b, "hidden-one")
        .await
        .unwrap()
        .id
        .get()
        .copied()
        .unwrap();
    let locked = org(&b, "locked-one")
        .await
        .unwrap()
        .id
        .get()
        .copied()
        .unwrap();
    let ran = setups.load(atomic::Ordering::SeqCst);

    // Out of scope: absent on every tenant page.
    let (status, _) = post(&b, ALL, &format!("/rustango_orgs/{hidden}/setup"), "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post(
        &b,
        ALL,
        &format!("/rustango_orgs/{hidden}/purge"),
        "confirm=hidden-one&purge_database=on",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        org(&b, "hidden-one").await.is_some(),
        "an out-of-scope tenant was purged"
    );
    assert_eq!(setups.load(atomic::Ordering::SeqCst), ran);

    // In scope, but the `delete` hook refuses it.
    let (status, _) = post(
        &b,
        ALL,
        &format!("/rustango_orgs/{locked}/purge"),
        "confirm=locked-one&purge_database=on",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(org(&b, "locked-one").await.is_some());
}

/// The `add` hook holds on "New tenant" as on the admin's own add form.
#[tokio::test]
async fn the_add_hook_refuses_a_new_tenant() {
    let b = boot(Arc::default()).await;
    let new = "/rustango_orgs/provision?frozen";
    let (status, _) = post(&b, ALL, new, "name=Frozen+One").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(org(&b, "frozen-one").await.is_none(), "a tenant was made");
    let app = Builder::new(b.registry.clone())
        .admin_prefix("")
        .registry_mode()
        .with_user_perms(ALL.iter().map(|p| (*p).to_owned()))
        .build();
    let page = Request::builder().uri(new).body(Body::empty()).unwrap();
    let resp = app.oneshot(page).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "the form");
}
