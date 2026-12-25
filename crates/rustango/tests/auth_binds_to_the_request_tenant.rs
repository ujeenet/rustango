//! A credential must not authenticate on another tenant's host.
//!
//! `require_auth` used to take a `Pool` captured when the router was
//! built, so every request authenticated against that one database
//! whatever host it arrived on.
//!
//! Two tenants, two SQLite databases, one router. The credential exists
//! in `alpha` only.

#![cfg(all(feature = "tenancy", feature = "sqlite"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::HOST;
use axum::http::{header, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use rustango::auth::principal::CurrentUser;
use rustango::core::tenant::Org;
use rustango::sql::sqlx;
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::{
    session::SessionSecret, ChainResolver, OrgResolver, RouterAuthExt, TenancyError, TenantPools,
};
use tower::ServiceExt as _;

/// `Host: <slug>.localhost` → synthetic Org, database-mode SQLite.
#[derive(Clone)]
struct HostResolver;

#[async_trait::async_trait]
impl OrgResolver for HostResolver {
    async fn resolve(
        &self,
        parts: &axum::http::request::Parts,
        _registry: &rustango::sql::Pool,
    ) -> Result<Option<Org>, TenancyError> {
        let host = parts
            .headers
            .get(HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let slug = host.split('.').next().unwrap_or("");
        if slug.is_empty() || !host.contains('.') {
            return Ok(None);
        }
        Ok(Some(rustango::testkit::org_with(|o| {
            o.id = rustango::sql::Auto::Set(1);
            o.slug = slug.to_owned();
            o.display_name = slug.to_owned();
            o.storage_mode = rustango::core::tenant::StorageMode::Database;
            o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
            o.database_url = None;
        })))
    }
}

async fn whoami(CurrentUser(user): CurrentUser) -> impl IntoResponse {
    match user {
        Some(u) => (StatusCode::OK, u.username().to_owned()).into_response(),
        None => (StatusCode::UNAUTHORIZED, "anonymous").into_response(),
    }
}

/// The tenant `require_auth` resolved, as seen by `Principal`.
async fn tenant_of(parts: axum::http::request::Parts) -> String {
    rustango::auth::Principal::from_parts(&parts)
        .and_then(|p| p.tenant_slug().map(|t| t.slug.clone()))
        .unwrap_or_default()
}

/// Minimal base64 for the Basic header — no extra dependency.
fn b64(input: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Build a tenant database with the users table, optionally holding
/// one user. Returns the pool so the caller can keep the `cache=shared`
/// in-memory database alive for the duration of the test.
async fn tenant_db(url: &str, user: Option<(&str, &str)>) -> rustango::sql::Pool {
    let pool = rustango::sql::Pool::connect(url).await.expect("tenant db");
    rustango::testkit::create_tables_for::<rustango::auth::User>(&pool)
        .await
        .expect("users table");
    if let Some((username, password)) = user {
        let hash = rustango::auth::passwords::hash(password).expect("hash");
        let sq = pool.as_sqlite().expect("sqlite-only test");
        sqlx::query(
            "INSERT INTO rustango_users (username, password_hash, is_superuser, active, created_at) \
             VALUES (?, ?, 0, 1, datetime('now'))",
        )
        .bind(username)
        .bind(&hash)
        .execute(sq)
        .await
        .expect("seed user");
    }
    pool
}

/// A tenant context over `template`, resolving `<slug>.localhost`.
fn context(template: &str) -> Arc<TenantContext<sqlx::Sqlite>> {
    let pools = Arc::new(
        TenantPools::new(
            rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
        )
        .url_template(template),
    );
    Arc::new(TenantContext::new(
        pools,
        ChainResolver::new().push(HostResolver),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ))
}

fn build_app(ns: &str) -> (Router, String) {
    build_app_with(ns, None)
}

/// [`build_app`], with `require_perm(perm)` inside the auth layer.
fn build_app_with(ns: &str, perm: Option<&'static str>) -> (Router, String) {
    let template = format!("sqlite:file:xtenant_{ns}_{{slug}}?mode=memory&cache=shared");
    let ctx = context(&template);

    let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
    let mut app = Router::new()
        .route("/whoami", get(whoami))
        .route("/tenant", get(tenant_of));
    if let Some(perm) = perm {
        app = app.require_perm(perm);
    }
    let app = app.require_auth(backends).layer(axum::Extension(ctx));
    (app, template)
}

async fn call(app: &Router, host: &str, basic: &str) -> StatusCode {
    let req = Request::builder()
        .uri("/whoami")
        .header(HOST, host)
        .header(header::AUTHORIZATION, format!("Basic {}", b64(basic)))
        .body(Body::empty())
        .expect("request");
    app.clone().oneshot(req).await.expect("response").status()
}

/// The credential works on its own tenant — the control. Without this
/// the rejection below could be "authentication is broken everywhere",
/// which would pass the security assertion for the wrong reason.
#[tokio::test]
async fn the_credential_works_on_its_own_tenant() {
    let (app, template) = build_app("own");
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;

    assert_eq!(
        call(
            &app,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::OK,
        "ann exists in alpha and must authenticate there"
    );

    let req = Request::builder()
        .uri("/tenant")
        .header(HOST, "alpha.localhost")
        .header(
            header::AUTHORIZATION,
            format!(
                "Basic {}",
                b64(&format!(
                    "ann:{pw_s3cret}",
                    pw_s3cret = secrets::password("s3cret")
                ))
            ),
        )
        .body(Body::empty())
        .expect("request");
    let resp = app.oneshot(req).await.expect("response");
    let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], b"alpha", "require_auth records the tenant slug");
}

/// The same credential must be refused on another tenant's host.
///
/// This is the vulnerability. With the pool captured at mount time the
/// backend looked `ann` up in whichever database the router was built
/// with and admitted her to `beta` — where she has no row at all.
#[tokio::test]
async fn the_same_credential_is_refused_on_another_tenants_host() {
    let (app, template) = build_app("cross");
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    // `beta` exists and is reachable, but holds no `ann`. Creating its
    // table matters: a database with no table at all could be refused
    // for the wrong reason, which would pass this test while the bug
    // was fully present.
    let _beta = tenant_db(&template.replace("{slug}", "beta"), None).await;

    assert_eq!(
        call(
            &app,
            "beta.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "ann has no row in beta, so her credential must not authenticate \
         there. A 200 means the middleware checked her against some other \
         tenant's database — the cross-tenant authentication bypass."
    );
}

/// `ListenerPort(8001)` → `alpha`, as `PortResolver` maps a listener to a tenant.
#[derive(Clone)]
struct PortSlugResolver;

#[async_trait::async_trait]
impl OrgResolver for PortSlugResolver {
    async fn resolve(
        &self,
        parts: &axum::http::request::Parts,
        _registry: &rustango::sql::Pool,
    ) -> Result<Option<Org>, TenancyError> {
        let Some(rustango::tenancy::ListenerPort(8001)) = parts.extensions.get().copied() else {
            return Ok(None);
        };
        Ok(Some(rustango::testkit::org_with(|o| {
            o.id = rustango::sql::Auto::Set(1);
            o.slug = "alpha".to_owned();
            o.display_name = "alpha".to_owned();
            o.storage_mode = rustango::core::tenant::StorageMode::Database;
            o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
            o.database_url = None;
        })))
    }
}

fn port_app(ns: &str) -> (Router, String) {
    let template = format!("sqlite:file:xtenant_{ns}_{{slug}}?mode=memory&cache=shared");
    let pools = Arc::new(
        TenantPools::new(
            rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
        )
        .url_template(&template),
    );
    let ctx = Arc::new(TenantContext::new(
        pools,
        ChainResolver::new().push(PortSlugResolver),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
    let app = Router::new()
        .route("/whoami", get(whoami))
        .require_auth(backends)
        .layer(axum::Extension(ctx))
        .layer(axum::Extension(rustango::tenancy::ListenerPort(8001)));
    (app, template)
}

/// The tenant resolver sees the request's extensions, so a port-only chain resolves.
#[tokio::test]
async fn a_port_resolved_tenant_authenticates() {
    let (app, template) = port_app("port");
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    assert_eq!(
        call(
            &app,
            "api.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::OK
    );
}

/// A tenant an outer layer bound must match the one auth resolves.
#[tokio::test]
async fn another_bound_tenant_is_refused() {
    let (app, template) = build_app("bound");
    let app = app.layer(axum::Extension(rustango::core::tenant::TenantSlug::new(
        1, "beta",
    )));
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    assert_eq!(
        call(
            &app,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::FORBIDDEN
    );
}

async fn call_full(
    app: &Router,
    host: &str,
    basic: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder().uri("/whoami").header(HOST, host);
    if let Some(b) = basic {
        req = req.header(header::AUTHORIZATION, format!("Basic {}", b64(b)));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    let json = serde_json::from_slice(&body).unwrap_or_else(|_| {
        panic!(
            "{status}: body is not JSON: {}",
            String::from_utf8_lossy(&body)
        )
    });
    (status, json)
}

/// A failing lookup is a server error, not a 401 carrying the driver text.
#[tokio::test]
async fn a_database_error_is_a_503_without_driver_text() {
    let (app, template) = build_app("dberr");
    // The tenant database exists but has no users table, so the lookup fails.
    let _gamma = rustango::sql::Pool::connect(&template.replace("{slug}", "gamma"))
        .await
        .expect("tenant db");
    let (status, body) = call_full(
        &app,
        "gamma.localhost",
        Some(&format!(
            "ann:{pw_s3cret}",
            pw_s3cret = secrets::password("s3cret")
        )),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "service_unavailable");
    let text = body.to_string();
    assert!(
        !text.contains("rustango_users") && !text.contains("no such table"),
        "{text}"
    );
}

/// A failing permission read is a server error, not a 403.
#[tokio::test]
async fn a_permission_read_error_is_a_503_without_driver_text() {
    let (app, template) = build_app_with("permerr", Some("post.add"));
    // Users only: the permission tables are missing, so the read fails.
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let (status, body) = call_full(
        &app,
        "alpha.localhost",
        Some(&format!(
            "ann:{pw_s3cret}",
            pw_s3cret = secrets::password("s3cret")
        )),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "service_unavailable");
    assert!(!body.to_string().contains("no such table"), "{body}");
}

/// The 401 and 403 from the auth layer use the API error JSON shape.
#[tokio::test]
async fn auth_layer_refusals_are_json() {
    let (app, template) = build_app("json");
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let (status, body) = call_full(&app, "alpha.localhost", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "unauthorized");

    let bound = app.layer(axum::Extension(rustango::core::tenant::TenantSlug::new(
        1, "beta",
    )));
    let (status, body) = call_full(
        &bound,
        "alpha.localhost",
        Some(&format!(
            "ann:{pw_s3cret}",
            pw_s3cret = secrets::password("s3cret")
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");
}

/// Users only, no permission tables: every permission read fails.
async fn alpha_without_perm_tables(ns: &str) -> (Router, String, rustango::sql::Pool) {
    let (app, template) = build_app(ns);
    let alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    (app, template, alpha)
}

/// A ViewSet's permission read error is a logged 503, not a 403.
#[tokio::test]
async fn a_viewset_permission_read_error_is_a_503() {
    let (_, template, _alpha) = alpha_without_perm_tables("vsperm").await;
    let pools = Arc::new(
        TenantPools::new(
            rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
        )
        .url_template(&template),
    );
    let ctx = Arc::new(TenantContext::new(
        pools,
        ChainResolver::new().push(HostResolver),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
    use rustango::core::Model as _;
    let app = rustango::api::viewset::ViewSet::for_model(rustango::auth::User::SCHEMA, &["id"])
        .permissions_for_model::<rustango::auth::User>()
        .tenant_router("/users")
        .require_auth(backends)
        .layer(axum::Extension(ctx));
    let req = Request::builder()
        .uri("/users")
        .header(HOST, "alpha.localhost")
        .header(
            header::AUTHORIZATION,
            format!(
                "Basic {}",
                b64(&format!(
                    "ann:{pw_s3cret}",
                    pw_s3cret = secrets::password("s3cret")
                ))
            ),
        )
        .body(Body::empty())
        .expect("request");
    let resp = app.oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    assert!(
        !String::from_utf8_lossy(&body).contains("no such table"),
        "{body:?}"
    );
}

/// `permission_required(_or_403)` answer a permission read error with 503,
/// on a SQLite tenant in a build with `postgres` too.
#[tokio::test]
async fn a_decorator_permission_read_error_is_a_503() {
    use rustango::tenancy::tenant_console::{
        encode, PasswordFingerprint, TenantSessionPayload, COOKIE_NAME,
    };
    let (_, template, alpha) = alpha_without_perm_tables("decperm").await;
    let ann: Vec<rustango::auth::User> = {
        use rustango::sql::FetcherPool as _;
        rustango::auth::User::objects()
            .filter("username", "ann")
            .fetch(&alpha)
            .await
            .expect("ann")
    };
    let secret = SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec());
    let payload = TenantSessionPayload::new(
        ann[0].user_id().expect("saved"),
        &rustango::core::tenant::TenantSlug::new(1, "alpha"),
        3600,
        PasswordFingerprint::of(&secret, &ann[0].password_hash),
    );
    let cookie = format!("{COOKIE_NAME}={}", encode(&secret, &payload));
    let pools = Arc::new(
        TenantPools::new(
            rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
        )
        .url_template(&template),
    );
    let ctx = Arc::new(TenantContext::new(
        pools,
        ChainResolver::new().push(HostResolver),
        secret,
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    use rustango::auth::decorators::{permission_required, permission_required_or_403};
    let app = Router::new()
        .route("/a", get(|| async { "ok" }))
        .layer(permission_required("/login", "post.add"))
        .merge(
            Router::new()
                .route("/b", get(|| async { "ok" }))
                .layer(permission_required_or_403("post.add")),
        )
        .layer(axum::Extension(ctx));
    for path in ["/a", "/b"] {
        let req = Request::builder()
            .uri(path)
            .header(HOST, "alpha.localhost")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .expect("request");
        let status = app.clone().oneshot(req).await.expect("response").status();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
}

/// The tenant and client IP auth scopes its backends with stay with the
/// backends: an anonymous request reaches the handler without them.
#[tokio::test]
async fn optional_auth_leaves_no_backend_scope_behind() {
    async fn scope(parts: axum::http::request::Parts) -> String {
        let tenant = parts.extensions.get::<rustango::core::tenant::TenantSlug>();
        let ip = parts
            .extensions
            .get::<rustango::auth::login_throttle::ClientIp>();
        format!("{}/{}", tenant.is_some(), ip.is_some())
    }
    let template = "sqlite:file:xtenant_optscope_{slug}?mode=memory&cache=shared";
    let ctx = Arc::new(TenantContext::new(
        Arc::new(
            TenantPools::new(
                rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
            )
            .url_template(template),
        ),
        ChainResolver::new().push(HostResolver),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    let _alpha = tenant_db(&template.replace("{slug}", "alpha"), None).await;
    let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
    let app = Router::new()
        .route("/scope", get(scope))
        .optional_auth(backends)
        .layer(axum::Extension(ctx));
    let req = Request::builder()
        .uri("/scope")
        .header(HOST, "alpha.localhost")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
    assert_eq!(&body[..], b"false/false");
}

/// The principal a handler sees, as `<id>` or `none`.
async fn principal_of(
    rustango::auth::OptionalPrincipal(who): rustango::auth::OptionalPrincipal,
) -> String {
    who.map_or_else(|| "none".to_owned(), |p| p.user_id().to_string())
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, String) {
    let resp = app.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn get_alpha(path: &str) -> axum::http::request::Builder {
    Request::builder().uri(path).header(HOST, "alpha.localhost")
}

/// `ann`'s id in `alpha`.
async fn ann_id(alpha: &rustango::sql::Pool) -> rustango::auth::User {
    use rustango::sql::FetcherPool as _;
    rustango::auth::User::objects()
        .filter("username", "ann")
        .fetch(alpha)
        .await
        .expect("ann")
        .remove(0)
}

/// The session gates admit a user an auth backend proved, not only the
/// session cookie's: a Basic or Bearer client passes `login_required_or_401`.
#[tokio::test]
async fn a_backend_user_passes_the_session_gates() {
    use rustango::auth::decorators::{login_required_or_401, user_passes_test_or_403};
    let template = "sqlite:file:xtenant_gatebasic_{slug}?mode=memory&cache=shared";
    let alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let ann = ann_id(&alpha).await;
    let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
    let app = Router::new()
        .route("/me", get(principal_of))
        .layer(login_required_or_401())
        .merge(
            Router::new()
                .route("/ann", get(principal_of))
                .layer(user_passes_test_or_403(|u| u.username == "ann")),
        )
        .require_auth(backends)
        .layer(axum::Extension(context(template)));
    for path in ["/me", "/ann"] {
        let req = get_alpha(path)
            .header(
                header::AUTHORIZATION,
                format!(
                    "Basic {}",
                    b64(&format!(
                        "ann:{pw_s3cret}",
                        pw_s3cret = secrets::password("s3cret")
                    ))
                ),
            )
            .body(Body::empty())
            .unwrap();
        let (status, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body, ann.user_id().unwrap().to_string(), "{path}");
    }
}

/// A session gate hands its user on: the handler's `Principal` is the
/// session user, bound to the tenant.
#[tokio::test]
async fn a_session_user_reaches_the_handler_as_a_principal() {
    use rustango::auth::decorators::login_required_or_401;
    use rustango::tenancy::tenant_console::{
        encode, PasswordFingerprint, TenantSessionPayload, COOKIE_NAME,
    };
    let template = "sqlite:file:xtenant_gatesession_{slug}?mode=memory&cache=shared";
    let alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let ann = ann_id(&alpha).await;
    let secret = SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec());
    let payload = TenantSessionPayload::new(
        ann.user_id().unwrap(),
        &rustango::core::tenant::TenantSlug::new(1, "alpha"),
        3600,
        PasswordFingerprint::of(&secret, &ann.password_hash),
    );
    let app = Router::new()
        .route("/me", get(principal_of))
        .layer(login_required_or_401())
        .layer(axum::Extension(context(template)));
    let req = get_alpha("/me")
        .header(
            header::COOKIE,
            format!("{COOKIE_NAME}={}", encode(&secret, &payload)),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, ann.user_id().unwrap().to_string());
}

/// An admin session is another table's user: it is no principal, and a
/// gate that admits backend users refuses it.
#[tokio::test]
async fn an_admin_session_is_no_principal_on_a_gate() {
    use rustango::auth::decorators::login_required_or_401;
    let template = "sqlite:file:xtenant_gateadmin_{slug}?mode=memory&cache=shared";
    let _alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let admin = rustango::admin::session::AdminSession::new(1, "root", true);
    let open = Router::new().route("/me", get(principal_of));
    let app = open
        .clone()
        .layer(login_required_or_401())
        .merge(Router::new().route("/open", get(principal_of)))
        .layer(axum::Extension(admin))
        .layer(axum::Extension(context(template)));
    let (status, _) = send(&app, get_alpha("/me").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (_, body) = send(&app, get_alpha("/open").body(Body::empty()).unwrap()).await;
    assert_eq!(body, "none");
}

/// `ann`'s tenant session cookie on `alpha`, as a `Cookie` header value.
fn session_cookie(user: &rustango::auth::User) -> String {
    use rustango::tenancy::tenant_console::{
        encode, PasswordFingerprint, TenantSessionPayload, COOKIE_NAME,
    };
    let secret = SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec());
    let payload = TenantSessionPayload::new(
        user.user_id().unwrap(),
        &rustango::core::tenant::TenantSlug::new(1, "alpha"),
        3600,
        PasswordFingerprint::of(&secret, &user.password_hash),
    );
    format!("{COOKIE_NAME}={}", encode(&secret, &payload))
}

/// An agent token acts for its owner but is not that user: the user gates
/// refuse it even when the owner exists, and a session cookie beside it does
/// not stand in for it.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn an_agent_is_refused_by_the_user_gates() {
    use rustango::auth::decorators::login_required_or_401;
    let template = "sqlite:file:xtenant_gateagent_{slug}?mode=memory&cache=shared";
    let alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let ann = ann_id(&alpha).await;
    let agent = |owner: Option<rustango::auth::UserId>| rustango::mcp::auth::McpAgent {
        agent_id: rustango::auth::AgentId::new(5),
        tenant: "alpha".into(),
        org_id: 1,
        skills: Vec::new(),
        tools: Vec::new(),
        user_id: owner,
        jti: "raw:5".into(),
        secret_prefix: "abcd1234".into(),
    };
    // An owned agent, and a machine agent with no owner.
    for owner in [ann.user_id().ok(), None] {
        let app = Router::new()
            .route("/me", get(principal_of))
            .layer(login_required_or_401())
            .layer(axum::Extension(agent(owner)))
            .layer(axum::Extension(context(template)));
        let (status, _) = send(&app, get_alpha("/me").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "owner {owner:?}");
        let with_cookie = get_alpha("/me")
            .header(header::COOKIE, session_cookie(&ann))
            .body(Body::empty())
            .unwrap();
        let (status, body) = send(&app, with_cookie).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "owner {owner:?}, cookie: {body}"
        );
    }
}

/// A gate refuses a credential bound to another tenant, and one bound to
/// none, with 403: signing in again here would not help.
#[tokio::test]
async fn a_foreign_or_untenanted_credential_is_refused_by_the_gates() {
    use rustango::auth::decorators::{login_required, login_required_or_401};
    use rustango::core::tenant::TenantSlug;
    let template = "sqlite:file:xtenant_gateforeign_{slug}?mode=memory&cache=shared";
    let alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let ann = ann_id(&alpha).await;
    let beta_user = rustango::auth::AuthenticatedUser::new(ann.user_id().unwrap(), "ann");
    let gated = || {
        Router::new()
            .route("/api", get(principal_of))
            .layer(login_required_or_401())
            .merge(
                Router::new()
                    .route("/page", get(principal_of))
                    .layer(login_required("/login")),
            )
    };
    // What a Bearer backend proved for `beta`, presented on `alpha`'s host.
    let foreign = gated()
        .layer(axum::Extension(beta_user))
        .layer(axum::Extension(TenantSlug::new(2, "beta")))
        .layer(axum::Extension(context(template)));
    let untenanted = gated()
        .layer(axum::Extension(rustango::auth::Principal::user(
            ann.user_id().unwrap(),
        )))
        .layer(axum::Extension(context(template)));
    for (name, app) in [("foreign", &foreign), ("untenanted", &untenanted)] {
        for path in ["/api", "/page"] {
            let req = get_alpha(path)
                .header(header::COOKIE, session_cookie(&ann))
                .body(Body::empty())
                .unwrap();
            let (status, body) = send(app, req).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name} {path}: {body}");
        }
    }
}

/// A tenant database holding `ann` (user id 1 in each) and the permission tables.
async fn perm_tenant_db(template: &str, slug: &str) -> rustango::sql::Pool {
    let pool = tenant_db(
        &template.replace("{slug}", slug),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    rustango::auth::permissions::ensure_tables(&pool)
        .await
        .expect("permission tables");
    pool
}

fn ann() -> rustango::auth::UserId {
    rustango::auth::UserId::new(1)
}

/// `/whoami` behind `gate` and `require_auth`.
fn gated_app(ns: &str, gate: impl FnOnce(Router) -> Router) -> (Router, String) {
    let template = format!("sqlite:file:xtenant_{ns}_{{slug}}?mode=memory&cache=shared");
    let ctx = context(&template);
    let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
    let app = gate(Router::new().route("/whoami", get(whoami)))
        .require_auth(backends)
        .layer(axum::Extension(ctx));
    (app, template)
}

/// Any-of and all-of layers: a grant in alpha opens alpha only, though
/// `ann` has the same id in beta; a new grant counts on the next request.
#[tokio::test]
async fn any_and_all_perm_layers_decide_per_tenant() {
    use rustango::auth::permissions::set_user_perm;
    let (any, template) = gated_app("anyall", |r| r.require_any_perm(&["doc.view", "doc.edit"]));
    let (all, _) = gated_app("anyall", |r| r.require_all_perm(&["doc.view", "doc.edit"]));
    let (none, _) = gated_app("anyall", |r| r.require_any_perm(&[]));
    let alpha = perm_tenant_db(&template, "alpha").await;
    let beta = perm_tenant_db(&template, "beta").await;
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        ann(),
        "doc.view",
        true,
        &alpha,
    )
    .await
    .unwrap();

    let at = |app: &Router, host: &'static str| {
        let app = app.clone();
        async move {
            call(
                &app,
                host,
                &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret")),
            )
            .await
        }
    };
    assert_eq!(at(&any, "alpha.localhost").await, StatusCode::OK);
    assert_eq!(at(&any, "beta.localhost").await, StatusCode::FORBIDDEN);
    assert_eq!(at(&all, "alpha.localhost").await, StatusCode::FORBIDDEN);
    assert_eq!(at(&none, "alpha.localhost").await, StatusCode::FORBIDDEN);

    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        ann(),
        "doc.edit",
        true,
        &alpha,
    )
    .await
    .unwrap();
    assert_eq!(at(&all, "alpha.localhost").await, StatusCode::OK);
    assert_eq!(at(&all, "beta.localhost").await, StatusCode::FORBIDDEN);
    // A denial beats the grant.
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        ann(),
        "doc.edit",
        false,
        &alpha,
    )
    .await
    .unwrap();
    assert_eq!(at(&all, "alpha.localhost").await, StatusCode::FORBIDDEN);
    assert_eq!(at(&any, "alpha.localhost").await, StatusCode::OK);
    drop(beta);
}

/// What a handler's `CallerPerms` sees, as `view,edit,any,all`.
async fn perms_of(perms: rustango::auth::permissions::CallerPerms) -> String {
    format!(
        "{},{},{},{}",
        perms.has("doc.view"),
        perms.has("doc.edit"),
        perms.has_any(&["doc.edit", "doc.view"]),
        perms.has_all(&["doc.edit", "doc.view"]),
    )
}

/// Two gates and a handler checking four codenames read them once, on the
/// request's tenant.
#[tokio::test]
async fn a_handler_reads_codenames_once_per_request() {
    use rustango::sql::query_counter::QueryCounter;
    let template = "sqlite:file:xtenant_once_{slug}?mode=memory&cache=shared".to_owned();
    let ctx = context(&template);
    let backends = || -> Vec<Arc<dyn AuthBackend>> { vec![Arc::new(ModelBackend)] };
    let base = Router::new()
        .route("/whoami", get(whoami))
        .require_auth(backends())
        .layer(axum::Extension(ctx.clone()));
    let gated = Router::new()
        .route("/whoami", get(perms_of))
        .require_any_perm(&["doc.view", "doc.edit"])
        .require_perm("doc.view")
        .require_auth(backends())
        .layer(axum::Extension(ctx.clone()));
    let alpha = perm_tenant_db(&template, "alpha").await;
    let _beta = perm_tenant_db(&template, "beta").await;
    rustango::auth::permissions::set_user_perm(
        rustango::auth::permissions::Grantor::System,
        ann(),
        "doc.view",
        true,
        &alpha,
    )
    .await
    .unwrap();

    let send = |app: &Router, host: &'static str| {
        let req = Request::builder()
            .uri("/whoami")
            .header(HOST, host)
            .header(
                header::AUTHORIZATION,
                format!(
                    "Basic {}",
                    b64(&format!(
                        "ann:{pw_s3cret}",
                        pw_s3cret = secrets::password("s3cret")
                    ))
                ),
            )
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        QueryCounter::scope(async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            (
                QueryCounter::current(),
                status,
                String::from_utf8_lossy(&body).into_owned(),
            )
        })
    };
    let (n_base, status, _) = send(&base, "alpha.localhost").await;
    assert_eq!(status, StatusCode::OK);
    let (n_gated, status, body) = send(&gated, "alpha.localhost").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "true,false,true,false")
    );
    assert_eq!(n_gated - n_base, 1, "two gates and a handler, one read");

    // The extractor on its own reads beta's codenames, not alpha's.
    let handler_only = Router::new()
        .route("/whoami", get(perms_of))
        .require_auth(backends())
        .layer(axum::Extension(ctx.clone()));
    let (_, status, body) = send(&handler_only, "beta.localhost").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "false,false,false,false")
    );
    // Without an auth layer there is no caller.
    let anonymous = Router::new()
        .route("/whoami", get(perms_of))
        .layer(axum::Extension(ctx));
    let (_, status, _) = send(&anonymous, "alpha.localhost").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// The decorator gates take the same any-of / all-of rules.
#[tokio::test]
async fn decorator_gates_take_any_and_all_rules() {
    use rustango::auth::decorators::permission_required_or_403;
    use rustango::auth::permissions::{set_user_perm, PermRule};
    let (any, template) = gated_app("deco", |r| {
        r.layer(permission_required_or_403(PermRule::any(&[
            "doc.view", "doc.edit",
        ])))
    });
    let (all, _) = gated_app("deco", |r| {
        r.layer(permission_required_or_403(PermRule::all(&[
            "doc.view", "doc.edit",
        ])))
    });
    let alpha = perm_tenant_db(&template, "alpha").await;
    let _beta = perm_tenant_db(&template, "beta").await;
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        ann(),
        "doc.edit",
        true,
        &alpha,
    )
    .await
    .unwrap();
    assert_eq!(
        call(
            &any,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &any,
            "beta.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &all,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::FORBIDDEN
    );
}

/// A tenant session user reaches `CallerPerms` behind a decorator gate and
/// on an ungated route; a session of beta's tenant reads nothing on alpha.
#[tokio::test]
async fn caller_perms_reads_the_session_user() {
    use rustango::auth::decorators::permission_required_or_403;
    use rustango::auth::permissions::{set_user_perm, Grantor, PermRule};
    let template = "sqlite:file:xtenant_permsession_{slug}?mode=memory&cache=shared".to_owned();
    let alpha = perm_tenant_db(&template, "alpha").await;
    set_user_perm(Grantor::System, ann(), "doc.view", true, &alpha)
        .await
        .unwrap();
    let ann_row = ann_id(&alpha).await;
    let ctx = context(&template);
    let gated = Router::new()
        .route("/whoami", get(perms_of))
        .layer(permission_required_or_403(PermRule::from(["doc.view"])))
        .layer(axum::Extension(ctx.clone()));
    let open = Router::new()
        .route("/whoami", get(perms_of))
        .layer(axum::Extension(ctx));
    for app in [&gated, &open] {
        let req = get_alpha("/whoami")
            .header(header::COOKIE, session_cookie(&ann_row))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            send(app, req).await,
            (StatusCode::OK, "true,false,true,false".to_owned())
        );
        let anonymous = get_alpha("/whoami").body(Body::empty()).unwrap();
        assert_ne!(send(app, anonymous).await.0, StatusCode::OK);
    }
    // A credential bound to another tenant is refused, not read on alpha.
    let foreign = open.layer(axum::Extension(rustango::core::tenant::TenantSlug::new(
        2, "beta",
    )));
    let req = get_alpha("/whoami")
        .header(header::COOKIE, session_cookie(&ann_row))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&foreign, req).await.0, StatusCode::FORBIDDEN);
}

/// `require_perm` takes a codename, a `String`, an array or a `PermRule`.
#[tokio::test]
async fn require_perm_takes_every_rule_form() {
    use rustango::auth::permissions::{set_user_perm, Grantor, PermRule};
    let (array, template) = gated_app("forms", |r| r.require_perm(["doc.view", "doc.edit"]));
    let (owned, _) = gated_app("forms", |r| r.require_perm(String::from("doc.view")));
    let (any, _) = gated_app("forms", |r| {
        r.require_perm(PermRule::any(&["doc.x", "doc.view"]))
    });
    let alpha = perm_tenant_db(&template, "alpha").await;
    set_user_perm(Grantor::System, ann(), "doc.view", true, &alpha)
        .await
        .unwrap();
    assert_eq!(
        call(
            &array,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &owned,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &any,
            "alpha.localhost",
            &format!("ann:{pw_s3cret}", pw_s3cret = secrets::password("s3cret"))
        )
        .await,
        StatusCode::OK
    );
}

/// The registry does not answer.
#[derive(Clone)]
struct DownResolver;

#[async_trait::async_trait]
impl OrgResolver for DownResolver {
    async fn resolve(
        &self,
        _parts: &axum::http::request::Parts,
        _registry: &rustango::sql::Pool,
    ) -> Result<Option<Org>, TenancyError> {
        Err(TenancyError::Driver(sqlx::Error::Io(
            std::io::Error::other("registry refused"),
        )))
    }
}

/// A failed tenant or session read is an outage: the gates answer 503 with
/// `Retry-After`, not the 401 or login redirect a client takes for "signed out".
#[tokio::test]
async fn a_gate_answers_a_failed_read_with_503() {
    use rustango::auth::decorators::{
        login_required, login_required_or_401, superuser_required_or_403,
    };
    let template = "sqlite:file:xtenant_gatedown_{slug}?mode=memory&cache=shared";
    let alpha = tenant_db(
        &template.replace("{slug}", "alpha"),
        Some(("ann", &secrets::password("s3cret"))),
    )
    .await;
    let ann = ann_id(&alpha).await;
    let cookie = session_cookie(&ann);
    let down = Arc::new(TenantContext::new(
        Arc::new(TenantPools::new(
            rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
        )),
        ChainResolver::new().push(DownResolver),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    let gated = |ctx: Arc<TenantContext<sqlx::Sqlite>>| {
        [
            Router::new()
                .route("/me", get(principal_of))
                .layer(login_required_or_401()),
            Router::new()
                .route("/me", get(principal_of))
                .layer(superuser_required_or_403()),
            Router::new()
                .route("/me", get(principal_of))
                .layer(login_required("/login")),
        ]
        .map(|r| r.layer(axum::Extension(ctx.clone())))
    };
    let check = |apps: [Router; 3], why: &'static str| {
        let cookie = cookie.clone();
        async move {
            for app in apps {
                let req = get_alpha("/me")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.expect("response");
                assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{why}");
                assert!(resp.headers().contains_key(header::RETRY_AFTER), "{why}");
            }
        }
    };
    check(gated(down), "registry down").await;

    // The tenant resolves, but its users table cannot be read.
    sqlx::query("DROP TABLE rustango_users")
        .execute(alpha.as_sqlite().unwrap())
        .await
        .unwrap();
    check(gated(context(template)), "session read failed").await;
}
