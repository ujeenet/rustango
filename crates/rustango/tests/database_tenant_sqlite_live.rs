//! End-to-end live test for the `DatabaseTenant<Sqlite>` extractor.
//!
//! Boots a minimal axum router with the
//! [`DatabaseTenantContext<Sqlite>`] installed, fakes the resolver
//! into returning a single in-memory SQLite org, and verifies that a
//! handler can both read the org and run a query through the
//! tenant's connection.
//!
//! This is the "the extractor actually works end-to-end" test;
//! pairs with the unit-level tests in
//! `database_pools_sqlite_live.rs` which exercise the pool registry
//! directly.

#![cfg(all(feature = "tenancy", feature = "sqlite"))]

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use rustango::core::tenant::{BackendKind, Org};
use rustango::sql::sqlx::{self, Row};
use rustango::tenancy::extractors::{DatabaseTenant, DatabaseTenantContext};
use rustango::tenancy::{ChainResolver, DatabasePools, OrgResolver};
use tower::ServiceExt;

/// Synthetic resolver that always returns the same baked-in Org.
/// Lets the test bypass the registry-DB query the standard resolver
/// chain would issue.
#[derive(Clone)]
struct FixedResolver(Org);

#[async_trait::async_trait]
impl OrgResolver for FixedResolver {
    async fn resolve(
        &self,
        _parts: &axum::http::request::Parts,
        _registry: &rustango::sql::Pool,
    ) -> Result<Option<Org>, rustango::tenancy::TenancyError> {
        Ok(Some(self.0.clone()))
    }
}

fn fake_sqlite_org() -> Org {
    rustango::testkit::org_with(|o| {
        o.id = rustango::sql::Auto::default();
        o.slug = "acme".into();
        o.display_name = "Acme".into();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
    })
}

/// A handler that returns `{slug}:{count}` after running a real query
/// on the tenant's SQLite connection. Proves both halves of the
/// extractor wiring — org metadata and live connection.
async fn handler(mut t: DatabaseTenant<sqlx::Sqlite>) -> impl IntoResponse {
    // The conn deref chain is: DatabaseConn -> PoolConnection ->
    // SqliteConnection. sqlx::Executor is implemented for
    // `&mut SqliteConnection`, so we need three levels of deref.
    let conn = t.conn();
    let row = sqlx::query("SELECT 42 as answer")
        .fetch_one(&mut ***conn)
        .await
        .expect("query");
    let answer: i32 = row.try_get("answer").expect("read answer");
    format!("{}:{}", t.org.slug, answer)
}

#[tokio::test]
async fn full_request_path_through_extractor() {
    let pools: Arc<DatabasePools<sqlx::Sqlite>> = Arc::new(DatabasePools::new(BackendKind::Sqlite));

    let resolver = ChainResolver::new().push(FixedResolver(fake_sqlite_org()));

    // Build a minimal context. The session secrets are unused in this
    // test (no auth on the route), but the type forces us to provide
    // them. Use throw-away dev bytes.
    let ctx = Arc::new(DatabaseTenantContext {
        pools,
        resolver,
        session_secret: rustango::tenancy::session::SessionSecret::from_bytes(
            b"test_tenant_session_secret_32by!".to_vec(),
        ),
        operator_secret: rustango::tenancy::session::SessionSecret::from_bytes(
            b"test_oper_session_secret____32b!".to_vec(),
        ),
        // The resolver above never touches the registry pool, but
        // the type still requires us to pass one. Use a SQLite
        // in-memory pool — proves the Pool enum accepts non-Postgres
        // variants for the registry (v0.34 B.2).
        registry: rustango::sql::Pool::Sqlite(
            sqlx::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite pool"),
        ),
    });

    let app: Router =
        Router::new()
            .route("/whoami", get(handler))
            .layer(axum::middleware::from_fn(
                move |mut req: Request, next: axum::middleware::Next| {
                    let ctx = ctx.clone();
                    async move {
                        req.extensions_mut().insert(ctx);
                        next.run(req).await
                    }
                },
            ));

    let req = Request::builder()
        .uri("/whoami")
        .body(Body::empty())
        .expect("build req");
    let resp = app.oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = std::str::from_utf8(&body).expect("utf8");
    assert_eq!(text, "acme:42");
}

/// Picks the org from the `x-tenant` header, each with its own database.
#[derive(Clone)]
struct HeaderResolver;

#[async_trait::async_trait]
impl OrgResolver for HeaderResolver {
    async fn resolve(
        &self,
        parts: &axum::http::request::Parts,
        _registry: &rustango::sql::Pool,
    ) -> Result<Option<Org>, rustango::tenancy::TenancyError> {
        let slug = parts
            .headers
            .get("x-tenant")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        Ok(Some({
            let mut o = fake_sqlite_org();
            o.slug = slug.into();
            o.database_url = None;
            o
        }))
    }
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "dts_posts")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

/// The `sqlite_tenant_demo` handler: ORM writes and reads on the tenant pool.
async fn orm_handler(t: rustango::tenancy::extractors::TenantScope) -> String {
    use rustango::core::Model as _;
    use rustango::sql::CounterPool as _;
    let pool = t.pool();
    let ddl = rustango::migrate::ddl::create_table_if_not_exists_sql_with_dialect(
        pool.dialect(),
        Post::SCHEMA,
    );
    rustango::sql::raw_execute_pool(pool, &ddl, Vec::new())
        .await
        .expect("create");
    let mut post = Post {
        id: rustango::sql::Auto::default(),
        title: "hello".into(),
    };
    post.insert(pool).await.expect("insert");
    let n = Post::objects().count(pool).await.expect("count");
    format!("{}:{n}", t.org.slug)
}

/// Each tenant's ORM writes land in its own database only.
#[tokio::test]
async fn orm_writes_through_the_tenant_pool_stay_in_that_tenant() {
    let pools = Arc::new(
        DatabasePools::<sqlx::Sqlite>::new(BackendKind::Sqlite)
            .with_url_template("sqlite:file:dts_orm_{slug}?mode=memory&cache=shared"),
    );
    let ctx = Arc::new(DatabaseTenantContext {
        pools,
        resolver: ChainResolver::new().push(HeaderResolver),
        session_secret: rustango::tenancy::session::SessionSecret::from_bytes(vec![7; 32]),
        operator_secret: rustango::tenancy::session::SessionSecret::from_bytes(vec![8; 32]),
        registry: rustango::sql::Pool::Sqlite(
            sqlx::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy sqlite pool"),
        ),
    });
    let app: Router =
        Router::new()
            .route("/whoami", get(orm_handler))
            .layer(axum::middleware::from_fn(
                move |mut req: Request, next: axum::middleware::Next| {
                    let ctx = ctx.clone();
                    async move {
                        req.extensions_mut().insert(ctx);
                        next.run(req).await
                    }
                },
            ));
    let mut seen = Vec::new();
    for slug in ["acme", "acme", "beta"] {
        let req = Request::builder()
            .uri("/whoami")
            .header("x-tenant", slug)
            .body(Body::empty())
            .expect("build req");
        let resp = app.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        seen.push(String::from_utf8(body.to_vec()).expect("utf8"));
    }
    assert_eq!(seen, ["acme:1", "acme:2", "beta:1"]);
}
