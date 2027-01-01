//! What a library crate reads through the public API: the project's
//! migrations engine and root, and a `TenantScope`'s registry pool and
//! session key on any registry backend.

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "sqlite"))]

use std::any::Any;
#[cfg(feature = "config")]
use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use axum::Router;
use rustango::auth::signed_cookie::sign;
use rustango::core::tenant::{BackendKind, Org, StorageMode};
#[cfg(feature = "config")]
use rustango::migrate::{project_root_of, ProjectEngine};
use rustango::sql::{sqlx, FetcherPool as _, Pool};
use rustango::tenancy::extractors::{TenantContext, TenantScope};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::{ChainResolver, SubdomainResolver, TenantPools};
use rustango::{testkit, tri_dialect_test};
use tower::ServiceExt as _;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

#[cfg(feature = "config")]
const V1_FILE: &str =
    r#"{"name": "0001_a", "created_at": "", "snapshot": {"tables": []}, "forward": []}"#;

#[cfg(feature = "config")]
fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A project with no migration file yet reads as the engine its config declares.
#[cfg(feature = "config")]
#[test]
fn a_fresh_project_reads_as_its_declared_engine() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    assert_eq!(project_root_of(&dir), tmp.path());
    assert_eq!(ProjectEngine::of_project(&dir).unwrap(), ProjectEngine::V1);

    write(
        &tmp.path().join("config/default.toml"),
        "[migrate]\nengine = \"v2\"\n",
    );
    assert_eq!(
        ProjectEngine::of_project(&dir).unwrap(),
        ProjectEngine::V2 { files: Vec::new() }
    );

    // Files decide once there are any, so `dbmigrate adopt` can switch it.
    write(&dir.join("0001_a.json"), V1_FILE);
    assert_eq!(ProjectEngine::of_project(&dir).unwrap(), ProjectEngine::V1);
}

#[cfg(feature = "config")]
#[test]
fn an_unknown_declared_engine_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        &tmp.path().join("config/default.toml"),
        "[migrate]\nengine = \"v3\"\n",
    );
    let err = ProjectEngine::of_project(&tmp.path().join("migrations")).unwrap_err();
    assert!(err.to_string().contains("v3"), "{err}");
}

async fn setup(_: &Pool) {}

/// A registry of its own on `backend`'s server; the guard drops it.
async fn registry(backend: &Pool, dir: &Path) -> (Pool, Option<Box<dyn Any>>) {
    let (url, guard): (String, Option<Box<dyn Any>>) = match backend {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => {
            let db = scratch_db::ScratchDb::create(
                &std::env::var("DATABASE_URL").unwrap(),
                "rustango_libacc",
            )
            .await;
            (db.url().to_owned(), Some(Box::new(db)))
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => {
            let db = scratch_db::ScratchDb::create(
                &std::env::var("MYSQL_TEST_URL").unwrap(),
                "rustango_libacc",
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
    testkit::migrate_framework(&pool)
        .await
        .expect("registry tables");
    (pool, guard)
}

/// The registry's dialect, the orgs read through it, and a tag signed with the key.
async fn probe(t: TenantScope) -> String {
    let orgs = Org::objects().fetch(t.registry()).await.expect("orgs");
    let slugs: Vec<String> = orgs.into_iter().map(|o| o.slug).collect();
    format!(
        "{:?}:{}:{:x?}",
        t.registry().dialect().kind(),
        slugs.join(","),
        sign(t.session_secret(), b"probe")
    )
}

/// `TenantScope` serves the registry on `backend` and its context's key.
async fn scope_reads_registry_and_key(backend: &Pool) {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _guard) = registry(backend, dir.path()).await;
    // Provisioned: a tenant pool never creates its file.
    std::fs::File::create(dir.path().join("acme.db")).expect("tenant file");
    let tenant_url = format!("sqlite://{}?mode=rwc", dir.path().join("acme.db").display());
    let mut org = testkit::org_with(|o| {
        o.slug = "acme".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some(tenant_url);
        o.host_pattern = Some("acme.app.test".into());
    });
    org.insert(&registry).await.expect("seed org");

    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::with_registry(registry.clone()));
    let secret = SessionSecret::from_bytes(b"library-accessors-session-key-32".to_vec());
    let operator = SessionSecret::from_bytes(b"library-accessors-operator-key-32".to_vec());
    let want = format!(
        "{:?}:acme:{:x?}",
        backend.dialect().kind(),
        sign(&secret, b"probe")
    );
    let ctx = Arc::new(TenantContext::<sqlx::Sqlite>::new(
        pools,
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
        secret,
        operator,
    ));
    let app = Router::new()
        .route("/probe", get(probe))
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
            Request::get("/probe")
                .header("host", "acme.app.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
        .await
        .unwrap();
    assert_eq!(
        (status, String::from_utf8_lossy(&body).into_owned()),
        (200, want)
    );
}

tri_dialect_test!(setup: setup, scenarios: [scope_reads_registry_and_key]);
