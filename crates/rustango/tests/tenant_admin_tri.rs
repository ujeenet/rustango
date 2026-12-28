//! The tenant admin serves each tenant its own rows and its own brand,
//! on a two-tenant fixture: every backend, both modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use rustango::core::Model as _;
use rustango::sql::{Auto, FetcherPool as _};
use rustango::tenancy::{admin::TenantAdminBuilder, branding, HeaderResolver, TenantDb};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::Model;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(table = "ten_admin_widget", display = "label")]
#[allow(dead_code)]
pub struct Widget {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 64)]
    pub label: String,
}

rustango::register_admin_view!(
    "ten_admin_widget",
    "framed",
    axum::http::Method::GET,
    "Framed",
    |pool: rustango::sql::Pool, req: Request<Body>| async move {
        use axum::response::IntoResponse;
        use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
        let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        let rows = Widget::objects().fetch(&pool).await.unwrap();
        let labels: Vec<_> = rows.into_iter().map(|w| w.label).collect();
        ctx.render(AdminPage::new(
            "Framed",
            AdminHtml::text(&format!("labels=[{}]", labels.join(" "))),
        ))
    },
);

/// Served by its own page alone.
#[derive(Model, Debug, Clone)]
#[rustango(table = "ten_admin_own", display = "label", access = "own_pages")]
pub struct Own {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 64)]
    pub label: String,
}

rustango::register_admin_view!(
    "ten_admin_own",
    "",
    axum::http::Method::GET,
    "Own",
    |pool: rustango::sql::Pool, req: Request<Body>| async move {
        use axum::response::IntoResponse;
        use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
        let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        let rows = Own::objects().fetch(&pool).await.unwrap();
        let labels: Vec<_> = rows.into_iter().map(|w| w.label).collect();
        let text = format!("own=[{}]", labels.join(" "));
        ctx.render(AdminPage::new("Own", AdminHtml::text(&text)))
    },
);

/// The tenant admin, tenants picked by `x-org: <slug>`.
fn app<DB: TenantDb>(tt: &TwoTenants<DB>, show: &[&'static str]) -> Router {
    let mut b = TenantAdminBuilder::new(
        Arc::clone(tt.pools()),
        tt.registry_url(),
        HeaderResolver::default(),
    );
    if !show.is_empty() {
        b = b.show_only(show.iter().copied());
    }
    b.without_auth("test: the tenant admin without a login")
        .build()
}

async fn get<DB: TenantDb>(app: &Router, tt: &TwoTenants<DB>, side: Side, uri: &str) -> String {
    let req = Request::builder()
        .uri(uri)
        .header("x-org", tt.slug(side))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri} on tenant {side:?}");
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Each tenant's list view shows its widget and never the other's.
async fn tenant_admin_serves_each_tenant_its_own_rows<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Widget::SCHEMA]).await.unwrap();
    for (side, label) in [(Side::A, "marker_widget_a"), (Side::B, "marker_widget_b")] {
        let mut w = Widget {
            id: Auto::default(),
            label: label.into(),
        };
        w.insert(&tt.pool(side).await.unwrap()).await.unwrap();
    }
    let app = app(tt, &["ten_admin_widget"]);
    let a = get(&app, tt, Side::A, "/ten_admin_widget").await;
    assert!(
        a.contains("marker_widget_a"),
        "tenant data should render in admin: {a}"
    );
    assert!(!a.contains("marker_widget_b"), "tenant B's row on A: {a}");
    let b = get(&app, tt, Side::B, "/ten_admin_widget").await;
    assert!(b.contains("marker_widget_b"), "{b}");
    assert!(!b.contains("marker_widget_a"), "tenant A's row on B: {b}");
}

/// A custom view's page carries its own tenant's rows and brand.
async fn a_framed_view_stays_in_its_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Widget::SCHEMA]).await.unwrap();
    for (side, name) in [(Side::A, "framed_a"), (Side::B, "framed_b")] {
        let mut w = Widget {
            id: Auto::default(),
            label: name.into(),
        };
        w.insert(&tt.pool(side).await.unwrap()).await.unwrap();
        let mut org = tt.org(side).clone();
        org.brand_name = Some(format!("Brand {name}"));
        org.save(&tt.registry()).await.unwrap();
    }
    let app = app(tt, &["ten_admin_widget"]);
    for (side, own, other) in [
        (Side::A, "framed_a", "framed_b"),
        (Side::B, "framed_b", "framed_a"),
    ] {
        let page = get(&app, tt, side, "/ten_admin_widget/framed").await;
        assert!(page.contains(&format!("labels=[{own}]")), "{page}");
        assert!(page.contains(&format!("Brand {own}")), "{page}");
        assert!(!page.contains(other), "{other} on {side:?}: {page}");
    }
}

/// An `own_pages` table has its custom page and no generic one, per tenant.
async fn own_pages_replace_the_generic_ones<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Own::SCHEMA]).await.unwrap();
    for (side, label) in [(Side::A, "own_a"), (Side::B, "own_b")] {
        let mut w = Own {
            id: Auto::default(),
            label: label.into(),
        };
        w.insert(&tt.pool(side).await.unwrap()).await.unwrap();
    }
    let app = app(tt, &[]);
    for (side, own) in [(Side::A, "own=[own_a]"), (Side::B, "own=[own_b]")] {
        let page = get(&app, tt, side, "/ten_admin_own").await;
        assert!(page.contains(own), "{page}");
        let home = get(&app, tt, side, "/").await;
        assert!(home.contains(r#"href="/admin/ten_admin_own""#), "{home}");
        assert!(!home.contains("/ten_admin_own/new"), "{home}");
        for (method, uri) in [
            ("GET", "/ten_admin_own/1"),
            ("GET", "/ten_admin_own/new"),
            ("GET", "/ten_admin_own/1/edit"),
            ("POST", "/ten_admin_own/1"),
            ("POST", "/ten_admin_own/1/delete"),
            ("POST", "/ten_admin_own/__action"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-org", tt.slug(side))
                .header(axum::http::header::COOKIE, "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("label=taken&action=delete_selected&_selected=1"))
                .unwrap();
            let r = app.clone().oneshot(req).await.unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{method} {uri}");
        }
        let rows = Own::objects().fetch(&tt.pool(side).await.unwrap()).await;
        assert_eq!(rows.unwrap().len(), 1);
    }
}

/// A tenant's grant forms suggest the codenames of the tables it serves.
async fn the_grant_forms_suggest_codenames<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::auth::permissions::{Role, RolePermission};
    let shown = ["ten_admin_widget", "rustango_role_permissions"];
    tt.create_tables(&[Role::SCHEMA, RolePermission::SCHEMA])
        .await
        .unwrap();
    let app = app(tt, &shown);
    for side in [Side::A, Side::B] {
        let page = get(&app, tt, side, "/rustango_role_permissions/new").await;
        assert!(
            page.contains(r#"<option value="ten_admin_widget.change"></option>"#),
            "{page}"
        );
        assert!(!page.contains("ten_admin_own.view"), "{page}");
    }
}

/// Tenant A's brand renders on A's admin, and not on B's.
async fn tenant_admin_renders_brand_overrides<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::env::set_var(branding::BRAND_STORAGE_ROOT_ENV, tmp.path());
    let mut org = tt.org(Side::A).clone();
    org.brand_name = Some("Acme Branded".into());
    org.brand_tagline = Some("Where work happens".into());
    org.logo_path = Some("logo.png".into());
    org.primary_color = Some("#2c5fb0".into());
    org.theme_mode = Some("dark".into());
    org.save(&tt.registry()).await.unwrap();
    let slug = tt.slug(Side::A).to_owned();

    let app = app(tt, &[]);
    let body = get(&app, tt, Side::A, "/").await;
    let other = get(&app, tt, Side::B, "/").await;
    std::env::remove_var(branding::BRAND_STORAGE_ROOT_ENV);

    // Brand name surfaces in the sidebar and breadcrumb.
    assert!(
        body.contains("Acme Branded"),
        "brand_name should render in admin: {body}"
    );
    // Logo URL ends up as an `<img>` source in the sidebar; the tenant host
    // serves `RouteConfig::brand_url`, `/_brand` by default.
    assert!(
        body.contains(&format!("/_brand/{slug}/logo.png")),
        "logo URL should appear in admin: {body}"
    );
    assert!(
        !body.contains(r#"| safe"#),
        "the template must not be re-marking branding URLs safe",
    );
    assert!(
        body.contains("Where work happens"),
        "tagline should render: {body}"
    );
    assert!(
        body.contains(r#"data-theme="dark""#),
        "theme_mode should set data-theme: {body}"
    );
    assert!(
        body.contains("--rg-brand: #2c5fb0;"),
        "primary_color should drive --rg-brand: {body}"
    );
    for leaked in ["Acme Branded", "Where work happens", "#2c5fb0", "logo.png"] {
        assert!(!other.contains(leaked), "tenant A's {leaked} on B: {other}");
    }
}

static UNIQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_ip() -> std::net::SocketAddr {
    let n = UNIQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    format!("10.77.{}.{}:4000", (n >> 8) & 255, n & 255)
        .parse()
        .unwrap()
}

/// `POST /__login` on `side`'s host, from a fresh address.
async fn admin_login<DB: TenantDb>(
    app: &Router,
    tt: &TwoTenants<DB>,
    side: Side,
    user: &str,
    pass: &str,
) -> axum::response::Response {
    let mut req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header(axum::http::header::HOST, tt.host(side))
        .header(axum::http::header::COOKIE, "rustango_csrf=t")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "_csrf=t&username={user}&password={pass}"
        )))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(next_ip()));
    app.clone().oneshot(req).await.unwrap()
}

/// Failed logins lock a user on tenant A; the same name and password on
/// tenant B still signs in.
async fn tenant_admin_lockout_stays_in_its_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    const PASS: &str = "right-pass-123";
    let name = format!(
        "lock{}x{}",
        std::process::id(),
        UNIQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let hash = rustango::auth::passwords::hash(PASS).unwrap();
    for side in [Side::A, Side::B] {
        let mut u = rustango::auth::User::new(name.clone(), hash.clone());
        u.is_superuser = true;
        u.insert(&tt.pool(side).await.unwrap()).await.unwrap();
    }
    let app = TenantAdminBuilder::new(
        Arc::clone(tt.pools()),
        tt.registry_url(),
        rustango::tenancy::ChainResolver::new()
            .push(rustango::tenancy::SubdomainResolver::new("localhost")),
    )
    .routes(rustango::tenancy::routes::RouteConfig::legacy())
    .with_session(rustango::tenancy::session::SessionSecret::from_bytes(
        b"tenant-admin-session-secret-32b!".to_vec(),
    ))
    .build();
    for _ in 0..rustango::auth::account_lockout::DEFAULT_MAX_ATTEMPTS {
        let r = admin_login(&app, tt, Side::A, &name, "wrong").await;
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
    }
    let locked = admin_login(&app, tt, Side::A, &name, PASS).await;
    assert_eq!(locked.status(), StatusCode::TOO_MANY_REQUESTS, "A locks");
    let other = admin_login(&app, tt, Side::B, &name, PASS).await;
    assert_eq!(
        other.status(),
        StatusCode::SEE_OTHER,
        "tenant A's lock on B"
    );
    let session = format!("{}=", rustango::tenancy::tenant_console::COOKIE_NAME);
    assert!(
        other
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .any(|v| v.to_str().is_ok_and(|v| v.starts_with(&session))),
        "B's login set no session"
    );
}

rustango::two_tenants_test! {
    scenarios: [
        tenant_admin_serves_each_tenant_its_own_rows,
        tenant_admin_renders_brand_overrides,
        a_framed_view_stays_in_its_tenant,
        own_pages_replace_the_generic_ones,
        the_grant_forms_suggest_codenames,
        tenant_admin_lockout_stays_in_its_tenant,
    ],
}
