//! SQLite tenants listed in a registry on any backend: `TenantPools::with_registry`
//! resolves the org from that registry, and the held `TenantConn` runs the ORM's
//! `_on` calls on the tenant's SQLite database.

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "sqlite"))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use axum::Router;
use rustango::core::tenant::{BackendKind, StorageMode};
use rustango::sql::{sqlx, Pool};
use rustango::tenancy::extractors::{Tenant, TenantContext};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::{ChainResolver, SubdomainResolver, TenantPools};
use rustango::tri_dialect_test;
use tower::ServiceExt as _;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

#[derive(rustango::Model)]
#[rustango(table = "mixed_registry_note")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32)]
    pub body: String,
}

async fn setup(_: &Pool) {}

/// A registry of its own on `backend`'s server; the guard drops it.
async fn registry(backend: &Pool, dir: &std::path::Path) -> (Pool, Option<Box<dyn std::any::Any>>) {
    let (url, guard): (String, Option<Box<dyn std::any::Any>>) = match backend {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => {
            let db = scratch_db::ScratchDb::create(
                &std::env::var("DATABASE_URL").unwrap(),
                "rustango_mixreg",
            )
            .await;
            (db.url().to_owned(), Some(Box::new(db)))
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => {
            let db = scratch_db::ScratchDb::create(
                &std::env::var("MYSQL_TEST_URL").unwrap(),
                "rustango_mixreg",
            )
            .await;
            (db.url().to_owned(), Some(Box::new(db)))
        }
        _ => (
            format!("sqlite://{}?mode=rwc", dir.join("reg.db").display()),
            None,
        ),
    };
    let pool = Pool::connect(&url).await.expect("registry");
    rustango::testkit::migrate_framework(&pool)
        .await
        .expect("registry tables");
    (pool, guard)
}

async fn notes(t: Tenant<sqlx::Sqlite>) -> String {
    let slug = t.org.slug.clone();
    let mut conn = t.into_conn().await.expect("held connection");
    let n = Note::objects()
        .fetch_on(&mut conn)
        .await
        .expect("fetch_on")
        .len();
    format!("{slug}:{n}")
}

/// The org comes from `backend`'s registry; its rows from its SQLite file.
async fn sqlite_tenants_on_any_registry(backend: &Pool) {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _guard) = registry(backend, dir.path()).await;
    let tenant_url = format!("sqlite://{}?mode=rwc", dir.path().join("acme.db").display());
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = "acme".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some(tenant_url.clone());
        o.host_pattern = Some("acme.app.test".into());
    });
    org.insert(&registry).await.expect("seed org");
    let tenant = Pool::connect(&tenant_url).await.expect("tenant");
    rustango::testkit::matrix::fresh_table::<Note>(&tenant).await;
    let note = Note {
        id: 1,
        body: "hello".into(),
    };
    note.insert(&tenant).await.expect("seed note");

    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::with_registry(registry.clone()));
    let secret = SessionSecret::from_bytes(b"mixed-registry-session-secret-32".to_vec());
    let ctx = Arc::new(TenantContext::<sqlx::Sqlite>::new(
        pools,
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
        secret.clone(),
        secret,
    ));
    let app = Router::new()
        .route("/notes", get(notes))
        .layer(axum::middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let ctx = ctx.clone();
                async move {
                    req.extensions_mut().insert(ctx);
                    next.run(req).await
                }
            },
        ));
    let resp = app
        .oneshot(
            Request::get("/notes")
                .header("host", "acme.app.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
        .await
        .unwrap();
    assert_eq!(
        (status.as_u16(), String::from_utf8_lossy(&body).into_owned()),
        (200, "acme:1".to_owned())
    );
}

tri_dialect_test!(setup: setup, scenarios: [sqlite_tenants_on_any_registry]);
