//! A tenant ViewSet's hooks see a credential only on the tenant it is bound
//! to, whether the tenant is routed by its own host or by an apex path prefix.

#![cfg(all(feature = "tenancy", feature = "sqlite"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, HOST};
use axum::http::{Request, StatusCode};
use axum::Router;
use rustango::api::viewset::ViewSet;
use rustango::auth::AuthenticatedUser;
use rustango::auth::User;
use rustango::core::tenant::{Org, TenantSlug};
use rustango::core::Model as _;
use rustango::sql::Auto;
use rustango::sql::FetcherPool as _;
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::{
    session::SessionSecret, ChainResolver, OrgResolver, RouterAuthExt, TenancyError, TenantPools,
};
use tower::ServiceExt as _;

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vopt_note")]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
}

/// Only a superuser of this tenant sees a note.
fn superuser_view(parts: &axum::http::request::Parts, _: Option<&serde_json::Value>) -> bool {
    rustango::auth::object_permissions::is_superuser(parts)
}
rustango::register_object_permission!("vopt_note", "view", superuser_view);

/// A registry id per slug, as stored orgs have.
fn org_id(slug: &str) -> i64 {
    match slug {
        "alpha" => 1,
        "beta" => 2,
        _ => 3,
    }
}

fn org(slug: &str) -> Org {
    rustango::testkit::org_with(|o| {
        o.id = Auto::Set(org_id(slug));
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = None;
    })
}

/// `<slug>.localhost` is a tenant's own host; `/<slug>/…` on the apex is a path prefix.
struct HostOrPrefix;

#[async_trait::async_trait]
impl OrgResolver for HostOrPrefix {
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
        if let Some(slug) = host.strip_suffix(".localhost") {
            return Ok(Some(org(slug)));
        }
        let first = parts.uri.path().trim_start_matches('/').split('/').next();
        Ok(first.filter(|s| !s.is_empty() && *s != "api").map(org))
    }
}

/// One router: the host mount at `/api/notes`, the prefix mounts at `/<slug>/api/notes`.
fn app(ns: &str, outer: Option<(AuthenticatedUser, &str)>) -> (Router, String) {
    app_bound(
        ns,
        outer.map(|(u, slug)| (u, TenantSlug::new(org_id(slug), slug))),
    )
}

/// [`app`] with the outer credential bound to any `TenantSlug`.
fn app_bound(ns: &str, outer: Option<(AuthenticatedUser, TenantSlug)>) -> (Router, String) {
    app_layered(ns, |router| match outer {
        // An app layer that already decided who the caller is, for one tenant.
        Some((user, tenant)) => router
            .layer(axum::Extension(user))
            .layer(axum::Extension(tenant)),
        None => {
            let backends: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend)];
            router.require_auth(backends)
        }
    })
}

/// The tenant routes, with `outer` deciding who the caller is.
fn app_layered(ns: &str, outer: impl FnOnce(Router) -> Router) -> (Router, String) {
    let template = format!("sqlite:file:vopt_{ns}_{{slug}}?mode=memory&cache=shared");
    let pools = Arc::new(
        TenantPools::new(
            rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite"),
        )
        .url_template(&template),
    );
    let ctx = Arc::new(TenantContext::new(
        pools,
        ChainResolver::new().push(HostOrPrefix),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    let vs = || ViewSet::for_model(Note::SCHEMA, &["id", "title"]).allow_anonymous();
    let users =
        || ViewSet::for_model(User::SCHEMA, &["id", "username", "is_superuser"]).allow_anonymous();
    let router = Router::new()
        .merge(vs().tenant_router("/api/notes"))
        .merge(vs().tenant_router("/alpha/api/notes"))
        .merge(vs().tenant_router("/beta/api/notes"))
        .merge(users().tenant_router("/api/users"))
        .merge(users().tenant_router("/beta/api/users"));
    (outer(router).layer(axum::Extension(ctx)), template)
}

/// A tenant database with one note and one superuser `ann`.
async fn tenant(url: &str) -> rustango::sql::Pool {
    let pool = rustango::sql::Pool::connect(url).await.expect("tenant db");
    rustango::testkit::create_tables_for::<rustango::auth::User>(&pool)
        .await
        .expect("users");
    rustango::testkit::create_tables_for::<Note>(&pool)
        .await
        .expect("notes");
    let mut ann = rustango::testkit::user();
    ann.username = "ann".into();
    ann.password_hash =
        rustango::auth::passwords::hash(&secrets::password("s3cret")).expect("hash");
    ann.is_superuser = true;
    ann.insert(&pool).await.expect("ann");
    let mut bob = rustango::testkit::user();
    bob.username = "bob".into();
    bob.insert(&pool).await.expect("bob");
    let mut note = Note {
        id: Auto::default(),
        title: "n".into(),
    };
    note.insert(&pool).await.expect("note");
    pool
}

/// `count` of a list, or the status when it is not a 200.
async fn count(
    app: &Router,
    host: &str,
    path: &str,
    basic: Option<&str>,
) -> Result<i64, StatusCode> {
    use base64::Engine as _;
    let mut req = Request::builder().uri(path).header(HOST, host);
    if let Some(b) = basic {
        let enc = base64::engine::general_purpose::STANDARD.encode(b);
        req = req.header(AUTHORIZATION, format!("Basic {enc}"));
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    if res.status() != StatusCode::OK {
        return Err(res.status());
    }
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    Ok(body["count"].as_i64().expect("count"))
}

/// A superuser of `alpha` is one there, by host or by prefix, and refused on `beta`.
#[tokio::test]
async fn a_credential_counts_only_on_its_own_tenant() {
    let su = AuthenticatedUser::new(rustango::auth::UserId::new(1), "ann").superuser(true);
    let (app, template) = app("outer", Some((su, "alpha")));
    let _alpha = tenant(&template.replace("{slug}", "alpha")).await;
    let _beta = tenant(&template.replace("{slug}", "beta")).await;
    // Own host, then apex + path prefix.
    assert_eq!(
        count(&app, "alpha.localhost", "/api/notes", None).await,
        Ok(1)
    );
    assert_eq!(
        count(&app, "apex.test", "/alpha/api/notes", None).await,
        Ok(1)
    );
    assert_eq!(
        count(&app, "beta.localhost", "/api/notes", None).await,
        Err(StatusCode::FORBIDDEN)
    );
    assert_eq!(
        count(&app, "apex.test", "/beta/api/notes", None).await,
        Err(StatusCode::FORBIDDEN)
    );
}

/// A credential bound to `alpha` is refused on `beta`, by host or prefix:
/// it cannot grant superuser there through the field rules.
#[tokio::test]
async fn a_credential_for_another_tenant_cannot_write() {
    let su = AuthenticatedUser::new(rustango::auth::UserId::new(1), "ann").superuser(true);
    let (app, template) = app("write", Some((su, "alpha")));
    let _alpha = tenant(&template.replace("{slug}", "alpha")).await;
    let beta = tenant(&template.replace("{slug}", "beta")).await;
    let bob = User::objects()
        .filter("username", "bob")
        .fetch(&beta)
        .await
        .expect("bob")
        .remove(0);
    let id = *bob.id.get().expect("pk");
    for (host, path) in [
        ("beta.localhost", format!("/api/users/{id}")),
        ("apex.test", format!("/beta/api/users/{id}")),
    ] {
        let req = Request::builder()
            .method("PATCH")
            .uri(&path)
            .header(HOST, host)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"is_superuser": true}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{host}{path}");
    }
    let bob = User::objects()
        .filter("username", "bob")
        .fetch(&beta)
        .await
        .expect("bob")
        .remove(0);
    assert!(!bob.is_superuser, "alpha's superuser promoted a beta user");
}

/// An agent is never an API superuser, even on its own tenant: it cannot
/// change that tenant's superuser row, where the tenant's superuser can.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn an_agent_is_never_an_api_superuser_on_its_tenant() {
    let alpha = || TenantSlug::new(org_id("alpha"), "alpha");
    // Owned by `ann`, the superuser whose row it tries to change.
    let agent = rustango::mcp::auth::McpAgent {
        agent_id: rustango::auth::AgentId::new(5),
        tenant: "alpha".into(),
        org_id: org_id("alpha"),
        skills: Vec::new(),
        tools: Vec::new(),
        user_id: Some(rustango::auth::UserId::new(1)),
        jti: "raw:5".into(),
        secret_prefix: "abcd1234".into(),
    };
    let su = AuthenticatedUser::new(rustango::auth::UserId::new(1), "ann").superuser(true);
    let (as_agent, template) = app_layered("agent", |r| r.layer(axum::Extension(agent)));
    let (as_su, _) = app_bound("agent", Some((su, alpha())));
    let pool = tenant(&template.replace("{slug}", "alpha")).await;
    let ann = User::objects()
        .filter("username", "ann")
        .fetch(&pool)
        .await
        .expect("ann")
        .remove(0);
    let rename = |app: &Router, to: &str| {
        let req = Request::builder()
            .method("PATCH")
            .uri(format!("/api/users/{}", ann.id.get().unwrap()))
            .header(HOST, "alpha.localhost")
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"username": "{to}"}}"#)))
            .unwrap();
        app.clone().oneshot(req)
    };
    let res = rename(&as_agent, "agent-was-here").await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "the agent edited a superuser"
    );
    let res = rename(&as_su, "ann2").await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "the tenant's superuser could not"
    );
}

/// The control through `require_auth`: the tenant's own superuser sees its note.
#[tokio::test]
async fn an_authenticated_superuser_sees_its_tenants_rows() {
    let (app, template) = app("auth", None);
    let _alpha = tenant(&template.replace("{slug}", "alpha")).await;
    let basic = format!("ann:{}", secrets::password("s3cret"));
    let basic = Some(basic.as_str());
    assert_eq!(
        count(&app, "alpha.localhost", "/api/notes", basic).await,
        Ok(1)
    );
    assert_eq!(
        count(&app, "apex.test", "/alpha/api/notes", basic).await,
        Ok(1)
    );
}

/// Stands in for the Builder's dispatcher: the host's tenant marks the request.
fn dispatched(router: Router, slug: &'static str) -> Router {
    router.layer(axum::middleware::from_fn(
        move |mut req: Request<Body>, next: axum::middleware::Next| async move {
            req.extensions_mut()
                .insert(rustango::core::tenant::RequestTenant::Tenant(
                    TenantSlug::new(org_id(slug), slug),
                ));
            next.run(req).await
        },
    ))
}

/// A ViewSet on a fixed pool serves data every tenant shares: a tenant's
/// superuser is nobody there, though the host marks the request with its tenant.
#[tokio::test]
async fn a_tenant_superuser_is_nobody_on_a_shared_pool() {
    let shared = tenant("sqlite:file:vopt_shared?mode=memory&cache=shared").await;
    let su = AuthenticatedUser::new(rustango::auth::UserId::new(1), "ann").superuser(true);
    let router = ViewSet::for_model(Note::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .router("/shared/notes", shared)
        .layer(axum::Extension(su))
        .layer(axum::Extension(TenantSlug::new(org_id("alpha"), "alpha")));
    let app = dispatched(router, "alpha");
    assert_eq!(
        count(&app, "alpha.localhost", "/shared/notes", None).await,
        Ok(0),
        "alpha's superuser saw shared rows as superuser"
    );
}

/// A credential of a purged `alpha` (another org id) is refused on the
/// tenant that reused the slug, as `require_auth` refuses it.
#[tokio::test]
async fn a_credential_of_a_purged_tenant_is_refused_on_its_heir() {
    let su = AuthenticatedUser::new(rustango::auth::UserId::new(1), "ann").superuser(true);
    let (app, template) = app_bound("heir", Some((su, TenantSlug::new(99, "alpha"))));
    let _alpha = tenant(&template.replace("{slug}", "alpha")).await;
    for (host, path) in [
        ("alpha.localhost", "/api/notes"),
        ("apex.test", "/alpha/api/notes"),
    ] {
        assert_eq!(
            count(&app, host, path, None).await,
            Err(StatusCode::FORBIDDEN),
            "{host}{path}"
        );
    }
}
