//! `CachePageLayer` must not share a page between tenants that the
//! resolver tells apart by something other than `Host` (#1674).
//!
//! One Host, the standard chain plus `X-Org`, which picks the tenant.

#![cfg(all(feature = "cache-page", feature = "tenancy", feature = "sqlite"))]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use axum::routing::get;
use axum::{Extension, Router};
use http_body_util::BodyExt as _;
use rustango::cache::page::CachePageLayer;
use rustango::cache::InMemoryCache;
use rustango::core::tenant::Org;
use rustango::sql::{sqlx, Pool};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::{
    session::SessionSecret, ChainResolver, HeaderResolver, OrgResolver, TenancyError, TenantPools,
};
use tower::ServiceExt as _;

async fn registry() -> Pool {
    let pool: Pool = rustango::sql::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("connect")
        .into();
    rustango::testkit::create_tables_for::<Org>(&pool)
        .await
        .expect("orgs table");
    for slug in ["acme", "globex"] {
        let mut org = rustango::testkit::org_with(|o| {
            o.slug = slug.to_owned();
            o.display_name = slug.to_owned();
            o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        });
        org.insert(&pool).await.expect("insert org");
    }
    pool
}

async fn context() -> Arc<TenantContext<sqlx::Sqlite>> {
    context_with(ChainResolver::standard("app.test").push(HeaderResolver::default())).await
}

async fn context_with(resolver: ChainResolver) -> Arc<TenantContext<sqlx::Sqlite>> {
    Arc::new(TenantContext::new(
        Arc::new(TenantPools::new(
            registry()
                .await
                .as_sqlite()
                .expect("a SQLite registry")
                .clone(),
        )),
        resolver,
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ))
}

/// The page names the tenant it was rendered for, and counts renders.
fn page(hits: Arc<AtomicU32>) -> Router {
    Router::new().route(
        "/page",
        get(move |headers: HeaderMap| {
            let hits = hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                headers
                    .get("x-org")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            }
        }),
    )
}

async fn fetch(app: &Router, org: &str) -> String {
    let req = Request::get("/page")
        .header("host", "app.test")
        .header("x-org", org)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap()
}

/// The builder's order: the tenant context wraps the user's layers.
#[tokio::test]
async fn header_resolved_tenants_get_their_own_page() {
    let hits = Arc::new(AtomicU32::new(0));
    let app = page(hits.clone())
        .layer(CachePageLayer::new(Arc::new(InMemoryCache::new())))
        .layer(Extension(context().await));

    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(
        fetch(&app, "globex").await,
        "globex",
        "globex got acme's page"
    );
    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "same tenant still hits");
}

/// Outside the tenant context the layer cannot tell tenants apart, so
/// it must not serve a shared hit.
#[tokio::test]
async fn no_tenant_context_means_no_shared_hit() {
    let hits = Arc::new(AtomicU32::new(0));
    let app = page(hits.clone())
        .layer(Extension(context().await))
        .layer(CachePageLayer::new(Arc::new(InMemoryCache::new())));

    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(
        fetch(&app, "globex").await,
        "globex",
        "globex got acme's page"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// `tenant_agnostic` restores plain Host-keyed caching.
#[tokio::test]
async fn tenant_agnostic_route_caches_without_a_context() {
    let hits = Arc::new(AtomicU32::new(0));
    let app = page(hits.clone())
        .layer(CachePageLayer::new(Arc::new(InMemoryCache::new())).tenant_agnostic(true));

    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// Errs on `x-fail`, else matches no tenant; counts calls.
struct TestResolver(Arc<AtomicU32>);

#[async_trait::async_trait]
impl OrgResolver for TestResolver {
    async fn resolve(
        &self,
        parts: &axum::http::request::Parts,
        _registry: &Pool,
    ) -> Result<Option<Org>, TenancyError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if parts.headers.contains_key("x-fail") {
            return Err(TenancyError::Resolution("boom".into()));
        }
        Ok(None)
    }
}

fn app_with(hits: Arc<AtomicU32>, ctx: Arc<TenantContext<sqlx::Sqlite>>) -> Router {
    page(hits)
        .layer(CachePageLayer::new(Arc::new(InMemoryCache::new())))
        .layer(Extension(ctx))
}

async fn get_with(app: &Router, header: Option<(&str, &str)>) {
    let mut req = Request::get("/page").header("host", "app.test");
    if let Some((k, v)) = header {
        req = req.header(k, v);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
}

/// A resolver error must not produce a shared hit.
#[tokio::test]
async fn resolver_error_is_not_cached() {
    let hits = Arc::new(AtomicU32::new(0));
    let resolver = ChainResolver::new().push(TestResolver(Arc::new(AtomicU32::new(0))));
    let app = app_with(hits.clone(), context_with(resolver).await);
    get_with(&app, Some(("x-fail", "1"))).await;
    get_with(&app, Some(("x-fail", "1"))).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// No matching tenant is never cached: the page may vary on an input
/// the resolver ignored (#2045).
#[tokio::test]
async fn unresolved_tenant_gets_no_cached_page() {
    let hits = Arc::new(AtomicU32::new(0));
    let resolver = ChainResolver::new().push(TestResolver(Arc::new(AtomicU32::new(0))));
    let app = app_with(hits.clone(), context_with(resolver).await);
    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(
        fetch(&app, "globex").await,
        "globex",
        "globex got acme's page"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// A `TenantSlug` already on the request is used; the resolver is not asked.
#[tokio::test]
async fn tenant_slug_extension_skips_resolution() {
    use rustango::core::tenant::TenantSlug;
    let calls = Arc::new(AtomicU32::new(0));
    let resolver = ChainResolver::new().push(TestResolver(calls.clone()));
    let ctx = context_with(resolver).await;
    let hits = Arc::new(AtomicU32::new(0));
    let layer = CachePageLayer::new(Arc::new(InMemoryCache::new()));
    let acme = page(hits.clone())
        .layer(layer.clone())
        .layer(Extension(TenantSlug::new(1, "acme")))
        .layer(Extension(ctx.clone()));
    let globex = page(hits.clone())
        .layer(layer)
        .layer(Extension(TenantSlug::new(2, "globex")))
        .layer(Extension(ctx));
    get_with(&acme, None).await;
    get_with(&acme, None).await;
    get_with(&globex, None).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0, "resolver was asked");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one render per tenant");
}

/// With no `Host` header (HTTP/2) the URI authority keys the page.
#[tokio::test]
async fn authority_keys_the_page_without_a_host_header() {
    let app = Router::new()
        .route(
            "/page",
            get(|uri: axum::http::Uri| async move {
                uri.authority().map(|a| a.to_string()).unwrap_or_default()
            }),
        )
        .layer(CachePageLayer::new(Arc::new(InMemoryCache::new())).tenant_agnostic(true));
    for host in ["a.test", "b.test"] {
        let req = Request::get(format!("http://{host}/page"))
            .body(Body::empty())
            .unwrap();
        let body = app.clone().oneshot(req).await.unwrap().into_body();
        let body = body.collect().await.unwrap().to_bytes();
        assert_eq!(body, host.as_bytes(), "{host} got another host's page");
    }
}

/// Mounted through the real server builder (`TenantContext` path).
#[tokio::test]
async fn server_builder_keys_the_page_on_the_tenant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let sq = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    let pool = Pool::Sqlite(sq.clone());
    rustango::testkit::create_tables_for::<Org>(&pool)
        .await
        .expect("orgs");
    for slug in ["acme", "globex"] {
        let mut org = rustango::testkit::org_with(|o| {
            o.slug = slug.to_owned();
            o.display_name = slug.to_owned();
            o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        });
        org.insert(&pool).await.expect("insert org");
    }
    let hits = Arc::new(AtomicU32::new(0));
    let api = page(hits.clone()).layer(CachePageLayer::new(Arc::new(InMemoryCache::new())));
    let app = rustango::server::Builder::<sqlx::Sqlite>::from_pool(sq, url, "localhost")
        .header_resolver(HeaderResolver::default())
        .api(api)
        .into_router()
        .await
        .expect("assemble");

    for org in ["acme", "globex", "acme"] {
        let req = Request::get("/page")
            .header("host", "shared.localhost")
            .header("x-org", org)
            .body(Body::empty())
            .unwrap();
        let body = app.clone().oneshot(req).await.unwrap().into_body();
        let body = body.collect().await.unwrap().to_bytes();
        assert_eq!(body, org.as_bytes(), "{org} got another tenant's page");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// `invalidate` with the tenant purges only that tenant's page (#2252).
#[tokio::test]
async fn invalidate_purges_one_tenants_page() {
    use rustango::cache::page::PageKey;
    let hits = Arc::new(AtomicU32::new(0));
    let layer = CachePageLayer::new(Arc::new(InMemoryCache::new()));
    let app = page(hits.clone())
        .layer(layer.clone())
        .layer(Extension(context().await));
    fetch(&app, "acme").await;
    fetch(&app, "globex").await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let page = PageKey::new("/page", "app.test")
        .tenant(&rustango::core::tenant::TenantSlug::new(1, "acme"));
    layer.invalidate([&page]).await.unwrap();
    fetch(&app, "globex").await;
    assert_eq!(hits.load(Ordering::SeqCst), 2, "globex was purged");
    fetch(&app, "acme").await;
    assert_eq!(hits.load(Ordering::SeqCst), 3, "acme was not purged");
}

/// A tenant that reuses a purged tenant's slug never gets its cached page:
/// keys hold the org id, which the new tenant does not share.
#[tokio::test]
async fn a_reused_slug_does_not_get_the_purged_tenants_page() {
    use rustango::sql::FetcherPool as _;
    let hits = Arc::new(AtomicU32::new(0));
    let ctx = context().await;
    let registry = ctx.pools.registry_pool();
    let app = page(hits.clone())
        .layer(CachePageLayer::new(Arc::new(InMemoryCache::new())))
        .layer(Extension(ctx));
    fetch(&app, "acme").await;
    fetch(&app, "acme").await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "acme hits its own page");

    let old = Org::objects()
        .filter("slug", "acme")
        .fetch(&registry)
        .await
        .unwrap()
        .remove(0);
    old.delete(&registry).await.unwrap();
    let mut heir = rustango::testkit::org_with(|o| {
        o.slug = "acme".into();
        o.display_name = "acme".into();
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
    });
    heir.insert(&registry).await.unwrap();
    assert_ne!(heir.id.get(), old.id.get());
    rustango::tenancy::invalidate_org_cache();

    fetch(&app, "acme").await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "the heir got the purged page"
    );
}

/// Hand-built `TenantSlug`s that share an id keep their own pages by slug.
#[tokio::test]
async fn one_org_id_under_two_slugs_does_not_share_a_page() {
    use rustango::core::tenant::TenantSlug;
    let hits = Arc::new(AtomicU32::new(0));
    let layer = CachePageLayer::new(Arc::new(InMemoryCache::new()));
    let ctx = context().await;
    let acme = page(hits.clone())
        .layer(layer.clone())
        .layer(Extension(TenantSlug::new(0, "acme")))
        .layer(Extension(ctx.clone()));
    let globex = page(hits.clone())
        .layer(layer)
        .layer(Extension(TenantSlug::new(0, "globex")))
        .layer(Extension(ctx));
    get_with(&acme, None).await;
    get_with(&globex, None).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2, "globex got acme's page");
}

/// Stands in for the Builder's dispatcher: marks the request from `x-org`.
fn marked(app: Router) -> Router {
    use rustango::core::tenant::{RequestTenant, TenantSlug};
    app.layer(axum::middleware::from_fn(
        |mut req: Request<Body>, next: axum::middleware::Next| async move {
            let tenant = match req.headers().get("x-org").and_then(|v| v.to_str().ok()) {
                Some("global") => RequestTenant::Global,
                Some("acme") => RequestTenant::Tenant(TenantSlug::new(1, "acme")),
                Some("globex") => RequestTenant::Tenant(TenantSlug::new(2, "globex")),
                _ => RequestTenant::Unknown,
            };
            req.extensions_mut().insert(tenant);
            next.run(req).await
        },
    ))
}

/// The dispatcher's answer is read, not resolved again: no context needed.
#[tokio::test]
async fn a_marked_tenant_gets_its_own_page_without_a_context() {
    let hits = Arc::new(AtomicU32::new(0));
    let app = marked(page(hits.clone()).layer(CachePageLayer::new(Arc::new(InMemoryCache::new()))));
    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(
        fetch(&app, "globex").await,
        "globex",
        "globex got acme's page"
    );
    assert_eq!(fetch(&app, "acme").await, "acme");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "same tenant still hits");
    // Unknown never shares.
    fetch(&app, "nobody").await;
    fetch(&app, "nobody").await;
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}

/// The console and the unresolved router are marked `Global`: one page for all.
#[tokio::test]
async fn a_global_request_is_cached_without_a_context() {
    let hits = Arc::new(AtomicU32::new(0));
    let app = marked(page(hits.clone()).layer(CachePageLayer::new(Arc::new(InMemoryCache::new()))));
    fetch(&app, "global").await;
    fetch(&app, "global").await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
