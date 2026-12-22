#![cfg(all(feature = "sqlite", feature = "tenancy"))]
//! The operator console nested under a path prefix keeps its links and
//! redirects under that prefix (#2007).

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request};
use rustango::core::tenant::Org;
use rustango::sql::sqlx;
use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
use rustango::tenancy::provision::Provisioner;
use rustango::tenancy::TenantPools;
use tower::ServiceExt;

const PREFIX: &str = "/ops";

static UNIQ: AtomicU64 = AtomicU64::new(0);

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

struct Booted {
    app: axum::Router,
    username: String,
    slug: String,
    _tmp: tempfile::TempDir,
    _migrations: tempfile::TempDir,
}

async fn boot() -> Booted {
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
    let migrations = tempfile::tempdir().expect("migrations dir");
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools.as_ref(),
        &url,
        migrations.path(),
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");

    let registry = pools.registry_pool();
    let username = unique("op");
    let mut op = rustango::tenancy::Operator::new(
        username.clone(),
        rustango::auth::passwords::hash(&secrets::password("letmein")).unwrap(),
    );
    op.insert(&registry).await.expect("seed operator");

    // A stored logo, so the edit page renders a `/__brand__/` preview.
    let slug = unique("acme");
    let mut org = Org::new(slug.clone());
    org.storage_mode = rustango::core::tenant::StorageMode::Schema;
    org.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
    org.schema_name = Some(slug.clone());
    org.host_pattern = Some(format!("{slug}.example.com"));
    org.logo_path = Some("logo.png".into());
    org.insert(&registry).await.expect("seed org");

    let provisioner = Provisioner::new(pools.clone(), url.clone(), migrations.path()).erased();
    let storage: rustango::storage::BoxedStorage = Arc::new(rustango::storage::LocalStorage::new(
        tmp.path().join("brand"),
    ));
    let console = OperatorConsole::new(pools.clone(), SessionSecret::from_env_or_random())
        .provisioner(provisioner)
        .brand_storage(storage)
        .impersonation(
            SessionSecret::from_env_or_random(),
            "/_impersonation_handoff",
        )
        .router();
    Booted {
        app: axum::Router::new().nest(PREFIX, console),
        username,
        slug,
        _tmp: tmp,
        _migrations: migrations,
    }
}

async fn send(app: &axum::Router, req: Request<Body>) -> axum::response::Response {
    app.clone().oneshot(req).await.unwrap()
}

fn location(resp: &axum::response::Response) -> String {
    resp.headers()
        .get(header::LOCATION)
        .expect("a redirect")
        .to_str()
        .unwrap()
        .to_owned()
}

/// Sign in through the prefixed login form; returns the session cookie
/// and where the login sent the browser.
async fn login(b: &Booted, next: &str) -> (String, String) {
    let resp = send(
        &b.app,
        Request::builder()
            .method("POST")
            .uri(format!("{PREFIX}/login"))
            .header("cookie", "rustango_csrf=t")
            .header("x-csrf-token", "t")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={}&password={pw_letmein}&next={next}",
                b.username,
                pw_letmein = secrets::password("letmein")
            )))
            .unwrap(),
    )
    .await;
    let cookie = resp
        .headers()
        .get("set-cookie")
        .expect("session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (cookie, location(&resp))
}

async fn page(b: &Booted, cookie: &str, path: &str) -> String {
    let resp = send(
        &b.app,
        Request::builder()
            .uri(format!("{PREFIX}{path}"))
            .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(resp.status().is_success(), "{path}: {}", resp.status());
    let html =
        String::from_utf8(to_bytes(resp.into_body(), 1 << 22).await.unwrap().to_vec()).unwrap();
    // Tera escapes `/` inside a value; the browser reads it back.
    html.replace("&#x2F;", "/")
}

/// Every root-relative `href`, `action` and `src` in `html` that does
/// not start with the mount prefix.
fn unprefixed_links(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    for attr in [
        "href=\"",
        "action=\"",
        "src=\"",
        "fetch(\"",
        "EventSource(\"",
    ] {
        for (i, _) in html.match_indices(attr) {
            let value: String = html[i + attr.len()..]
                .chars()
                .take_while(|c| *c != '"')
                .collect();
            if value.starts_with('/') && !value.starts_with("//") {
                let ok = value == PREFIX
                    || value.starts_with(&format!("{PREFIX}/"))
                    || value.starts_with(&format!("{PREFIX}?"));
                if !ok {
                    out.push(format!("{attr}{value}"));
                }
            }
        }
    }
    out
}

#[tokio::test]
async fn an_unauthenticated_request_is_sent_to_the_prefixed_login() {
    let b = boot().await;
    let resp = send(
        &b.app,
        Request::builder()
            .uri(format!("{PREFIX}/orgs"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let loc = location(&resp);
    assert!(loc.starts_with("/ops/login?next="), "{loc}");
}

#[tokio::test]
async fn login_redirects_under_the_prefix() {
    let b = boot().await;
    let (_, loc) = login(&b, "%2Forgs").await;
    assert_eq!(loc, "/ops/orgs");
}

#[tokio::test]
async fn every_page_links_under_the_prefix() {
    let b = boot().await;
    let (cookie, _) = login(&b, "%2F").await;
    let login_page = send(
        &b.app,
        Request::builder()
            .uri(format!("{PREFIX}/login"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let login_html = String::from_utf8(
        to_bytes(login_page.into_body(), 1 << 22)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
    .replace("&#x2F;", "/");
    let mut bad = unprefixed_links(&login_html);
    let slug = b.slug.clone();
    for path in [
        "".to_owned(),
        "/orgs".to_owned(),
        "/operators".to_owned(),
        "/audit".to_owned(),
        "/change-password".to_owned(),
        "/orgs/new".to_owned(),
        "/orgs/provision".to_owned(),
        format!("/orgs/{slug}/edit"),
        format!("/orgs/{slug}/hosts"),
    ] {
        let html = page(&b, &cookie, &path).await;
        let inputs = new_password_inputs(&html);
        if matches!(path.as_str(), "/operators" | "/change-password") && inputs.len() < 2 {
            bad.push(format!("{path}: new-password fields not found"));
        }
        for tag in inputs {
            if !tag.contains(&min_length_attr()) {
                bad.push(format!("{path}: {tag}"));
            }
        }
        // Scripts build their fetch URLs from this.
        if !html.contains(r#"<meta name="console-prefix" content="/ops">"#) {
            bad.push(format!("{path}: no console-prefix meta"));
        }
        bad.extend(
            unprefixed_links(&html)
                .into_iter()
                .map(|l| format!("{path}: {l}")),
        );
    }
    assert!(bad.is_empty(), "root links under {PREFIX}: {bad:#?}");
}

#[tokio::test]
async fn a_form_redirect_stays_under_the_prefix() {
    let b = boot().await;
    let (cookie, _) = login(&b, "%2F").await;
    let resp = send(
        &b.app,
        Request::builder()
            .method("POST")
            .uri(format!("{PREFIX}/orgs/{}/hosts/add", b.slug))
            .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
            .header("x-csrf-token", "t")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("hostname=extra.example.com"))
            .unwrap(),
    )
    .await;
    let loc = location(&resp);
    assert!(
        loc.starts_with(&format!("/ops/orgs/{}/hosts", b.slug)),
        "{loc}"
    );
}

/// Every `<input>` tag in `html` that takes a new account password.
fn new_password_inputs(html: &str) -> Vec<&str> {
    html.split("<input")
        .skip(1)
        .map(|t| &t[..t.find('>').unwrap_or(t.len())])
        .filter(|t| t.contains(r#"autocomplete="new-password""#))
        // A login password, not e.g. a database URL field.
        .filter(|t| {
            t.split(r#"name=""#)
                .nth(1)
                .and_then(|n| n.split('"').next())
                .is_some_and(|n| n.ends_with("password"))
        })
        .collect()
}

/// The `minlength` every new-password field must carry.
fn min_length_attr() -> String {
    format!(
        r#"minlength="{}""#,
        rustango::auth::password_validators::BUILTIN_FORM_MIN_LENGTH
    )
}

/// The console loads the shared theme and the project's override from its
/// own static path, so one stylesheet restyles it like the admin.
#[tokio::test]
async fn the_console_loads_the_shared_theme_and_the_override() {
    rustango::theme::set_css(".console-probe { --rg-r2: 0px; }").unwrap();
    let b = boot().await;
    let req = Request::builder()
        .uri(format!("{PREFIX}/login"))
        .body(Body::empty())
        .unwrap();
    let html = String::from_utf8(
        to_bytes(send(&b.app, req).await.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains(&format!(r#"href="{PREFIX}/__static__/theme.css?v="#)),
        "{html}"
    );
    let at = html
        .find(&format!(
            r#"href="{PREFIX}/__static__/theme-override.css?v="#
        ))
        .expect("override link");
    let start = at + r#"href=""#.len();
    let url = html[start..start + html[start..].find('"').unwrap()].to_owned();
    let resp = send(
        &b.app,
        Request::builder().uri(url).body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let css = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&css[..], b".console-probe { --rg-r2: 0px; }");
    rustango::theme::set_css("").unwrap();
}
