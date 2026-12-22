#![allow(irrefutable_let_patterns)] // Pool enum is single-variant in sqlite-only builds.
//! The whole ownership path, end to end: a Bearer token arrives, the tenancy
//! middleware turns it into a `Principal`, and `OwnedBy` narrows the SQL.
//!
//! Every piece has its own test elsewhere; this one exists because the seam
//! between them is where a per-user API actually leaks. It asserts the two
//! properties that matter and cannot be checked in isolation:
//!
//! * a token for member A never returns member B's rows, on **any** action;
//! * a token minted for another tenant is refused even though both tenants
//!   share one signing key.

// No `not(postgres)`: `require_bearer` and `JwtAuth::router` serve whichever
// backend is mounted.
#![cfg(all(
    feature = "sqlite",
    feature = "tenancy",
    feature = "passwords",
    feature = "admin"
))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use rustango::api::viewset::{OwnedBy, ViewSet};
use rustango::core::tenant::Org;
use rustango::core::Model as _;
use rustango::sql::sqlx;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::{
    session::SessionSecret, ChainResolver, OrgResolver, TenancyError, TenantPools,
};
use rustango::Model;
use serde_json::Value;
use tower::ServiceExt as _;

const SECRET: &[u8] = b"owned_by_bearer_test_secret_32byte!!";

/// The auth the middleware and the login router share.
fn auth() -> JwtAuth {
    JwtAuth::new(Config::default().with_session_secret(Some(SECRET.to_vec())))
}

#[derive(Model, Debug, Clone, serde::Serialize, serde::Deserialize)]
#[rustango(table = "ob_note")]
#[rustango(app = "ob_app")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// The ownership column `OwnedBy` is pointed at. Named `member_id` rather
    /// than `owner_id` on purpose: the backend must not assume a convention.
    pub member_id: i64,
    #[rustango(max_length = 200)]
    pub body: String,
}

#[derive(Clone)]
struct FixedResolver(Org);

#[async_trait::async_trait]
impl OrgResolver for FixedResolver {
    async fn resolve(
        &self,
        _parts: &axum::http::request::Parts,
        _registry: &Pool,
    ) -> Result<Option<Org>, TenancyError> {
        Ok(Some(self.0.clone()))
    }
}

/// Each test gets its own database file, so the parallel harness doesn't have
/// them seeding over each other.
///
/// A file, not `:memory:`: the test seeds through one pool and the tenant
/// extractor opens another, and two connections to a sqlite in-memory URL are
/// two different databases — the seeded tables simply aren't there.
fn db_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rustango_owned_by_{name}.sqlite"))
}

fn db_url(name: &str) -> String {
    format!("sqlite://{}?mode=rwc", db_path(name).display())
}

fn org(slug: &str, name: &str) -> Org {
    // Tokens bind to the org id, so each tenant needs its own.
    let id = slug
        .bytes()
        .fold(7_i64, |h, b| h.wrapping_mul(31).wrapping_add(i64::from(b)))
        .abs()
        % 1_000_000
        + 1;
    rustango::testkit::org_with(|o| {
        o.id = rustango::sql::Auto::Set(id);
        o.slug = slug.to_owned();
        o.display_name = "Acme".into();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(db_url(name));
    })
}

async fn seed_member(pool: &Pool, username: &str, active: bool) -> i64 {
    let mut u = rustango::testkit::user();
    u.username = username.into();
    u.password_hash =
        rustango::auth::passwords::hash(&secrets::password("irrelevant")).expect("hash");
    u.active = active;
    u.insert(pool).await.expect("seed user");
    u.id.get().copied().expect("user id")
}

/// The app under test: notes scoped to their owner, behind Bearer auth.
///
/// `name` keys this test's private database; `slug` is the tenant the request
/// resolves to.
async fn app(slug: &str, name: &str) -> (Router, i64, i64, i64) {
    // Fresh every run — a leftover file from a previous run would carry its
    // rows into this one and quietly change what the assertions mean.
    let _ = std::fs::remove_file(db_path(name));
    let seeder = rustango::sql::SqlitePool::connect(&db_url(name))
        .await
        .expect("tenant db");
    let pool = Pool::Sqlite(seeder);
    rustango::testkit::create_tables_for::<rustango::auth::User>(&pool)
        .await
        .expect("users table");
    rustango::testkit::create_tables_for::<Note>(&pool)
        .await
        .expect("notes table");

    let alice = seed_member(&pool, "alice", true).await;
    let bob = seed_member(&pool, "bob", true).await;
    let ghost = seed_member(&pool, "ghost", true).await; // deactivated by its test

    for (member_id, body) in [(alice, "alice one"), (alice, "alice two"), (bob, "bob one")] {
        let mut n = Note {
            id: Auto::Unset,
            member_id,
            body: body.into(),
        };
        n.insert(&pool).await.expect("seed note");
    }

    let registry = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("registry");
    // Revocations default to the registry.
    rustango::testkit::create_tables_for::<rustango::tenancy::UsedJti>(&registry.clone().into())
        .await
        .expect("used jti table");
    let ctx = Arc::new(TenantContext::<sqlx::Sqlite>::new(
        Arc::new(TenantPools::new(registry)),
        ChainResolver::new().push(FixedResolver(org(slug, name))),
        SessionSecret::from_bytes(SECRET.to_vec()),
        SessionSecret::from_bytes(SECRET.to_vec()),
    ));

    // One instance for both, so a logout revokes for the middleware too.
    let auth = auth();
    let router = ViewSet::for_model(Note::SCHEMA, &["id", "member_id", "body"])
        .allow_anonymous()
        .page_size(100)
        .filter_backend(OwnedBy::column("member_id"))
        .tenant_router("/notes")
        .route("/ping", axum::routing::get(|| async { "pong" }))
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            require_bearer,
        ))
        .merge(auth.router())
        .layer(axum::middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let ctx = ctx.clone();
                async move {
                    req.extensions_mut().insert(ctx);
                    next.run(req).await
                }
            },
        ));

    (router, alice, bob, ghost)
}

/// An access token from `/api/auth/login`: tenant-pinned, session-bound.
async fn login(app: &Router, username: &str) -> String {
    let login = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"username":"{username}","password":"{password}"}}"#,
            password = secrets::password("irrelevant")
        )))
        .expect("request");
    let resp = app.clone().oneshot(login).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "login {username}");
    json(resp).await["access"]
        .as_str()
        .expect("access token")
        .to_owned()
}

/// A tenant database for `name`, opened outside the app.
async fn tenant_pool(name: &str) -> Pool {
    Pool::Sqlite(
        rustango::sql::SqlitePool::connect(&db_url(name))
            .await
            .expect("tenant db"),
    )
}

fn req(method: Method, uri: &str, token: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    b.body(Body::empty()).expect("request")
}

async fn json(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

#[tokio::test]
async fn a_token_sees_only_its_own_rows() {
    let (app, alice, _, _) = app("acme", "own_rows").await;

    let body = json(
        app.clone()
            .oneshot(req(
                Method::GET,
                "/notes",
                Some(&login(&app, "alice").await),
            ))
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(body["count"], 2);
    for row in body["results"].as_array().expect("results") {
        assert_eq!(row["member_id"], alice);
    }

    let body = json(
        app.clone()
            .oneshot(req(Method::GET, "/notes", Some(&login(&app, "bob").await)))
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(body["count"], 1);
    assert_eq!(body["results"][0]["body"], "bob one");
}

#[tokio::test]
async fn another_members_row_is_not_found_by_id() {
    let (app, _, _, _) = app("acme", "by_id").await;
    let (alice, bob) = (login(&app, "alice").await, login(&app, "bob").await);

    // Bob reads his own row (id 3) …
    let resp = app
        .clone()
        .oneshot(req(Method::GET, "/notes/3", Some(&bob)))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);

    // … and for Alice it does not exist. 404, not 403: a 403 would confirm it.
    let resp = app
        .clone()
        .oneshot(req(Method::GET, "/notes/3", Some(&alice)))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Deleting it is refused the same way, and the row survives.
    let resp = app
        .clone()
        .oneshot(req(Method::DELETE, "/notes/3", Some(&alice)))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .oneshot(req(Method::GET, "/notes/3", Some(&bob)))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
}

/// A failed login is the `ApiError` envelope, like every JSON error (#1684).
#[tokio::test]
async fn a_bad_login_is_an_api_error() {
    let (app, _, _, _) = app("acme", "bad_login").await;
    let login = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"username":"alice","password":"{}"}}"#,
            secrets::password("wrong")
        )))
        .expect("request");
    let resp = app.oneshot(login).await.expect("response");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let v = json(resp).await;
    assert_eq!(v["error"], "unauthorized", "{v}");
    assert_eq!(v["message"], "invalid credentials", "{v}");
}

/// Login, use, logout, refused: the router and the middleware share one
/// `JwtAuth`, so the logout's revocation reaches the middleware (#1190).
#[tokio::test]
async fn a_logged_out_token_is_refused_by_the_middleware() {
    let (app, _, _, _) = app("acme", "logout").await;
    let login = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"username":"alice","password":"{}"}}"#,
            secrets::password("irrelevant")
        )))
        .expect("request");
    let resp = app.clone().oneshot(login).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let access = json(resp).await["access"]
        .as_str()
        .expect("access token")
        .to_owned();

    let notes = || req(Method::GET, "/notes", Some(&access));
    let resp = app.clone().oneshot(notes()).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);

    let logout = req(Method::POST, "/api/auth/logout", Some(&access));
    let resp = app.clone().oneshot(logout).await.expect("response");
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app.oneshot(notes()).await.expect("response");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_from_another_tenant_is_refused() {
    // Both tenants sign with the same key — the `tenant` claim is the only
    // thing that makes `sub: 1` mean a different person on each subdomain.
    let (acme, alice, _, _) = app("acme", "cross_tenant").await;
    let (globex, globex_alice, _, _) = app("globex", "cross_tenant_globex").await;
    assert_eq!(alice, globex_alice);
    // Same id and same hash on both, so only the tenant check can refuse.
    let fetch = |pool: Pool, id: i64| async move {
        rustango::auth::User::objects()
            .filter("id", id)
            .fetch(&pool)
            .await
            .expect("fetch")
            .remove(0)
    };
    let theirs = fetch(tenant_pool("cross_tenant_globex").await, alice).await;
    let acme_pool = tenant_pool("cross_tenant").await;
    let mut ours = fetch(acme_pool.clone(), alice).await;
    ours.password_hash = theirs.password_hash;
    ours.save(&acme_pool).await.expect("same hash");
    let resp = acme
        .oneshot(req(
            Method::GET,
            "/notes",
            Some(&login(&globex, "alice").await),
        ))
        .await
        .expect("response");
    assert_unauthorized(resp, "invalid or expired token").await;
}

/// An outer layer bound to another tenant is refused, as `require_auth` does.
#[tokio::test]
async fn an_outer_binding_to_another_tenant_is_refused() {
    let (acme, ..) = app("acme", "outer_binding").await;
    let token = login(&acme, "alice").await;
    let resp = acme
        .clone()
        .oneshot(req(Method::GET, "/ping", Some(&token)))
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "own tenant");
    let mut r = req(Method::GET, "/ping", Some(&token));
    r.extensions_mut()
        .insert(rustango::core::tenant::TenantSlug::new(99, "globex"));
    let resp = acme.oneshot(r).await.expect("response");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// The `ApiError` 401 `require_bearer` sends (#1684).
async fn assert_unauthorized(resp: axum::response::Response, message: &str) {
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let v = json(resp).await;
    assert_eq!(v["error"], "unauthorized", "{v}");
    assert_eq!(v["message"], message, "{v}");
}

#[tokio::test]
async fn a_deactivated_account_stops_working_immediately() {
    // The token is still cryptographically valid; the account is not. The
    // middleware re-reads the row per request precisely so this does not wait
    // for the access token to expire.
    let (app, _, _, ghost) = app("acme", "deactivated").await;
    let token = login(&app, "ghost").await;
    let pool = tenant_pool("deactivated").await;
    let mut user = rustango::auth::User::objects()
        .filter("id", ghost)
        .fetch(&pool)
        .await
        .expect("fetch")
        .remove(0);
    user.active = false;
    user.save(&pool).await.expect("deactivate");
    let resp = app
        .oneshot(req(Method::GET, "/notes", Some(&token)))
        .await
        .expect("response");
    assert_unauthorized(resp, "invalid or expired token").await;
}

#[tokio::test]
async fn no_token_is_401_and_never_reaches_the_query() {
    let (app, _, _, _) = app("acme", "no_token").await;
    let resp = app
        .clone()
        .oneshot(req(Method::GET, "/notes", None))
        .await
        .expect("response");
    assert_unauthorized(resp, "missing Bearer token").await;

    let resp = app
        .oneshot(req(Method::GET, "/notes", Some("not-a-token")))
        .await
        .expect("response");
    assert_unauthorized(resp, "invalid or expired token").await;
}
