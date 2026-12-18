//! An app grant table, the source that reads it, and the scenarios every
//! grant-source mode shares. Each suite installs one mode for its process.

#![allow(dead_code)]

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::api::viewset::{ViewSet, ViewSetPerms};
use rustango::auth::permissions::{
    has_perm, set_grant_source, user_permissions, GrantQuery, PermissionSource, UserId,
    UserPermission,
};
use rustango::auth::AuthenticatedUser;
use rustango::core::Model as _;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::tenancy::{TenancyError, TenantDb};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use tower::ServiceExt as _;

/// The app's own per-tenant grant table.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "psrc_app_grant")]
pub struct AppGrant {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub user_id: i64,
    #[rustango(max_length = 100)]
    pub codename: String,
}

/// Never created: reading it fails as an unmigrated app table does.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "psrc_missing_grant")]
pub struct MissingGrant {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub user_id: i64,
}

/// A table for the ViewSet gate.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "psrc_doc")]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
}

/// A user whose app rows hold this makes the source panic.
pub const PANIC: &str = "!panic";
/// A user whose app rows hold this makes the source read a missing table.
pub const MISSING: &str = "!missing";

/// How many times the source was asked for each user, in this process.
static CALLS: std::sync::Mutex<Option<HashMap<UserId, usize>>> = std::sync::Mutex::new(None);

/// How many times the source was asked for `uid`.
pub fn calls(uid: UserId) -> usize {
    let calls = CALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    calls
        .as_ref()
        .and_then(|m| m.get(&uid))
        .copied()
        .unwrap_or(0)
}

/// Reads `psrc_app_grant` on the asked pool, as an app's source would.
pub struct AppGrants;

#[async_trait::async_trait]
impl PermissionSource for AppGrants {
    async fn codenames(&self, q: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        {
            let mut calls = CALLS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *calls
                .get_or_insert_with(HashMap::new)
                .entry(q.user())
                .or_default() += 1;
        }
        let rows = AppGrant::objects()
            .filter("user_id", q.user().get())
            .fetch(q.pool())
            .await?;
        let names: Vec<String> = rows.into_iter().map(|g| g.codename).collect();
        if names.iter().any(|c| c == PANIC) {
            panic!("app source panicked");
        }
        if names.iter().any(|c| c == MISSING) {
            MissingGrant::objects()
                .filter("user_id", q.user().get())
                .fetch(q.pool())
                .await?;
        }
        Ok(names)
    }
}

/// Install the suite's `mode()` for this process, once.
pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| set_grant_source(super::mode()).expect("the first set"));
}

/// The suite's source installed, and both tenants with the app tables;
/// returns tenant A's pool.
pub async fn prepare<DB: TenantDb>(tt: &TwoTenants<DB>) -> Pool {
    install();
    tt.create_tables(&[AppGrant::SCHEMA, Doc::SCHEMA])
        .await
        .expect("app tables");
    tt.pool(Side::A).await.expect("tenant A pool")
}

fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// A new user; `active` and `superuser` as given.
pub async fn user(pool: &Pool, active: bool, superuser: bool) -> UserId {
    let mut u = rustango::auth::User::new(unique("psrc"), "");
    u.active = active;
    u.is_superuser = superuser;
    u.insert(pool).await.expect("user");
    u.user_id().expect("pk")
}

/// A new active, non-superuser user with an email.
pub async fn user_with_email(pool: &Pool) -> UserId {
    let name = unique("psrcm");
    let mut u = rustango::auth::User::new(name.clone(), "");
    u.email = Some(format!("{name}@example.com"));
    u.insert(pool).await.expect("user");
    u.user_id().expect("pk")
}

/// A framework role with `uid` as member, written straight through the ORM.
pub async fn framework_role(pool: &Pool, uid: UserId) {
    let mut role = rustango::auth::permissions::Role {
        id: Auto::default(),
        name: unique("psrc_role"),
        description: String::new(),
        data: serde_json::json!({}),
        managed: false,
    };
    role.insert(pool).await.expect("framework role");
    let mut member = rustango::auth::permissions::UserRole {
        id: Auto::default(),
        user_id: uid.get(),
        role_id: *role.id.get().expect("pk"),
    };
    member.insert(pool).await.expect("framework membership");
}

/// An app-table grant.
pub async fn app_grant(pool: &Pool, uid: UserId, codename: &str) {
    let mut g = AppGrant {
        id: Auto::default(),
        user_id: uid.get(),
        codename: codename.to_owned(),
    };
    g.insert(pool).await.expect("app grant");
}

/// A framework per-user row written straight through the ORM, as rows left
/// over from before a source was set.
pub async fn framework_row(pool: &Pool, uid: UserId, codename: &str, granted: bool) {
    let mut p = UserPermission {
        id: Auto::default(),
        user_id: uid.get(),
        codename: codename.to_owned(),
        granted,
        data: serde_json::json!({}),
    };
    p.insert(pool).await.expect("framework row");
}

/// A ViewSet whose list needs `psrc_doc.view`, signed in as `uid`.
pub fn gated(pool: &Pool, uid: UserId) -> axum::Router {
    ViewSet::for_model(Doc::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .permissions(ViewSetPerms::default().with_list(vec!["psrc_doc.view".to_owned()]))
        .router("/docs", pool.clone())
        .layer(axum::Extension(AuthenticatedUser::new(uid, "u")))
}

pub async fn list(app: &axum::Router) -> StatusCode {
    let req = Request::builder().uri("/docs").body(Body::empty()).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

/// Wording only replace mode shows: grant tables and missing permissions
/// point at the app's source.
pub const SOURCE_WORDING: &str = "permission source";
/// The hint a missing permission gives when the framework tables count.
pub const ROLE_HINT: &str = "Ask an admin for a role";

async fn admin_html(app: axum::Router, method: &str, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("accept", "text/html")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("title=x"))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    // An error's words ride as a `Message` until the app's error-page layer renders them.
    let message = res
        .extensions()
        .get::<rustango::http::error_pages::Message>()
        .map(|m| m.0.clone())
        .unwrap_or_default();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        format!("{message}\n{}", String::from_utf8_lossy(&body)),
    )
}

/// A grant table's list page, its read-only 403, and a missing-permission 403.
pub async fn admin_pages(pool: &Pool) -> [String; 3] {
    let admin = || rustango::admin::Builder::new(pool.clone()).admin_prefix("");
    let table = UserPermission::SCHEMA.table;
    let (status, list) = admin_html(admin().build(), "GET", &format!("/{table}")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let (status, read_only) = admin_html(
        admin().read_only([table]).build(),
        "POST",
        &format!("/{table}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{read_only}");
    let perms = admin()
        .with_user_perms(["psrc_doc.view".to_owned()])
        .build();
    let (status, missing) = admin_html(perms, "POST", &format!("/{}", Doc::SCHEMA.table)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{missing}");
    assert!(missing.contains("psrc_doc.add"), "{missing}");
    [list, read_only, missing]
}

// ------------------------------------------------------------ shared scenarios

/// An inactive user holds nothing, and the source is not asked.
pub async fn inactive_user_asks_no_source<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, false, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    let before = calls(uid);
    assert!(!has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
    assert_eq!(
        calls(uid),
        before,
        "the source is not asked for an inactive user"
    );
}

/// `is_superuser` comes from the user row: a superuser with no grant anywhere passes.
pub async fn superuser_comes_from_the_user_row<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let su = user(&pool, true, true).await;
    assert!(has_perm(su, "psrc_doc.anything", &pool).await.unwrap());
    assert_eq!(list(&gated(&pool, su)).await, StatusCode::OK);
}

/// A failing source never allows: the read errors and the gate answers 503,
/// even when the framework tables would grant it.
pub async fn source_error_fails_closed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    framework_row(&pool, uid, "psrc_doc.view", true).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    app_grant(&pool, uid, MISSING).await;
    assert!(
        has_perm(uid, "psrc_doc.view", &pool).await.is_err(),
        "a source error is an error, never a grant"
    );
    assert_eq!(
        list(&gated(&pool, uid)).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

/// A panicking source fails its task, never allows.
pub async fn source_panic_never_allows<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    app_grant(&pool, uid, PANIC).await;
    let task = tokio::spawn(async move { has_perm(uid, "psrc_doc.view", &pool).await });
    let err = task.await.expect_err("the check panics with its source");
    assert!(err.is_panic());
}

/// Codenames compare exactly, case included, on every backend.
pub async fn codenames_match_exactly<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "Psrc_Doc.View").await;
    assert!(!has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
    assert!(has_perm(uid, "Psrc_Doc.View", &pool).await.unwrap());
}

/// Source codenames come back byte-sorted, each once.
pub async fn codenames_are_byte_sorted_once<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    for c in ["psrc.b", "psrc.a", "psrc.b", "Psrc.c"] {
        app_grant(&pool, uid, c).await;
    }
    assert_eq!(
        user_permissions(uid, &pool).await.unwrap(),
        ["Psrc.c", "psrc.a", "psrc.b"]
    );
}

/// A gated request reads the framework statement once and asks the source once.
pub async fn a_request_asks_the_source_once<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    let open = ViewSet::for_model(Doc::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .router("/docs", pool.clone())
        .layer(axum::Extension(AuthenticatedUser::new(uid, "u")));
    let count = |app: axum::Router| {
        QueryCounter::scope(async move {
            let status = list(&app).await;
            (QueryCounter::current(), status)
        })
    };
    let (base, status) = count(open).await;
    assert_eq!(status, StatusCode::OK);
    let before = calls(uid);
    let (with_perms, status) = count(gated(&pool, uid)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls(uid) - before, 1, "one source call");
    assert_eq!(with_perms - base, 2, "the statement and the source's query");
    let none = user(&pool, true, false).await;
    assert_eq!(list(&gated(&pool, none)).await, StatusCode::FORBIDDEN);
}

/// The same user id in two tenants: a grant in A's app table is not B's.
pub async fn grants_stay_in_their_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = prepare(tt).await;
    let b = tt.pool(Side::B).await.expect("tenant B pool");
    let (ua, ub) = (user(&a, true, false).await, user(&b, true, false).await);
    assert_eq!(ua, ub, "the fixture gives both tenants the same first ids");
    app_grant(&a, ua, "psrc_doc.view").await;
    assert!(has_perm(ua, "psrc_doc.view", &a).await.unwrap());
    assert!(!has_perm(ub, "psrc_doc.view", &b).await.unwrap());
    assert_eq!(list(&gated(&b, ub)).await, StatusCode::FORBIDDEN);
    tt.assert_source_is_tenant_scoped(&AppGrants, ua).await;
}
