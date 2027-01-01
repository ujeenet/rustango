#![cfg(all(feature = "sqlite", feature = "tenancy"))]
//! Creating a tenant from the operator console, end to end
//! through the real router.
//!
//! SQLite, because the console is tri-dialect and this needs no server.

#[path = "support/field_text.rs"]
mod field_text;

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use rustango::auth::passwords;
use rustango::migrate::{file, DataOp, Migration, Operation};
use rustango::tenancy::provision_store::ProvisioningRun;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};
use tokio::sync::{Notify, RwLock};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::core::tenant::{BackendKind, Org};
use rustango::sql::{sqlx, FetcherPool as _, SqlitePool};
use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
use rustango::tenancy::provision::{
    BoxFuture, ProvisionOutcome, ProvisionRequest, Provisioner, TenantProvisioner,
};
use rustango::tenancy::{manage, Operator, TenantPools};
use tower::ServiceExt;

static UNIQ: AtomicU64 = AtomicU64::new(0);

/// Hyphens, not underscores.
///
/// A slug becomes a hostname label, where `_` is illegal — and the
/// engine now enforces that. This helper produced `acme12345_0`, so
/// tightening the rule turned every test slug invalid. The rule is
/// right; the generator was wrong.
fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

/// `RUSTANGO_PROVISION_FAIL_AT` is process-global: every booted test reads
/// it, so they share this lock and the one test that sets it takes it alone.
static FAIL_AT: RwLock<()> = RwLock::const_new(());

type Wrap = Box<dyn FnOnce(Arc<dyn TenantProvisioner>) -> Arc<dyn TenantProvisioner>>;

struct Booted {
    env: Option<tokio::sync::RwLockReadGuard<'static, ()>>,
    app: axum::Router,
    cookie: String,
    pools: Arc<TenantPools<sqlx::Sqlite>>,
    registry_url: String,
    _tmp: tempfile::TempDir,
    _migrations: tempfile::TempDir,
}

async fn boot() -> Booted {
    boot_with(None).await
}

/// `provisioner_url`: the registry URL the provisioner is told, if not the pool's.
async fn boot_with(provisioner_url: Option<&str>) -> Booted {
    boot_wrapped(provisioner_url, Box::new(|p| p)).await
}

/// [`boot_with`], with the console's provisioner passed through `wrap`.
async fn boot_wrapped(provisioner_url: Option<&str>, wrap: Wrap) -> Booted {
    let env = Some(FAIL_AT.read().await);
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = SqlitePool::connect(&url).await.expect("connect");
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
    let migrations = tempfile::tempdir().expect("migrations dir");

    // Registry tables through the generated chain, as production does.
    let mut buf: Vec<u8> = Vec::new();
    manage::run_with_writer(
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
    let password = &secrets::password("letmein");
    let mut op = Operator::new(username.clone(), passwords::hash(password).unwrap());
    op.insert(&registry).await.expect("seed operator");

    let told = provisioner_url.map_or_else(|| url.clone(), ToOwned::to_owned);
    let provisioner = wrap(Provisioner::new(pools.clone(), told, migrations.path()).erased());
    let app = OperatorConsole::new(pools.clone(), SessionSecret::from_env_or_random())
        .provisioner(provisioner)
        .router();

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
    assert!(
        login.status().is_redirection(),
        "login should redirect, got {}",
        login.status()
    );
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
        env,
        app,
        cookie,
        pools,
        registry_url: url,
        _tmp: tmp,
        _migrations: migrations,
    }
}

/// Percent-encode a form value.
use rustango::http::url_codec::url_encode as form_encode;

async fn body_of(resp: axum::response::Response) -> String {
    String::from_utf8_lossy(&to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap())
        .into_owned()
}

#[tokio::test]
async fn the_create_form_renders_for_an_authenticated_operator() {
    let b = boot().await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(html.contains("name=\"slug\""), "no slug field: {html}");
    assert!(html.contains("Test connection"), "no probe button");
    let org = <Org as rustango::core::Model>::SCHEMA;
    for field in [
        "slug",
        "display_name",
        "host_pattern",
        "path_prefix",
        "port",
    ] {
        field_text::assert_shows(&html, org, field, field);
    }
    // Schema mode is Postgres-only; a SQLite registry must not offer
    // a choice that can only fail.
    assert!(
        !html.contains("value=\"schema\""),
        "schema mode offered on a sqlite registry"
    );
}

/// The tenant list links to the create page.
///
/// This shipped without a link first: the route and the template
/// existed, and the only way to reach them was typing the URL. A page
/// nothing navigates to is not a feature, so the link is pinned here
/// rather than left to survive on someone remembering it.
#[tokio::test]
async fn the_org_list_links_to_the_create_page() {
    let b = boot().await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/orgs")
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(
        html.contains("href=\"/orgs/new\""),
        "no link to the create page: {html}"
    );
    assert!(html.contains("New tenant"), "the link has no label");
}

/// And it is absent when provisioning is off, so a console that
/// cannot create tenants does not advertise a 404.
#[tokio::test]
async fn the_org_list_hides_the_link_without_a_provisioner() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = SqlitePool::connect(&url).await.expect("connect");
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
    let migrations = tempfile::tempdir().expect("migrations dir");
    let mut buf: Vec<u8> = Vec::new();
    manage::run_with_writer(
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
    let mut op = Operator::new(
        username.clone(),
        passwords::hash(&secrets::password("letmein")).unwrap(),
    );
    op.insert(&registry).await.expect("seed operator");

    let app = OperatorConsole::new(pools.clone(), SessionSecret::from_env_or_random()).router();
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
                    "username={username}&password={pw_letmein}",
                    pw_letmein = secrets::password("letmein")
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get("set-cookie")
        .expect("cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/orgs")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_of(resp).await;
    assert!(
        !html.contains("href=\"/orgs/new\""),
        "a console without a provisioner must not link to a 404"
    );
}

/// Unauthenticated requests never reach the form.
#[tokio::test]
async fn the_create_routes_require_a_session() {
    let b = boot().await;
    for (method, uri) in [("GET", "/orgs/new"), ("POST", "/orgs/new")] {
        let resp = b
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    // A valid CSRF pair, so the session gate is what refuses.
                    .header("cookie", "rustango_csrf=t")
                    .header("x-csrf-token", "t")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_redirection() || resp.status() == StatusCode::UNAUTHORIZED,
            "{method} {uri} was reachable without a session: {}",
            resp.status()
        );
    }
}

/// A reference resolving to a bare secret: the probe names the
/// reference and never echoes the resolved value.
#[tokio::test]
async fn test_connection_never_echoes_a_resolved_secret() {
    let b = boot().await;
    env::set_var("RUSTANGO_OC_PROBE_LEAK", "hunter2-leak");
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/test-connection")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "database_url=env%3A%2F%2FRUSTANGO_OC_PROBE_LEAK",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_of(resp).await;
    assert!(html.contains(r#""status":"bad""#), "{html}");
    assert!(
        !html.contains(&secrets::password("hunter2")),
        "resolved secret echoed: {html}"
    );
}

/// A reason the operator can act on is shown for a typed URL too.
#[tokio::test]
async fn test_connection_says_the_name_is_taken() {
    let b = boot().await;
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = "taken".into();
        o.path_prefix = Some("/taken".into());
    });
    org.insert(&b.pools.registry_pool()).await.unwrap();
    let url = format!("sqlite://{}/new.db?mode=rwc", b._tmp.path().display());
    let form = format!(
        "slug=fresh&display_name=Fresh&path_prefix=%2Ftaken&database_url={}",
        form_encode(&url)
    );
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/test-connection")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_of(resp).await;
    assert!(html.contains("path prefix `/taken`"), "{html}");
}

/// A bare GET of a form's route lands on the page the form is on.
#[tokio::test]
async fn a_get_of_a_form_route_lands_on_its_page() {
    let b = boot().await;
    for (route, page) in [
        ("/orgs/migrate", "/orgs"),
        ("/orgs/provision/7/resume", "/orgs/provision/7"),
        ("/orgs/acme/hosts/add", "/orgs/acme/hosts"),
        ("/orgs/acme/migrate", "/orgs/acme/edit"),
        ("/operators/3/active", "/operators"),
    ] {
        let req = Request::builder().uri(route).header("cookie", &b.cookie);
        let resp = b.app.clone().oneshot(req.body(Body::empty()).unwrap());
        let resp = resp.await.unwrap();
        assert_eq!(resp.headers()["location"], page, "{route}");
    }
}

/// The probe reports the taxonomy, writes nothing, and does not leak
/// the password back into the page.
#[tokio::test]
async fn test_connection_reports_why_and_creates_nothing() {
    let b = boot().await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/test-connection")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "database_url=postgres%3A%2F%2Fu%3Ahunter2%40127.0.0.1%3A59417%2Fnope",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(
        html.contains(r#""status":"bad""#),
        "an unusable URL should report as bad: {html}"
    );
    // The endpoint is echoed so the operator can see *what* was tried,
    // and the password is not.
    assert!(html.contains("127.0.0.1:59417"), "should name the endpoint");
    assert!(
        !html.contains(&secrets::password("hunter2")),
        "password leaked into the page"
    );
    // The fault taxonomy itself (unreachable / auth / no-such-database
    // / wrong-server) is covered per dialect in `preflight_live`. This
    // build has no `postgres` feature, so a `postgres://` URL is
    // refused at the feature check rather than at connect — asserting
    // a specific fault here would be asserting the build's feature
    // set, not the console's behaviour.

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(orgs.is_empty(), "a probe must not create a tenant");
}

/// The probe has to answer the question the submit will answer, and
/// the registry's own database is the case where reachability and
/// usability disagree.
///
/// It is reachable, and the role *can* create tables in it, so the
/// probe reported "This role can create tables, so migrations will
/// run" — its most confident wording — for the one target
/// provisioning refuses outright. An operator who tests before
/// submitting was told the mistake was fine.
#[tokio::test]
async fn the_probe_refuses_the_registry_instead_of_blessing_it() {
    let b = boot().await;
    let registry_url = b.registry_url.clone();

    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/test-connection")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "database_url={}",
                    form_encode(&registry_url)
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(
        html.contains(r#""status":"bad""#),
        "the registry's own database must not probe as usable: {html}"
    );
    assert!(
        html.contains("registry"),
        "should say why it is refused: {html}"
    );
    assert!(
        !html.contains("migrations will run"),
        "the success wording must not appear: {html}"
    );
}

/// A provisioner told a secret reference still knows its pool's file.
#[tokio::test]
async fn the_probe_refuses_the_registry_pool_when_its_url_is_a_reference() {
    let b = boot_with(Some("env://REGISTRY_DATABASE_URL")).await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/test-connection")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "database_url={}",
                    form_encode(&b.registry_url)
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_of(resp).await;
    assert!(html.contains(r#""status":"bad""#), "{html}");
    assert!(!html.contains("migrations will run"), "{html}");
}

/// The whole path: submit the form, get redirected to the run, and
/// find the tenant live.
#[tokio::test]
async fn submitting_the_form_provisions_a_tenant_and_redirects_to_its_run() {
    let b = boot().await;
    let tenant_db = b._tmp.path().join("acme.db");
    let slug = unique("acme");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );

    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(
        resp.status().is_redirection(),
        "expected a redirect to the run, got {} — body: {}",
        resp.status(),
        body_of(resp).await
    );
    let location = resp
        .headers()
        .get("location")
        .expect("redirect target")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.starts_with("provision/"),
        "should land on the run: {location}"
    );

    // The tenant exists and is live — activation is the last step.
    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].slug, slug);
    assert!(orgs[0].active, "a successful run ends with the tenant live");

    // The run view renders its step log.
    let run_uri = format!("/orgs/{location}");
    let view = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&run_uri)
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(view.status(), StatusCode::OK);
    let html = body_of(view).await;
    for step in ["validate", "check_connection", "register_org", "activate"] {
        assert!(html.contains(step), "run view missing `{step}`: {html}");
    }
    assert!(html.contains("succeeded"), "run should read as succeeded");
}

/// A double click on a name-only form makes one tenant, and both answers
/// lead to its run.
#[tokio::test]
async fn one_form_sent_twice_makes_one_tenant() {
    env::set_var("RUSTANGO_APEX_DOMAIN", "localhost");
    let b = boot().await;
    let registry = b.pools.registry_pool();
    let spec = rustango::tenancy::DbServerSpec::default()
        .with_name("files".into())
        .with_backend(BackendKind::Sqlite)
        .with_active(true)
        .with_sqlite_dir(Some(b._tmp.path().display().to_string()));
    rustango::tenancy::db_server::add(&registry, &spec, None)
        .await
        .unwrap();
    let request = |method: &str, body: String| {
        Request::builder()
            .method(method)
            .header("cookie", format!("rustango_csrf=t; {}", b.cookie))
            .header("x-csrf-token", "t")
            .uri("/orgs/new")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let page = body_of(
        b.app
            .clone()
            .oneshot(request("GET", String::new()))
            .await
            .unwrap(),
    )
    .await;
    let token = page
        .split_once("name=\"form_token\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(t, _)| t.to_owned())
        .unwrap_or_default();
    let form = format!(
        "display_name=Twice+Sent&storage_mode=database&database_source=server&form_token={token}"
    );
    let send = || b.app.clone().oneshot(request("POST", form.clone()));
    let (first, second) = tokio::join!(send(), send());
    let third = send().await;
    let mut runs = Vec::new();
    for resp in [first, second, third] {
        let resp = resp.unwrap();
        assert!(resp.status().is_redirection(), "{}", resp.status());
        runs.push(resp.headers()["location"].clone());
    }
    assert!(runs.iter().all(|r| *r == runs[0]), "{runs:?}");
    let orgs: Vec<Org> = Org::objects().fetch(&registry).await.unwrap();
    assert_eq!(orgs.len(), 1, "a second tenant");
    assert!(!token.is_empty(), "the form holds no token");
}

/// A bad submission comes back as the form with the reason, not a 500
/// and not a half-made tenant.
#[tokio::test]
async fn a_bad_submission_re_renders_the_form_with_the_reason() {
    let b = boot().await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                // A slug that is not a legal hostname label. Was
                // "database mode with no URL", which is no longer an
                // error — the console derives one from the registry
                // now, which is the whole point of that change.
                .body(Body::from("slug=Not_A_Slug&storage_mode=database"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK, "re-render, not a redirect");
    let html = body_of(resp).await;
    assert!(
        html.contains("lowercase letters, digits and hyphens"),
        "should say what is wrong: {html}"
    );
    assert!(
        html.contains("value=\"Not_A_Slug\""),
        "the operator's input should survive the round-trip"
    );

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(orgs.is_empty(), "nothing should have been created");
}

/// The stream replays a finished run and **terminates**. A stream that
/// never closes is a connection leak and leaves the browser unable to
/// tell it is watching something already over.
#[tokio::test]
async fn the_stream_replays_a_finished_run_and_then_ends() {
    let b = boot().await;
    let tenant_db = b._tmp.path().join("streamed.db");
    let slug = unique("streamed");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );
    let created = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = created
        .headers()
        .get("location")
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_owned();

    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/orgs/{location}/stream"))
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );

    // Collecting the body to completion only returns if the stream
    // actually ends — which is the assertion.
    let body = tokio::time::timeout(Duration::from_secs(20), body_of(resp))
        .await
        .expect("the stream must terminate on a finished run");

    assert!(body.contains("event: step"), "no step events: {body}");
    assert!(body.contains("event: done"), "stream did not signal done");
    // Every event carries its `seq` as the SSE id — that is what
    // `Last-Event-ID` resumes from.
    assert!(body.contains("id: 1"), "events must be addressable: {body}");
    assert!(body.contains("activate"), "the last step should be there");
}

/// `?after=` skips what the page already rendered, so a reload does
/// not duplicate the log.
#[tokio::test]
async fn the_stream_resumes_from_a_given_seq() {
    let b = boot().await;
    let tenant_db = b._tmp.path().join("resume.db");
    let slug = unique("resume");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );
    let created = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = created
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/orgs/{location}/stream?after=3"))
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), body_of(resp))
        .await
        .expect("stream terminates");

    // Parse the ids rather than substring-matching them: `id: 1` is a
    // prefix of `id: 14`, so a `contains` check passes on a stream
    // that did replay the beginning. (It did here, and the assertion
    // said the opposite of what it meant.)
    let ids: Vec<i64> = body
        .lines()
        .filter_map(|l| l.strip_prefix("id: "))
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    assert!(!ids.is_empty(), "no events at all: {body}");
    assert_eq!(
        ids.iter().min().copied(),
        Some(4),
        "resume must start after the given seq, got {ids:?}"
    );
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "events must arrive in order: {ids:?}"
    );
}

/// Without a provisioner the routes are simply absent — the console
/// built the old way cannot create tenants at all.
/// A run reachable only by its id would be reachable only from the
/// redirect that created it, so the index must list it.
#[tokio::test]
async fn the_run_index_lists_runs_and_links_to_each() {
    let b = boot().await;
    let tenant_db = b._tmp.path().join("indexed.db");
    let slug = unique("indexed");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );
    let created = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let run_path = created
        .headers()
        .get("location")
        .expect("a run to watch")
        .to_str()
        .unwrap()
        .to_owned();
    // The redirect is relative (`provision/<id>`); the index links with
    // a leading slash, so compare on the id.
    let run_id = run_path.rsplit('/').next().unwrap().to_owned();

    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/orgs/provision")
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(
        html.contains(&slug),
        "the run's tenant should appear: {html}"
    );
    assert!(
        html.contains(&format!("/orgs/provision/{run_id}")),
        "and link to the run itself: {html}"
    );
    assert!(html.contains("succeeded"), "with its outcome: {html}");
}

/// The index is where somebody looks for a run that went wrong, so the
/// reason has to be on it rather than one click away.
#[tokio::test]
async fn the_run_index_shows_why_a_run_failed() {
    let b = boot().await;
    let slug = unique("doomed");
    // Schema mode on SQLite is refused — a real failure, recorded as a
    // run, with a message worth surfacing.
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&host_pattern={slug}.localhost&storage_mode=schema&backend_kind=sqlite"
    );
    b.app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();

    let html = body_of(
        b.app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/orgs/provision")
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    // Either the run was recorded and shows as failed, or it was
    // refused before a run opened — in which case the index is
    // legitimately empty. Both are correct; what must not happen is a
    // run listed with no explanation.
    if html.contains(&slug) {
        assert!(
            html.contains("failed"),
            "a listed run that failed must say so: {html}"
        );
    }
}

/// `Paginator::get_page` clamps, so page 3 of a one-page list renders
/// page 1 rather than stranding the operator on an empty page.
#[tokio::test]
async fn a_run_page_past_the_end_clamps_to_real_data() {
    let b = boot().await;
    let slug = unique("clamped");
    let tenant_db = b._tmp.path().join("clamped.db");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );
    b.app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();

    let html = body_of(
        b.app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/orgs/provision?page=3")
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(
        html.contains(&slug),
        "should clamp to the page that has the run: {html}"
    );
    assert!(
        !html.contains("No tenant has been provisioned"),
        "and must not claim nothing ever happened: {html}"
    );
}

/// Same overflow as the audit page: the multiply panicked the worker.
#[tokio::test]
async fn an_absurd_run_page_number_does_not_overflow_the_offset() {
    let b = boot().await;
    for page in ["1000000000000000000", "9223372036854775807"] {
        let resp = b
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/orgs/provision?page={page}"))
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "page={page} should render an empty page, not fail"
        );
    }
}

#[tokio::test]
async fn the_run_index_requires_a_session() {
    let b = boot().await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/orgs/provision")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status().is_redirection() || resp.status() == StatusCode::UNAUTHORIZED,
        "the index was reachable without a session: {}",
        resp.status()
    );
}

/// The org list is the only page that links to the index, so without
/// that link it is reachable by typing a URL and nothing else.
#[tokio::test]
async fn the_org_list_links_to_the_run_index() {
    let b = boot().await;
    let html = body_of(
        b.app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/orgs")
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(
        html.contains("/orgs/provision"),
        "the org list should link to the run history: {html}"
    );
}

#[tokio::test]
async fn the_routes_do_not_exist_without_a_provisioner() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = SqlitePool::connect(&url).await.expect("connect");
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
    let app = OperatorConsole::new(pools.clone(), SessionSecret::from_env_or_random()).router();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/orgs/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "provisioning must be opt-in"
    );
}

/// **The test that was missing.**
///
/// Everything above drives a router the *test* constructs. That proves
/// the handlers work and proves nothing about whether the framework
/// ever builds one — which is exactly how this shipped with
/// the provisioning router written, exported, documented, and
/// called by nobody.
///
/// So: go through `server::Builder`, the thing `Cli::tenancy()`
/// actually uses, and assert the routes exist on *its* output.
mod through_the_builder {
    use super::{body_of, unique};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use rustango::server::Builder;
    use rustango::sql::SqlitePool;
    use tower::ServiceExt;

    async fn registry() -> (SqlitePool, String, tempfile::TempDir) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = SqlitePool::connect(&url).await.expect("connect");
        // A readable registry: an unread one answers 503 on every unserved path.
        let pools = rustango::tenancy::TenantPools::<sqlx::Sqlite>::new(pool.clone());
        let migrations = tempfile::tempdir().expect("migrations dir");
        rustango::tenancy::manage::run_with_writer(
            &pools,
            &url,
            migrations.path(),
            vec!["migrate-registry".to_owned()],
            &mut Vec::new(),
        )
        .await
        .expect("migrate-registry");
        (pool, url, tmp)
    }

    /// A route that exists answers *something* — 200, a redirect to
    /// login, whatever. A route that was never mounted 404s. That is
    /// the whole distinction being pinned, and it needs no session.
    async fn probes_as_mounted(app: &axum::Router, uri: &str) -> bool {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.status() != StatusCode::NOT_FOUND
    }

    #[tokio::test]
    async fn with_tenant_provisioning_mounts_the_create_routes() {
        let (pool, url, tmp) = registry().await;
        let migrations = tempfile::tempdir().expect("migrations");
        let app = Builder::from_pool(pool, url, "localhost")
            .with_tenant_provisioning(migrations.path())
            .into_router()
            .await
            .expect("assemble");

        assert!(
            probes_as_mounted(&app, "/orgs/new").await,
            "`with_tenant_provisioning` did not reach the console"
        );
        assert!(probes_as_mounted(&app, "/orgs/provision/1").await);
        let _ = (tmp, unique("x"));
    }

    /// And the default really is off — so the opt-in means something.
    #[tokio::test]
    async fn without_it_the_create_routes_are_absent() {
        let (pool, url, tmp) = registry().await;
        let app = Builder::from_pool(pool, url, "localhost")
            .into_router()
            .await
            .expect("assemble");

        assert!(
            !probes_as_mounted(&app, "/orgs/new").await,
            "provisioning must be opt-in, not on by default"
        );
        // The console itself is still there — this is about one
        // capability, not the whole surface.
        assert!(probes_as_mounted(&app, "/orgs").await);
        let _ = tmp;
    }

    /// The link the operator clicks comes from the Builder's console
    /// too, not just from a hand-built one.
    #[tokio::test]
    async fn the_builders_console_links_to_the_create_page() {
        let (pool, url, tmp) = registry().await;
        let migrations = tempfile::tempdir().expect("migrations");
        let app = Builder::from_pool(pool, url, "localhost")
            .with_tenant_provisioning(migrations.path())
            .into_router()
            .await
            .expect("assemble");

        // Unauthenticated, so this is the login redirect — the point
        // is only that the route resolves through the Builder's
        // console. The rendered link is asserted in
        // `the_org_list_links_to_the_create_page`.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/orgs")
                    .header("host", "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
        let _ = (body_of(resp).await, tmp);
    }
}

/// Drop a registry table under the console, so its queries fail in the driver.
async fn drop_registry_table(b: &Booted, table: &str) {
    let raw = SqlitePool::connect(&b.registry_url).await.unwrap();
    rustango::testkit::sql::query(&format!("DROP TABLE {table}"))
        .execute(&raw)
        .await
        .unwrap();
}

/// A provision that fails in the driver re-renders the form
/// without the driver text.
#[tokio::test]
async fn a_failed_create_withholds_the_driver_text() {
    let b = boot().await;
    drop_registry_table(&b, "rustango_orgs").await;
    let tenant_db = b._tmp.path().join("broken.db");
    let form = format!(
        "slug={}&host_pattern=broken.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        unique("broken"),
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_of(resp).await;
    assert!(
        !html.contains("no such table"),
        "driver text leaked: {html}"
    );
    assert!(html.contains("Could not create the tenant"), "{html}");

    // The run's stored log says the step failed, not why.
    for uri in ["/orgs/provision/1", "/orgs/provision/1/stream"] {
        let resp = b
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = tokio::time::timeout(Duration::from_secs(20), body_of(resp))
            .await
            .expect("the run is finished");
        assert!(!body.contains("no such table"), "{uri} leaked: {body}");
        assert!(body.contains("Step failed"), "{uri}: {body}");
    }
}

/// A stream whose store read fails sends an opaque `error` event.
#[tokio::test]
async fn a_failed_stream_read_withholds_the_driver_text() {
    let b = boot().await;
    drop_registry_table(&b, "rustango_provisioning_events").await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/orgs/provision/1/stream")
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), body_of(resp))
        .await
        .expect("the stream ends on an error");
    assert!(body.contains("event: error"), "{body}");
    assert!(
        !body.contains("no such table"),
        "driver text leaked: {body}"
    );
    assert!(body.contains("Could not read the run"), "{body}");
}

/// A migration that fails in the driver shows no driver text in
/// the run log, on the run page or in the stream.
#[tokio::test]
async fn a_failed_migration_withholds_the_driver_text() {
    let b = boot().await;
    let boom = Migration {
        name: "0001_boom".into(),
        created_at: "2026-10-07T00:00:00Z".into(),
        prev: None,
        atomic: true,
        scope: Default::default(),
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: Default::default(),
        forward: vec![Operation::Data(DataOp {
            sql: "SELECT * FROM boom_missing_tbl".into(),
            reverse_sql: None,
            reversible: false,
        })],
    };
    file::write(&b._migrations.path().join("0001_boom.json"), &boom).unwrap();

    let tenant_db = b._tmp.path().join("boom.db");
    let form = format!(
        "slug={}&host_pattern=boom.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        unique("boom"),
        form_encode(&format!("sqlite://{}?mode=rwc", tenant_db.display()))
    );
    let created = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = created
        .headers()
        .get("location")
        .expect("redirect to the run")
        .to_str()
        .unwrap()
        .to_owned();

    for uri in [
        format!("/orgs/{location}"),
        format!("/orgs/{location}/stream"),
    ] {
        let resp = b
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = tokio::time::timeout(Duration::from_secs(20), body_of(resp))
            .await
            .expect("the run is finished");
        assert!(body.contains("0001_boom failed"), "{uri}: {body}");
        assert!(!body.contains("boom_missing_tbl"), "{uri} leaked: {body}");
    }
}

/// A failed connection check shows the advice, not the driver's words.
#[tokio::test]
async fn a_failed_connection_check_withholds_the_driver_text() {
    let b = boot().await;
    let missing = b._tmp.path().join("no-such-dir").join("x.db");
    let form = format!(
        "slug={}&host_pattern=unreachable.localhost&storage_mode=database&backend_kind=sqlite&database_url={}",
        unique("unreachable"),
        form_encode(&format!("sqlite://{}?mode=ro", missing.display()))
    );
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/orgs/new")
                .header("cookie", &b.cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    let form_html = body_of(resp).await;
    let run_html = body_of(
        b.app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/orgs/provision/1")
                    .header("cookie", &b.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    for (page, html) in [("form", &form_html), ("run", &run_html)] {
        assert!(html.contains("(tried "), "{page} lost the advice: {html}");
        assert!(!html.contains("driver said"), "{page} leaked: {html}");
        assert!(!html.contains("unable to open"), "{page} leaked: {html}");
    }
}

/// A run stream ends when its session does, not after 30 minutes.
#[tokio::test]
async fn the_stream_ends_when_the_session_does() {
    let b = boot().await;
    let registry = b.pools.registry_pool();
    let run = rustango::tenancy::provision_store::open_run(
        &registry,
        &unique("unfinished"),
        "database",
        "sqlite",
        None,
        None,
        None,
    )
    .await
    .expect("open run");
    let id = run.id.get().copied().unwrap();
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/orgs/provision/{id}/stream"))
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let logout = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/logout")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(logout.status().is_redirection(), "{}", logout.status());

    let body = tokio::time::timeout(Duration::from_secs(10), body_of(resp))
        .await
        .expect("the stream must end with the session");
    assert!(body.contains("session ended"), "{body}");
}

/// A failed session lookup skips a poll; it does not end the stream.
#[tokio::test]
async fn a_registry_blip_does_not_end_the_stream() {
    use rustango::sql::raw_execute_pool;
    use rustango::tenancy::provision_store::{finish_run_text, open_run, RunState};
    let b = boot().await;
    let registry = b.pools.registry_pool();
    let run = open_run(
        &registry,
        &unique("blip"),
        "database",
        "sqlite",
        None,
        None,
        None,
    )
    .await
    .expect("open run");
    let id = run.id.get().copied().unwrap();
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/orgs/provision/{id}/stream"))
                .header("cookie", &b.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // Hide the operators table, so the per-poll session lookup errors.
    raw_execute_pool(
        "ALTER TABLE rustango_operators RENAME TO blip_operators",
        vec![],
        &registry,
    )
    .await
    .unwrap();
    let body = tokio::spawn(body_of(resp));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    finish_run_text(&registry, id, RunState::Succeeded, None)
        .await
        .unwrap();
    raw_execute_pool(
        "ALTER TABLE blip_operators RENAME TO rustango_operators",
        vec![],
        &registry,
    )
    .await
    .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(10), body)
        .await
        .expect("the stream must end with the run")
        .unwrap();
    assert!(!body.contains("session ended"), "{body}");
    assert!(body.contains("event: done"), "{body}");
}

/// One request through the app: (status, `location`, body).
async fn send(b: &Booted, method: &str, uri: &str, form: &str) -> (StatusCode, String, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", &b.cookie);
    if method == "POST" {
        req = req
            .header("cookie", "rustango_csrf=t")
            .header("x-csrf-token", "t")
            .header("content-type", "application/x-www-form-urlencoded");
    }
    let resp = b
        .app
        .clone()
        .oneshot(req.body(Body::from(form.to_owned())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get("location")
        .map(|l| l.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (status, location, body_of(resp).await)
}

async fn org(b: &Booted, slug: &str) -> Option<Org> {
    use rustango::core::Column as _;
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap()
        .into_iter()
        .next()
}

/// The probe reads the fields Create reads, and checks what Create checks.
#[tokio::test]
async fn the_probe_tests_what_create_would_use() {
    let b = boot().await;
    let slug = unique("probe");
    // The URL choice with no URL: Create refuses, so must the probe.
    let (_, _, html) = send(
        &b,
        "POST",
        "/orgs/test-connection",
        &format!("slug={slug}&host_pattern={slug}.localhost&host_pattern={slug}.localhost&storage_mode=database&database_source=url"),
    )
    .await;
    assert!(html.contains(r#""status":"bad""#), "{html}");
    assert!(html.contains("Enter the existing database"), "{html}");

    // The registry choice ignores a URL typed before switching.
    let (_, _, html) = send(
        &b,
        "POST",
        "/orgs/test-connection",
        &format!(
            "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&database_source=registry&database_url={}",
            form_encode(&b.registry_url)
        ),
    )
    .await;
    assert!(html.contains(r#""status":"ok""#), "{html}");

    // Create's own checks run first: a bad slug, a good URL.
    let good = b._tmp.path().join("good.db");
    let (_, _, html) = send(
        &b,
        "POST",
        "/orgs/test-connection",
        &format!(
            "slug=Not_A_Slug&storage_mode=database&database_source=url&database_url={}",
            form_encode(&format!("sqlite://{}?mode=rwc", good.display()))
        ),
    )
    .await;
    assert!(html.contains(r#""status":"bad""#), "{html}");
    assert!(html.contains("lowercase letters"), "{html}");
}

/// A create whose migrations failed can be finished from the console.
#[tokio::test]
async fn a_failed_create_resumes_from_its_run() {
    let b = boot().await;
    let boom = Migration {
        name: "0001_boom".into(),
        created_at: "2026-10-07T00:00:00Z".into(),
        prev: None,
        atomic: true,
        scope: Default::default(),
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: Default::default(),
        forward: vec![Operation::Data(DataOp {
            sql: "SELECT * FROM boom_missing_tbl".into(),
            reverse_sql: None,
            reversible: false,
        })],
    };
    let boom_file = b._migrations.path().join("0001_boom.json");
    file::write(&boom_file, &boom).unwrap();

    let slug = unique("resume");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&database_source=url&database_url={}",
        form_encode(&format!(
            "sqlite://{}?mode=rwc",
            b._tmp.path().join("resume.db").display()
        ))
    );
    let (_, location, _) = send(&b, "POST", "/orgs/new", &form).await;
    let run_uri = format!("/orgs/{location}");
    let (_, _, html) = send(&b, "GET", &run_uri, "").await;
    assert!(html.contains("resume-form"), "{html}");
    assert!(!org(&b, &slug).await.unwrap().active);
    let (_, _, html) = send(&b, "GET", &format!("/orgs/{slug}/edit"), "").await;
    assert!(
        html.contains("resume-hint"),
        "the edit page links the run: {html}"
    );
    // Ticking `active` on the half-migrated tenant is refused; the run stays resumable.
    let (status, to, _) = send(
        &b,
        "POST",
        &format!("/orgs/{slug}/edit"),
        "display_name=Live&active=on",
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    assert!(to.contains("error=") && to.contains("resume"), "{to}");
    assert!(
        !org(&b, &slug).await.unwrap().active,
        "activated half-migrated"
    );
    let (_, _, html) = send(&b, "GET", &format!("/orgs/{slug}/edit"), "").await;
    assert!(html.contains("resume-hint"), "the run was unlinked: {html}");

    // Submitting again says the tenant is resumable.
    fs::remove_file(&boom_file).unwrap();
    let (status, _, html) = send(&b, "POST", "/orgs/new", &form).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("already exists"), "{html}");
    assert!(
        html.contains(&format!("{run_uri}\"")),
        "links the run: {html}"
    );

    let (status, to, _) = send(&b, "POST", &format!("{run_uri}/resume"), "").await;
    assert!(status.is_redirection(), "{status}");
    assert_ne!(to, run_uri, "a resume is its own run");
    assert!(org(&b, &slug).await.unwrap().active, "resumed and live");
    let (_, _, html) = send(&b, "GET", &run_uri, "").await;
    assert!(
        !html.contains("resume-form"),
        "nothing left to resume: {html}"
    );
}

/// A failure after the row lands shows the run, not the form.
#[tokio::test]
async fn a_failure_after_the_row_redirects_to_the_run() {
    let mut b = boot().await;
    drop(b.env.take());
    let _alone = FAIL_AT.write().await;
    let slug = unique("late");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&database_source=url&database_url={}",
        form_encode(&format!(
            "sqlite://{}?mode=rwc",
            b._tmp.path().join("late.db").display()
        ))
    );
    env::set_var("RUSTANGO_PROVISION_FAIL_AT", "activate");
    let (status, location, html) = send(&b, "POST", "/orgs/new", &form).await;
    env::remove_var("RUSTANGO_PROVISION_FAIL_AT");
    assert!(status.is_redirection(), "{status}: {html}");
    assert!(location.starts_with("provision/"), "{location}");
    let (_, _, html) = send(&b, "GET", &format!("/orgs/{location}"), "").await;
    assert!(html.contains("resume-form"), "{html}");
    assert!(!org(&b, &slug).await.unwrap().active);
}

/// A provisioner whose first resume waits for `gate`, detached as the real
/// one is, so it outlives the request that started it.
struct SlowResume {
    inner: Arc<dyn TenantProvisioner>,
    started: Arc<Notify>,
    gate: Arc<Notify>,
    calls: AtomicU64,
}

// The trait is sealed; the hidden hook lets a test double through.
impl rustango::tenancy::__sealed::Sealed for SlowResume {}

impl TenantProvisioner for SlowResume {
    fn provision<'a>(
        &'a self,
        request: &'a ProvisionRequest,
        requested_by: Option<&'a str>,
        idempotency_key: Option<&'a str>,
    ) -> BoxFuture<'a, (ProvisioningRun, ProvisionOutcome)> {
        self.inner.provision(request, requested_by, idempotency_key)
    }

    fn provision_in_run<'a>(
        &'a self,
        run_id: i64,
        request: &'a ProvisionRequest,
    ) -> BoxFuture<'a, ProvisionOutcome> {
        self.inner.provision_in_run(run_id, request)
    }

    fn resume<'a>(
        &'a self,
        request: &'a ProvisionRequest,
        requested_by: Option<&'a str>,
    ) -> BoxFuture<'a, (ProvisioningRun, ProvisionOutcome)> {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        let (inner, started, gate) = (self.inner.clone(), self.started.clone(), self.gate.clone());
        let (request, by) = (request.clone(), requested_by.map(ToOwned::to_owned));
        Box::pin(async move {
            tokio::spawn(async move {
                if first {
                    started.notify_one();
                    gate.notified().await;
                }
                inner.resume(&request, by.as_deref()).await
            })
            .await
            .unwrap()
        })
    }

    fn migrate_in_run<'a>(&'a self, run_id: i64, slug: Option<&'a str>) -> BoxFuture<'a, ()> {
        self.inner.migrate_in_run(run_id, slug)
    }

    fn registry_url(&self) -> String {
        self.inner.registry_url()
    }

    fn registry(&self) -> rustango::sql::Pool {
        self.inner.registry()
    }
}

/// A resume whose request was dropped still holds the tenant: a second
/// click is refused until the first resume ends.
#[tokio::test]
async fn a_dropped_resume_request_still_blocks_a_second_resume() {
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let (s, g) = (started.clone(), gate.clone());
    let b = boot_wrapped(
        None,
        Box::new(move |inner| {
            Arc::new(SlowResume {
                inner,
                started: s,
                gate: g,
                calls: AtomicU64::new(0),
            })
        }),
    )
    .await;
    let boom = Migration {
        name: "0001_boom".into(),
        created_at: "2026-10-07T00:00:00Z".into(),
        prev: None,
        atomic: true,
        scope: Default::default(),
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: Default::default(),
        forward: vec![Operation::Data(DataOp {
            sql: "SELECT * FROM boom_missing_tbl".into(),
            reverse_sql: None,
            reversible: false,
        })],
    };
    let boom_file = b._migrations.path().join("0001_boom.json");
    file::write(&boom_file, &boom).unwrap();
    let slug = unique("twice");
    let form = format!(
        "slug={slug}&host_pattern={slug}.localhost&storage_mode=database&database_source=url&database_url={}",
        form_encode(&format!(
            "sqlite://{}?mode=rwc",
            b._tmp.path().join("twice.db").display()
        ))
    );
    let (_, location, _) = send(&b, "POST", "/orgs/new", &form).await;
    let resume_uri = format!("/orgs/{location}/resume");
    fs::remove_file(&boom_file).unwrap();

    // The first request is dropped once its resume is under way.
    tokio::select! {
        _ = send(&b, "POST", &resume_uri, "") => panic!("the first resume finished early"),
        () = started.notified() => {}
    }
    let (status, _, html) = send(&b, "POST", &resume_uri, "").await;
    assert_eq!(status, StatusCode::OK, "a second resume started: {html}");
    assert!(html.contains("already running"), "{html}");

    gate.notify_one();
    for _ in 0..200 {
        if org(&b, &slug).await.is_some_and(|o| o.active) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the detached resume never finished");
}

/// Testing a tenant's connection logs in with its password: an audit row.
#[tokio::test]
async fn a_tenant_connection_test_is_audited() {
    let b = boot().await;
    let registry = b.pools.registry_pool();
    let slug = unique("probed");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some(format!(
            "sqlite://{}?mode=rwc",
            b._tmp.path().join("p.db").display()
        ));
    });
    org.insert(&registry).await.unwrap();
    for (slug, rows) in [(slug.as_str(), 1), ("no-such-tenant", 0)] {
        let (status, _, body) =
            send(&b, "POST", &format!("/orgs/{slug}/test-connection"), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let trail = rustango::orm::audit::fetch_for_entity(&registry, "rustango_orgs", slug)
            .await
            .unwrap();
        let tests = trail
            .iter()
            .filter(|e| e.source.ends_with(":test_connection"));
        assert_eq!(tests.count(), rows, "{slug}");
    }
}
