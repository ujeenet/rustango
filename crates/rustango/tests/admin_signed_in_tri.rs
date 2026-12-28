//! What signing in to the bare admin, the tenant admin and the operator
//! console brings with it, on every backend and in both tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use rustango::admin::AdminUser;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::auth::User;
use rustango::server::DocsLink;
use rustango::sql::Pool;
use rustango::tenancy::operator_console::OperatorConsole;
use rustango::tenancy::{
    admin::TenantAdminBuilder, tenant_console, ChainResolver, Operator, RouteConfig,
    SubdomainResolver, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use tower::ServiceExt as _;

const ADMIN_COOKIE: &str = "rustango_admin_session";
const TENANT_COOKIE: &str = tenant_console::COOKIE_NAME;
const OP_COOKIE: &str = "rustango_op_session";

fn password() -> String {
    secrets::password("signed-in-suite-pw-1")
}

fn secret() -> SessionSecret {
    SessionSecret::from_bytes(b"signed-in-suite-secret-32-bytes!".to_vec())
}

/// Unique per run: the shared tables keep earlier runs' rows.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// A site and the headers its requests carry.
struct Site {
    app: Router,
    host: String,
}

impl Site {
    /// A request with the double-submit CSRF pair, as a browser page load.
    async fn send(&self, method: &str, uri: &str, body: String, cookie: &str) -> Response {
        self.send_as("text/html", method, uri, body, cookie).await
    }

    async fn send_as(
        &self,
        accept: &str,
        method: &str,
        uri: &str,
        body: String,
        cookie: &str,
    ) -> Response {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, &self.host)
            .header(header::ACCEPT, accept)
            .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
            .header("x-csrf-token", "t")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }

    async fn get(&self, uri: &str, cookie: &str) -> Response {
        self.send("GET", uri, String::new(), cookie).await
    }

    /// Sign in at `path`; the `name=value` of cookie `name`.
    async fn login(&self, path: &str, username: &str, name: &str) -> String {
        let form = format!("username={username}&password={}&_csrf=t", password());
        let res = self.send("POST", path, form, "").await;
        cookie_of(&res, name).unwrap_or_else(|| panic!("no {name} cookie: {:?}", res.headers()))
    }
}

/// The whole `Set-Cookie` for `name`.
fn set_cookie(res: &Response, name: &str) -> Option<String> {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(&format!("{name}=")))
        .map(str::to_owned)
}

/// Its `name=value` part.
fn cookie_of(res: &Response, name: &str) -> Option<String> {
    Some(set_cookie(res, name)?.split(';').next()?.to_owned())
}

/// The page's HTML, with the escaped `/` read back.
async fn html(res: Response) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).replace("&#x2F;", "/")
}

/// The `<a>` tag of the page's Docs link.
fn docs_link(html: &str) -> Option<&str> {
    let end = html.find("</svg>Docs<")?;
    let start = html[..end].rfind("<a ")?;
    Some(&html[start..start + html[start..].find('>')?])
}

fn version_docs() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let minor = version.rsplit_once('.').unwrap().0;
    format!("https://rustango.com/{minor}/")
}

fn assert_docs_link(html: &str, url: &str) {
    let tag = docs_link(html).unwrap_or_else(|| panic!("no Docs link: {html}"));
    assert!(tag.contains(&format!(r#"href="{url}""#)), "{tag}");
    assert!(tag.contains(r#"target="_blank""#), "{tag}");
    assert!(tag.contains(r#"rel="noopener""#), "{tag}");
}

/// A sign-in page has no Docs link and never names the version.
fn assert_no_version(html: &str) {
    assert_eq!(docs_link(html), None);
    assert!(!html.contains(&version_docs()), "{html}");
}

// ---- bare admin -----------------------------------------------------------

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .expect("totp table");
}

fn bare(builder: rustango::admin::Builder) -> Site {
    Site {
        app: builder.admin_prefix("").with_session_auth(secret()).build(),
        host: "admin.test".into(),
    }
}

async fn admin_user(pool: &Pool) -> AdminUser {
    let mut admin = AdminUser::new_with_password(unique("adm"), &password(), true).unwrap();
    admin.insert(pool).await.expect("seed admin");
    admin
}

async fn the_bare_admin_links_the_docs_after_sign_in(pool: &Pool) {
    use rustango::admin::Builder;
    let admin = admin_user(pool).await;
    let own = "https://wiki.example.com/a?x=1&y=\"><script>";
    for (link, shown) in [
        (DocsLink::default(), Some(version_docs())),
        (DocsLink::to("/handbook").unwrap(), Some("/handbook".into())),
        (DocsLink::hidden(), None),
        (
            DocsLink::to(own).unwrap(),
            Some("https://wiki.example.com/a?x=1&amp;y=&quot;&gt;&lt;script&gt;".into()),
        ),
    ] {
        let site = bare(Builder::new(pool.clone()).docs_link(link));
        assert_no_version(&html(site.get("/login", "").await).await);
        let cookie = site.login("/login", &admin.username, ADMIN_COOKIE).await;
        for page in ["/", "/account/password"] {
            let page = html(site.get(page, &cookie).await).await;
            match &shown {
                Some(url) => assert_docs_link(&page, url),
                None => assert_no_version(&page),
            }
        }
    }
}

/// An admin with no sign-in shows its version to nobody.
async fn an_open_admin_has_no_docs_link(pool: &Pool) {
    let site = Site {
        app: rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .build(),
        host: "admin.test".into(),
    };
    let res = site.get("/", "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_no_version(&html(res).await);
}

// ---- tenant admin and operator console --------------------------------------

/// Superuser `alice` of both tenants; the tenant admin on `routes`.
async fn tenant_site<DB: TenantDb>(tt: &TwoTenants<DB>, routes: RouteConfig) -> Site {
    for side in [Side::A, Side::B] {
        let pool = tt.pool(side).await.unwrap();
        #[cfg(feature = "totp")]
        {
            // A schema tenant's own role cannot create tables.
            let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
            rustango::admin::totp_store::ensure_table(&ddl)
                .await
                .expect("totp table");
        }
        let seeded = User::objects().filter("username", "alice");
        use rustango::sql::FetcherPool as _;
        if seeded.fetch(&pool).await.unwrap().is_empty() {
            let hash = rustango::auth::passwords::hash(&password()).unwrap();
            let mut user = User::new("alice", hash);
            user.is_superuser = true;
            user.insert(&pool).await.unwrap();
        }
    }
    let app = TenantAdminBuilder::new(
        Arc::clone(tt.pools()),
        tt.registry_url(),
        ChainResolver::new().push(SubdomainResolver::new("localhost")),
    )
    .routes(routes)
    .with_session(secret())
    .build();
    Site {
        app,
        host: tt.host(Side::A).to_owned(),
    }
}

/// The console and an operator who may sign in to it.
async fn console_site<DB: TenantDb>(tt: &TwoTenants<DB>, link: DocsLink) -> (Site, Operator) {
    let registry = tt.registry();
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&registry)
        .await
        .expect("totp table");
    let hash = rustango::auth::passwords::hash(&password()).unwrap();
    let mut op = Operator::new(unique("op"), hash);
    op.insert(&registry).await.expect("seed operator");
    let app = OperatorConsole::new(Arc::clone(tt.pools()), secret())
        .docs_link(link)
        .router();
    let host = "console.test".to_owned();
    (Site { app, host }, op)
}

async fn the_tenant_admin_links_the_docs_after_sign_in<DB: TenantDb>(tt: &TwoTenants<DB>) {
    for (link, shown) in [
        (DocsLink::default(), Some(version_docs())),
        (DocsLink::to("/handbook").unwrap(), Some("/handbook".into())),
        (DocsLink::hidden(), None),
    ] {
        let site = tenant_site(tt, RouteConfig::default().with_docs_link(link)).await;
        assert_no_version(&html(site.get("/login", "").await).await);
        let cookie = site.login("/login", "alice", TENANT_COOKIE).await;
        let page = html(site.get("/admin", &cookie).await).await;
        match &shown {
            Some(url) => assert_docs_link(&page, url),
            None => assert_no_version(&page),
        }
    }
}

async fn the_operator_console_links_the_docs_after_sign_in<DB: TenantDb>(tt: &TwoTenants<DB>) {
    for (link, shown) in [
        (DocsLink::default(), Some(version_docs())),
        (DocsLink::to("/handbook").unwrap(), Some("/handbook".into())),
        (DocsLink::hidden(), None),
    ] {
        let (site, op) = console_site(tt, link).await;
        assert_no_version(&html(site.get("/login", "").await).await);
        let cookie = site.login("/login", &op.username, OP_COOKIE).await;
        for page in ["/", "/audit"] {
            let page = html(site.get(page, &cookie).await).await;
            match &shown {
                Some(url) => assert_docs_link(&page, url),
                None => assert_no_version(&page),
            }
        }
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        the_bare_admin_links_the_docs_after_sign_in,
        an_open_admin_has_no_docs_link,
    ],
}

rustango::two_tenants_test! {
    scenarios: [
        the_tenant_admin_links_the_docs_after_sign_in,
        the_operator_console_links_the_docs_after_sign_in,
    ],
}
