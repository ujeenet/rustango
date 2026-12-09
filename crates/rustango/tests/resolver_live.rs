#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! Live tests for the OrgResolver chain. Spins up a registry with
//! three orgs in mixed config (subdomain, header-only, port-based)
//! and exercises each resolver + the chain composition.
//!
//! Reads `DATABASE_URL`. Skips silently when unset.

use http::request::Parts;
use http::{HeaderName, HeaderValue, Request};
use rustango::core::tenant::StorageMode;
use rustango::migrate;
use rustango::sql::{sqlx, Auto};
use rustango::tenancy::{
    ChainResolver, HeaderResolver, ListenerPort, OrgResolver, PathPrefixResolver, PortResolver,
    SubdomainResolver,
};

use tokio::sync::Mutex;

/// Suite-wide lock. Every test in this file resets the shared PG
/// schema; under cargo's default parallel harness two tests would race
/// on PG's `pg_type_typname_nsp_index` / `pg_class_relname_nsp_index`
/// system-catalog uniques when both try to CREATE/DROP the same table
/// at once.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(
        sqlx::PgPool::connect(&url)
            .await
            .expect("connect to DATABASE_URL"),
    )
}

/// Insert three orgs in different routing modes.
async fn seed_orgs(pool: &sqlx::PgPool) {
    // `SubdomainResolver` caches hostname -> Org. Every test here
    // re-seeds the same schema, so a leftover entry from the previous
    // one would be served instead of the rows just written.
    rustango::testkit::reset_org_cache();
    let mut acme = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "acme".into();
        o.display_name = "ACME".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("acme".into());
        o.host_pattern = Some("acme.app.test".into());
        o.port = None;
        o.path_prefix = Some("/acme".into());
    });
    acme.insert(&pool.clone().into()).await.unwrap();

    // Header-only: no host_pattern, just the slug.
    let mut globex = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "globex".into();
        o.display_name = "Globex".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = Some("env://TENANT_GLOBEX_DB_URL".into());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    globex.insert(&pool.clone().into()).await.unwrap();

    // Port-based: dedicated port 9001, no host or path.
    let mut initech = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "initech".into();
        o.display_name = "Initech".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("initech".into());
        o.host_pattern = None;
        o.port = Some(9001);
        o.path_prefix = None;
    });
    initech.insert(&pool.clone().into()).await.unwrap();

    // Inactive — every resolver should skip.
    let mut frozen = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "frozen".into();
        o.display_name = "Frozen".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("frozen".into());
        o.host_pattern = Some("frozen.app.test".into());
        o.port = None;
        o.path_prefix = None;
        o.active = false;
    });
    frozen.insert(&pool.clone().into()).await.unwrap();
}

fn parts_with_host(host: &str) -> Parts {
    let mut req = Request::builder()
        .uri(format!("http://{host}/"))
        .body(())
        .unwrap();
    req.headers_mut()
        .insert(http::header::HOST, HeaderValue::from_str(host).unwrap());
    req.into_parts().0
}

fn parts_with_uri(uri: &str) -> Parts {
    Request::builder().uri(uri).body(()).unwrap().into_parts().0
}

fn parts_with_header(header: &'static str, value: &str) -> Parts {
    let mut req = Request::builder()
        .uri("http://example.test/")
        .body(())
        .unwrap();
    req.headers_mut().insert(
        HeaderName::from_static(header),
        HeaderValue::from_str(value).unwrap(),
    );
    req.into_parts().0
}

#[tokio::test]
async fn subdomain_resolver_matches_host_pattern() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = SubdomainResolver::new("app.test");
    let parts = parts_with_host("acme.app.test");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert!(org.is_some(), "acme.app.test should resolve to acme");
    assert_eq!(org.unwrap().slug, "acme");

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn subdomain_resolver_apex_returns_none() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = SubdomainResolver::new("app.test");
    // Bare apex: no tenant. Apex hosts only operator UI per the
    // v0.5 design — resolver returns Ok(None).
    let parts = parts_with_host("app.test");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert!(org.is_none(), "apex must NEVER resolve to a tenant");

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn subdomain_resolver_unknown_subdomain_returns_none() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = SubdomainResolver::new("app.test");
    let parts = parts_with_host("ghost.app.test");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert!(org.is_none(), "unknown subdomain → no match");

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn subdomain_resolver_strips_port_from_host_header() {
    // `Host: acme.app.test:8080` should still match host_pattern
    // `acme.app.test`. Common in dev where you bind a non-standard port.
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = SubdomainResolver::new("app.test");
    let parts = parts_with_host("acme.app.test:8080");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(org.unwrap().slug, "acme");

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn subdomain_resolver_skips_inactive_orgs() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = SubdomainResolver::new("app.test");
    // `frozen` has host_pattern set but active=false.
    let parts = parts_with_host("frozen.app.test");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert!(org.is_none(), "inactive orgs must not resolve");

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn path_prefix_resolver_matches_first_segment() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = PathPrefixResolver;
    let parts = parts_with_uri("http://app.test/acme/dashboard");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(org.unwrap().slug, "acme");

    let parts = parts_with_uri("http://app.test/");
    assert!(r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    let parts = parts_with_uri("http://app.test/unknown/x");
    assert!(r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn header_resolver_matches_x_org() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = HeaderResolver::default();
    let parts = parts_with_header("x-org", "globex");
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(org.unwrap().slug, "globex");

    // Unknown slug.
    let parts = parts_with_header("x-org", "ghost");
    assert!(r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    // Empty value.
    let parts = parts_with_header("x-org", "");
    assert!(r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    // No header at all.
    let parts = parts_with_uri("http://app.test/");
    assert!(r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn port_resolver_matches_org_port() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let r = PortResolver;
    // #1856 — the port in an absolute-form request line is the client's choice.
    let parts = parts_with_uri("http://example.test:9001/x");
    assert!(
        r.resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
            .await
            .unwrap()
            .is_none(),
        "the client-sent URI port picked a tenant"
    );

    let mut parts = parts_with_uri("http://example.test/x");
    parts.extensions.insert(ListenerPort(9001));
    let org = r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(org.unwrap().slug, "initech");

    let mut parts = parts_with_uri("http://example.test:9001/x");
    parts.extensions.insert(ListenerPort(8080));
    assert!(r
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn chain_resolver_subdomain_first_then_header() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let chain = ChainResolver::standard("app.test");

    // Subdomain wins when both are present.
    let mut req = Request::builder()
        .uri("http://acme.app.test/")
        .body(())
        .unwrap();
    req.headers_mut().insert(
        http::header::HOST,
        HeaderValue::from_static("acme.app.test"),
    );
    req.headers_mut().insert(
        HeaderName::from_static("x-org"),
        HeaderValue::from_static("globex"),
    );
    let (parts, _) = req.into_parts();
    let org = chain
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(
        org.unwrap().slug,
        "acme",
        "subdomain should win over X-Org in the standard chain"
    );

    // #1856 — no `X-Org` fallback on a host nobody registered.
    let parts = parts_with_header("x-org", "globex");
    assert!(
        chain
            .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
            .await
            .unwrap()
            .is_none(),
        "the standard chain trusted X-Org on an unmatched host"
    );

    // Opting in restores it.
    let opted = ChainResolver::standard("app.test").push(HeaderResolver::default());
    let org = opted
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(org.unwrap().slug, "globex");

    // Path-prefix is NOT in the standard chain — `/acme/x` alone
    // shouldn't resolve.
    let parts = parts_with_uri("http://app.test/acme/x");
    assert!(
        chain
            .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
            .await
            .unwrap()
            .is_none(),
        "PathPrefixResolver must NOT be in the default chain"
    );

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn chain_resolver_with_explicit_path_prefix_opt_in() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let chain = ChainResolver::new()
        .push(SubdomainResolver::new("app.test"))
        .push(PathPrefixResolver);

    // No subdomain match → falls through to path-prefix.
    let parts = parts_with_uri("http://app.test/acme/dashboard");
    let org = chain
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap();
    assert_eq!(org.unwrap().slug, "acme");

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn chain_resolver_returns_none_when_no_resolver_matches() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();
    seed_orgs(&pool).await;

    let chain = ChainResolver::standard("app.test");
    let parts = parts_with_uri("http://app.test/");
    assert!(chain
        .resolve(&parts, &rustango::sql::Pool::Postgres(pool.clone()))
        .await
        .unwrap()
        .is_none());

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}
