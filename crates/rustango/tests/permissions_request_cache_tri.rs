//! A request reads the caller's codenames once, and a ViewSet action can
//! require one of several codenames, on every backend.

#![cfg(all(feature = "admin", feature = "tenancy"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::future::Future;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::api::viewset::{ViewSet, ViewSetPerms};
use rustango::auth::permissions::{
    assign_role, create_role, grant_role_perm, has_all_perms, has_any_perm, has_perm,
    set_user_perm, user_permissions, UserId,
};
use rustango::auth::AuthenticatedUser;
use rustango::core::Model as _;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{Auto, Pool};
use rustango::tri_dialect_test;
use serde_json::{json, Value};
use tower::ServiceExt as _;

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "prc_doc")]
#[allow(dead_code)]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
}

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    rustango::testkit::matrix::fresh_table::<Doc>(pool).await;
}

fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// An active user granted `codenames` directly.
async fn user_with(pool: &Pool, codenames: &[&str]) -> UserId {
    let mut u = rustango::testkit::user();
    u.username = unique("prc");
    u.insert(pool).await.expect("user");
    let uid = u.user_id().expect("pk");
    for c in codenames {
        set_user_perm(
            rustango::auth::permissions::Grantor::System,
            uid,
            c,
            true,
            pool,
        )
        .await
        .expect("grant");
    }
    uid
}

fn strings(codenames: &[&str]) -> Vec<String> {
    codenames.iter().map(|&c| c.to_owned()).collect()
}

fn app(pool: &Pool, perms: ViewSetPerms, uid: Option<UserId>) -> axum::Router {
    let router = ViewSet::for_model(Doc::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .permissions(perms)
        .router("/docs", pool.clone());
    match uid {
        Some(uid) => router.layer(axum::Extension(AuthenticatedUser::new(uid, "u"))),
        None => router,
    }
}

async fn send(app: &axum::Router, method: &str, body: Option<Value>) -> StatusCode {
    let mut req = Request::builder().method(method).uri("/docs");
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    app.clone()
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap()
        .status()
}

/// The statements `fut` runs, and its output.
async fn counted<F: Future>(fut: F) -> (usize, F::Output) {
    QueryCounter::scope(async {
        let out = fut.await;
        (QueryCounter::current(), out)
    })
    .await
}

/// A ViewSet that reads three list codenames, a retrieve one and a create one.
async fn gated_apps(pool: &Pool) -> (axum::Router, axum::Router) {
    let uid = user_with(
        pool,
        &[
            "prc_doc.view",
            "prc_doc.export",
            "prc_doc.audit",
            "prc_doc.add",
        ],
    )
    .await;
    let open = app(pool, ViewSetPerms::default(), Some(uid));
    let gated = app(
        pool,
        ViewSetPerms::default()
            .with_list(strings(&[
                "prc_doc.view",
                "prc_doc.export",
                "prc_doc.audit",
            ]))
            .with_retrieve(strings(&["prc_doc.view"]))
            .with_create(strings(&["prc_doc.add"])),
        Some(uid),
    );
    (open, gated)
}

/// Three list codenames cost one read.
async fn one_check_reads_codenames_once(pool: &Pool) {
    let (open, gated) = gated_apps(pool).await;
    let (base, status) = counted(send(&open, "GET", None)).await;
    assert_eq!(status, StatusCode::OK);
    let (with_perms, status) = counted(send(&gated, "GET", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(with_perms - base, 1, "three codenames, one read");
}

/// A create's gate and its read-back check share one read.
async fn one_request_reads_codenames_once(pool: &Pool) {
    let (open, gated) = gated_apps(pool).await;
    let body = || Some(json!({ "title": "t" }));
    let (base, status) = counted(send(&open, "POST", body())).await;
    assert_eq!(status, StatusCode::CREATED);
    let (with_perms, status) = counted(send(&gated, "POST", body())).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(with_perms - base, 1, "create and read-back share one read");
}

/// `has_any_perm` / `has_all_perms` read once however many codenames they get.
async fn any_and_all_read_once(pool: &Pool) {
    let uid = user_with(pool, &["prc_doc.a", "prc_doc.b", "prc_doc.c"]).await;
    let all = ["prc_doc.a", "prc_doc.b", "prc_doc.c"];
    let (n, held) = counted(has_all_perms(uid, &all, pool)).await;
    assert!(held.unwrap());
    assert_eq!(n, 1);
    let (n, held) = counted(has_any_perm(
        uid,
        &["prc_doc.x", "prc_doc.y", "prc_doc.c"],
        pool,
    ))
    .await;
    assert!(held.unwrap());
    assert_eq!(n, 1);
    assert!(!has_all_perms(uid, &["prc_doc.a", "prc_doc.x"], pool)
        .await
        .unwrap());
    // A codename granted by a role and directly is listed once.
    let role = create_role(&unique("prc_dup"), "", pool)
        .await
        .expect("role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role,
        "prc_doc.a",
        pool,
    )
    .await
    .expect("role grant");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role,
        pool,
    )
    .await
    .expect("assign");
    assert_eq!(
        user_permissions(uid, pool).await.unwrap(),
        ["prc_doc.a", "prc_doc.b", "prc_doc.c"]
    );
    // A superuser row holds every codename, whatever its grants.
    let mut su = rustango::testkit::user();
    su.username = unique("prcsu");
    su.is_superuser = true;
    su.insert(pool).await.expect("superuser");
    let su = su.user_id().expect("pk");
    assert!(has_all_perms(su, &["prc_doc.nothing"], pool).await.unwrap());
}

/// An action needs every `all` codename and one of its `_any` ones; a
/// denial beats a role's grant there too.
async fn any_of_gates_an_action(pool: &Pool) {
    let perms = || {
        ViewSetPerms::default()
            .with_list(strings(&["prc_doc.base"]))
            .with_list_any(strings(&["prc_doc.view", "prc_doc.edit"]))
    };
    let editor = user_with(pool, &["prc_doc.base", "prc_doc.edit"]).await;
    let viewer = user_with(pool, &["prc_doc.base", "prc_doc.view"]).await;
    let neither = user_with(pool, &["prc_doc.base"]).await;
    let no_base = user_with(pool, &["prc_doc.view", "prc_doc.edit"]).await;
    let denied = user_with(pool, &["prc_doc.base"]).await;
    let role = create_role(&unique("prc_r"), "", pool).await.expect("role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role,
        "prc_doc.edit",
        pool,
    )
    .await
    .expect("role grant");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        denied,
        role,
        pool,
    )
    .await
    .expect("assign");
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        denied,
        "prc_doc.edit",
        false,
        pool,
    )
    .await
    .expect("deny");

    for (who, uid, want) in [
        ("editor", editor, StatusCode::OK),
        ("viewer", viewer, StatusCode::OK),
        ("neither", neither, StatusCode::FORBIDDEN),
        ("no_base", no_base, StatusCode::FORBIDDEN),
        ("denied", denied, StatusCode::FORBIDDEN),
    ] {
        let got = send(&app(pool, perms(), Some(uid)), "GET", None).await;
        assert_eq!(got, want, "{who}");
    }
    assert_eq!(
        send(&app(pool, perms(), None), "GET", None).await,
        StatusCode::UNAUTHORIZED
    );
}

/// A write gated by `_any` alone is decided, so it mounts without
/// `allow_anonymous`, and refuses a caller holding none of them.
async fn any_of_alone_gates_a_write(pool: &Pool) {
    let perms = ViewSetPerms::default()
        .with_create_any(strings(&["prc_doc.add", "prc_doc.import"]))
        .with_update_any(strings(&["prc_doc.change"]))
        .with_destroy_any(strings(&["prc_doc.delete"]));
    let importer = user_with(pool, &["prc_doc.import"]).await;
    let other = user_with(pool, &["prc_doc.view"]).await;
    let mount = |uid: UserId| {
        ViewSet::for_model(Doc::SCHEMA, &["id", "title"])
            .permissions(perms.clone())
            .router("/docs", pool.clone())
            .layer(axum::Extension(AuthenticatedUser::new(uid, "u")))
    };
    let body = || Some(json!({ "title": "t" }));
    assert_eq!(
        send(&mount(importer), "POST", body()).await,
        StatusCode::CREATED
    );
    assert_eq!(
        send(&mount(other), "POST", body()).await,
        StatusCode::FORBIDDEN
    );
}

/// Codenames compare exactly on every backend, MySQL's collation aside:
/// a denial spelled in other case denies nothing, and every path agrees.
async fn codenames_compare_exactly(pool: &Pool) {
    let uid = user_with(pool, &[]).await;
    let role = create_role(&unique("prc_case"), "", pool)
        .await
        .expect("role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role,
        "prc_doc.view",
        pool,
    )
    .await
    .expect("role grant");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role,
        pool,
    )
    .await
    .expect("assign");
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "PRC_DOC.VIEW",
        false,
        pool,
    )
    .await
    .expect("deny");

    assert!(has_perm(uid, "prc_doc.view", pool).await.unwrap());
    assert!(has_any_perm(uid, &["prc_doc.view"], pool).await.unwrap());
    assert_eq!(user_permissions(uid, pool).await.unwrap(), ["prc_doc.view"]);
    let gated = |cn: &str| {
        app(
            pool,
            ViewSetPerms::default().with_list(strings(&[cn])),
            Some(uid),
        )
    };
    assert_eq!(
        send(&gated("prc_doc.view"), "GET", None).await,
        StatusCode::OK
    );

    assert!(!has_perm(uid, "PRC_DOC.VIEW", pool).await.unwrap());
    assert!(!has_perm(uid, "Prc_Doc.View", pool).await.unwrap());
    assert_eq!(
        send(&gated("Prc_Doc.View"), "GET", None).await,
        StatusCode::FORBIDDEN
    );
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        one_check_reads_codenames_once,
        one_request_reads_codenames_once,
        any_and_all_read_once,
        any_of_gates_an_action,
        any_of_alone_gates_a_write,
        codenames_compare_exactly,
    ],
);

/// One request reads the same user id on two tenants: each tenant's
/// codenames, not the first one's from the request cache.
async fn the_same_uid_on_another_tenant_reads_its_own_codenames<DB: rustango::tenancy::TenantDb>(
    tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
) {
    use rustango::auth::permissions::CallerPerms;
    use rustango::testkit::two_tenants::Side;
    let a = tt
        .seed_users(Side::A, &["ann"], &secrets::password("pw-123456"))
        .await
        .unwrap();
    let b = tt
        .seed_users(Side::B, &["ann"], &secrets::password("pw-123456"))
        .await
        .unwrap();
    let uid = a[0].user_id().expect("pk");
    assert_eq!(
        b[0].user_id().ok(),
        Some(uid),
        "the fixture gives both the same id"
    );
    let (pa, pb) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "prc_doc.view",
        true,
        &pa,
    )
    .await
    .expect("grant");
    let mut ext = axum::http::Extensions::new();
    let on_a = CallerPerms::read(&mut ext, uid, &pa).await.unwrap();
    let on_b = CallerPerms::read(&mut ext, uid, &pb).await.unwrap();
    assert!(on_a.has("prc_doc.view"));
    assert!(
        !on_b.has("prc_doc.view"),
        "tenant A's codenames served on B"
    );
}

rustango::two_tenants_test! {
    scenarios: [the_same_uid_on_another_tenant_reads_its_own_codenames],
}
