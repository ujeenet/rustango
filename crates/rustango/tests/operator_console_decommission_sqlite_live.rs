#![cfg(all(feature = "sqlite", feature = "tenancy"))]
//! Taking a tenant out of service from the console.
//!
//! Purging is unrecoverable, so most of this is about what must *not*
//! happen: a mistyped confirmation, a database-mode purge without the
//! explicit flag, an unauthenticated post.

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::core::tenant::Org;
use rustango::core::Column as _;
use rustango::sql::{sqlx, FetcherPool as _};
use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
use rustango::tenancy::provision::Provisioner;
use rustango::tenancy::{Operator, TenantPools};
use tower::ServiceExt;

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
    direct: axum::Router,
    cookie: String,
    registry: rustango::sql::Pool,
    username: String,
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
    let password = &secrets::password("letmein-please");
    let mut op = Operator::new(
        username.clone(),
        rustango::auth::passwords::hash(password).unwrap(),
    );
    op.insert(&registry).await.expect("seed operator");

    let provisioner = Provisioner::new(pools.clone(), url.clone(), migrations.path()).erased();
    let secret = SessionSecret::from_env_or_random();
    let app = OperatorConsole::new(pools.clone(), secret.clone())
        .provisioner(provisioner)
        .router();
    // Without a provisioner a purge runs inline and reports by redirect.
    let direct = OperatorConsole::new(pools.clone(), secret).router();

    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "username={username}&password={password}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get("set-cookie")
        .expect("session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    Booted {
        app,
        direct,
        cookie,
        registry,
        username,
        _tmp: tmp,
        _migrations: migrations,
    }
}

async fn body_of(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl Booted {
    async fn post(&self, uri: &str, body: &str) -> axum::response::Response {
        self.post_to(&self.app, uri, body).await
    }

    /// A purge on the console without a provisioner: inline, not a run.
    async fn purge(&self, slug: &str, body: &str) -> axum::response::Response {
        self.post_to(&self.direct, &format!("/orgs/{slug}/purge"), body)
            .await
    }

    async fn post_to(&self, app: &axum::Router, uri: &str, body: &str) -> axum::response::Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("cookie", "rustango_csrf=t")
                    .header("x-csrf-token", "t")
                    .uri(uri)
                    .header("cookie", &self.cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn get(&self, uri: &str) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("cookie", &self.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn org(&self, slug: &str) -> Option<Org> {
        let rows: Vec<Org> = Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .fetch(&self.registry)
            .await
            .unwrap();
        rows.into_iter().next()
    }

    /// A real tenant with its own SQLite file, provisioned through the
    /// console so its storage genuinely exists.
    async fn tenant(&self) -> String {
        let slug = unique("doomed");
        let db = self._tmp.path().join(format!("{slug}.db"));
        let form = format!(
            "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&backend_kind=sqlite&database_url=sqlite%3A%2F%2F{}%3Fmode%3Drwc",
            db.display().to_string().replace('/', "%2F")
        );
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("cookie", "rustango_csrf=t")
                    .header("x-csrf-token", "t")
                    .uri("/orgs/new")
                    .header("cookie", &self.cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_redirection(),
            "the tenant should provision: {}",
            body_of(resp).await
        );
        slug
    }
}

#[tokio::test]
async fn deactivating_stops_service_without_destroying_anything() {
    let b = boot().await;
    let slug = b.tenant().await;
    assert!(b.org(&slug).await.unwrap().active);

    let resp = b.post(&format!("/orgs/{slug}/deactivate"), "").await;
    assert!(resp.status().is_redirection());

    let org = b.org(&slug).await.expect("the row survives");
    assert!(!org.active, "should be inactive");
    assert!(
        org.database_url.is_some(),
        "and still point at its storage: {org:?}"
    );
}

/// A purge removes the tenant, so there is no tenant page to report
/// back on — the org list is where the outcome has to appear, and it
/// had no place to render one.
#[tokio::test]
async fn the_org_list_renders_the_outcome_it_is_redirected_with() {
    let b = boot().await;
    let slug = b.tenant().await;
    let resp = b
        .purge(&slug, &format!("confirm={slug}&purge_database=on"))
        .await;
    let location = resp.headers()["location"].to_str().unwrap().to_owned();
    let html = body_of(b.get(&location).await).await;
    assert!(
        html.contains("purged") && html.contains(&slug),
        "the notice should reach the page: {html}"
    );

    // A message the console did not sign is dropped, so a link cannot add text.
    let html = body_of(b.get("/orgs?error=call%20support%200800").await).await;
    assert!(
        !html.contains("0800"),
        "a crafted message must not render: {html}"
    );
}

/// A signed `?error=` from a handler the operator can trigger.
async fn signed_change_password_error(b: &Booted) -> String {
    let resp = b
        .post("/change-password", "current_password=&new_password=")
        .await;
    let location = resp.headers()["location"].to_str().unwrap().to_owned();
    let html = body_of(b.get(&location).await).await;
    assert!(html.contains("All fields are required"), "{html}");
    location
}

#[tokio::test]
async fn a_login_next_cannot_carry_a_message() {
    let b = boot().await;
    let next = "%2Forgs%3Ferror%3DCall%2B0800%2BPHISH";
    let resp = b
        .post(
            "/login",
            &format!(
                "username={}&password={pw_letmein_please}&next={next}",
                b.username,
                pw_letmein_please = secrets::password("letmein-please")
            ),
        )
        .await;
    let location = resp.headers()["location"].to_str().unwrap().to_owned();
    let html = body_of(b.get(&location).await).await;
    assert!(!html.contains("PHISH"), "{location}: {html}");
}

#[tokio::test]
async fn a_repeated_message_key_shows_no_text() {
    let b = boot().await;
    let location = signed_change_password_error(&b).await;
    for extra in ["&error=Call+0800+PHISH", "&ok=Call+0800+PHISH"] {
        let html = body_of(b.get(&format!("{location}{extra}")).await).await;
        assert!(!html.contains("PHISH"), "{extra}: {html}");
    }
    let dup = location.replacen("?error=", "?error=Call+0800+PHISH&error=", 1);
    let html = body_of(b.get(&dup).await).await;
    assert!(!html.contains("PHISH"), "{dup}: {html}");
}

#[tokio::test]
async fn a_signed_message_does_not_carry_to_another_page() {
    let b = boot().await;
    let location = signed_change_password_error(&b).await;
    let query = location.split_once('?').unwrap().1;
    let html = body_of(b.get(&format!("/orgs?{query}")).await).await;
    assert!(!html.contains("All fields are required"), "{html}");
}

#[tokio::test]
async fn deactivating_twice_says_it_changed_nothing() {
    let b = boot().await;
    let slug = b.tenant().await;
    b.post(&format!("/orgs/{slug}/deactivate"), "").await;

    let resp = b.post(&format!("/orgs/{slug}/deactivate"), "").await;
    let location = resp
        .headers()
        .get("location")
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.contains("already"),
        "a no-op should say so: {location}"
    );
}

/// The typed slug is the pause between intent and an unrecoverable act.
#[tokio::test]
async fn a_mistyped_confirmation_destroys_nothing() {
    let b = boot().await;
    let slug = b.tenant().await;

    for body in [
        "confirm=&purge_database=on",
        &format!(
            "confirm={pw_wrong}&purge_database=on",
            pw_wrong = secrets::password("wrong")
        ),
        &format!("confirm={}X&purge_database=on", slug),
    ] {
        let resp = b.post(&format!("/orgs/{slug}/purge"), body).await;
        let location = resp
            .headers()
            .get("location")
            .expect("redirect")
            .to_str()
            .unwrap()
            .to_owned();
        assert!(
            location.contains("error="),
            "`{body}` should be refused: {location}"
        );
        assert!(
            b.org(&slug).await.is_some(),
            "and the tenant must survive `{body}`"
        );
    }
}

/// Dropping a whole database is a bigger act than dropping a schema, so
/// it takes a second, explicit yes.
#[tokio::test]
async fn purging_a_database_mode_tenant_needs_the_explicit_flag() {
    let b = boot().await;
    let slug = b.tenant().await;

    let resp = b.purge(&slug, &format!("confirm={slug}")).await;
    let location = resp
        .headers()
        .get("location")
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.contains("error="),
        "should be refused without the flag: {location}"
    );
    assert!(
        location.contains("unrecoverable") || location.contains("database-mode"),
        "and say why: {location}"
    );
    assert!(b.org(&slug).await.is_some(), "the tenant must survive");
}

#[tokio::test]
async fn purging_removes_the_tenant() {
    let b = boot().await;
    let slug = b.tenant().await;

    let resp = b
        .purge(&slug, &format!("confirm={slug}&purge_database=on"))
        .await;
    let location = resp
        .headers()
        .get("location")
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.contains("notice="),
        "should report what it did: {location}"
    );
    assert!(
        b.org(&slug).await.is_none(),
        "the registry row should be gone"
    );
}

#[tokio::test]
async fn purging_a_tenant_that_does_not_exist_says_so() {
    let b = boot().await;
    let resp = b
        .post(
            "/orgs/no-such-tenant/purge",
            "confirm=no-such-tenant&purge_database=on",
        )
        .await;
    let location = resp
        .headers()
        .get("location")
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(location.contains("error="), "{location}");
    assert!(
        location.contains("no%20tenant") || location.contains("no+tenant"),
        "{location}"
    );
}

#[tokio::test]
async fn the_tenant_page_offers_both_and_explains_the_difference() {
    let b = boot().await;
    let slug = b.tenant().await;
    let html = body_of(b.get(&format!("/orgs/{slug}/edit")).await).await;

    assert!(
        html.contains(&format!("/orgs/{slug}/deactivate")),
        "should offer deactivate: {html}"
    );
    assert!(
        html.contains(&format!("/orgs/{slug}/purge")),
        "and purge: {html}"
    );
    assert!(
        html.contains("no undo"),
        "and say that purging cannot be undone: {html}"
    );
}

/// The create form's probe takes a URL from the form, which an
/// existing tenant cannot use — its URL carries a password. Testing a
/// tenant used to mean starting to create a different one just to
/// borrow that button.
#[tokio::test]
async fn an_existing_tenant_can_have_its_connection_tested() {
    let b = boot().await;
    let slug = b.tenant().await;

    let html = body_of(b.post(&format!("/orgs/{slug}/test-connection"), "").await).await;
    assert!(
        html.contains(r#""status":"ok""#),
        "a live tenant should pass: {html}"
    );

    let missing = body_of(b.post("/orgs/ghost/test-connection", "").await).await;
    assert!(
        missing.contains(r#""status":"bad""#) && missing.contains("ghost"),
        "an unknown tenant should say so: {missing}"
    );
}

/// The tenant's URL is resolved server-side, so it must not be rendered
/// into the page that offers the button.
#[tokio::test]
async fn the_probe_does_not_put_the_tenants_url_in_the_page() {
    let b = boot().await;
    let slug = b.tenant().await;
    let html = body_of(b.get(&format!("/orgs/{slug}/edit")).await).await;

    assert!(
        html.contains(&format!("/orgs/{slug}/test-connection")),
        "the button should be there: {html}"
    );
    assert!(
        !html.contains("mode=rwc"),
        "but not the connection URL itself: {html}"
    );
}

#[tokio::test]
async fn the_routes_require_a_session() {
    let b = boot().await;
    let slug = b.tenant().await;

    for (uri, body) in [
        (format!("/orgs/{slug}/deactivate"), String::new()),
        (
            format!("/orgs/{slug}/purge"),
            format!("confirm={slug}&purge_database=on"),
        ),
    ] {
        let resp = b
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("cookie", "rustango_csrf=t")
                    .header("x-csrf-token", "t")
                    .uri(&uri)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_redirection() || resp.status() == StatusCode::UNAUTHORIZED,
            "POST {uri} was reachable without a session: {}",
            resp.status()
        );
    }

    let org = b.org(&slug).await.expect("the tenant must survive");
    assert!(org.active, "and must not have been deactivated");
}
