//! Two tenants, one router: a credential, a grant or an acting subject of
//! one tenant never counts on the other's host.
//!
//! `alpha` and `beta` are SQLite databases holding the same user ids.

#![cfg(all(feature = "tenancy", feature = "sqlite", feature = "testkit"))]
// `Pool` is single-variant in a sqlite-only build.
#![allow(irrefutable_let_patterns)]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, HOST};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use rustango::api::viewset::{OwnedBy, ViewSet};
use rustango::auth::{permissions, ActingSubject, Principal, SubjectResolver, User, UserId};
use rustango::core::tenant::{Org, TenantSlug};
use rustango::core::Model as _;
use rustango::sql::{sqlx, Auto, Pool};
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::{
    session::SessionSecret, ChainResolver, OrgResolver, RouterAuthExt as _, TenancyError,
    TenantPools,
};
use rustango::{testkit, Model};
use serde_json::Value;
use tower::ServiceExt as _;

/// `Host: <slug>.localhost` → `alpha` (id 1) or `beta` (id 2).
#[derive(Clone)]
struct HostResolver;

#[async_trait::async_trait]
impl OrgResolver for HostResolver {
    async fn resolve(&self, parts: &Parts, _registry: &Pool) -> Result<Option<Org>, TenancyError> {
        let host = parts
            .headers
            .get(HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let id = match host.split('.').next() {
            Some("alpha") => 1,
            Some("beta") => 2,
            Some("down") => return Err(TenancyError::Driver(sqlx::Error::PoolTimedOut)),
            _ => return Ok(None),
        };
        let slug = host.split('.').next().unwrap_or_default().to_owned();
        Ok(Some(testkit::org_with(|o| {
            o.id = Auto::Set(id);
            o.slug = slug.clone();
            o.display_name = slug;
            o.storage_mode = rustango::core::tenant::StorageMode::Database;
            o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
            o.database_url = None;
        })))
    }
}

fn alpha() -> TenantSlug {
    TenantSlug::new(1, "alpha")
}

fn beta() -> TenantSlug {
    TenantSlug::new(2, "beta")
}

/// Both tenant databases, migrated, each with `ann` (id 1) and `bob` (id 2).
/// The pools keep the shared in-memory databases alive.
async fn tenants(ns: &str) -> (Arc<TenantContext<sqlx::Sqlite>>, Pool, Pool) {
    let template = format!("sqlite:file:authx_{ns}_{{slug}}?mode=memory&cache=shared");
    let mut dbs = Vec::new();
    for slug in ["alpha", "beta"] {
        let pool = Pool::connect(&template.replace("{slug}", slug))
            .await
            .expect("tenant db");
        testkit::migrate_framework(&pool)
            .await
            .expect("framework tables");
        let Pool::Sqlite(sq) = &pool else {
            unreachable!("sqlite-only suite")
        };
        let hash = rustango::auth::passwords::hash(&secrets::password("s3cret")).expect("hash");
        for name in ["ann", "bob"] {
            sqlx::query(
                "INSERT INTO rustango_users (username, password_hash, is_superuser, active, created_at) \
                 VALUES (?, ?, 0, 1, datetime('now'))",
            )
            .bind(name)
            .bind(&hash)
            .execute(sq)
            .await
            .expect("seed user");
        }
        dbs.push(pool);
    }
    let pools = Arc::new(
        TenantPools::new(rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"))
            .url_template(&template),
    );
    let ctx = Arc::new(TenantContext::new(
        pools,
        ChainResolver::new().push(HostResolver),
        SessionSecret::from_bytes(b"test_tenant_secret_____32bytes!!".to_vec()),
        SessionSecret::from_bytes(b"test_oper_secret_______32bytes!!".to_vec()),
    ));
    let beta = dbs.pop().expect("beta");
    let alpha = dbs.pop().expect("alpha");
    (ctx, alpha, beta)
}

async fn grant(pool: &Pool, uid: i64, codename: &str) {
    permissions::set_user_perm(
        rustango::auth::permissions::Grantor::System,
        UserId::new(uid),
        codename,
        true,
        pool,
    )
    .await
    .expect("grant");
}

fn backends() -> Vec<Arc<dyn AuthBackend>> {
    vec![Arc::new(ModelBackend)]
}

fn basic(user: &str) -> String {
    use base64::Engine as _;
    let raw = format!(
        "{user}:{pw_s3cret}",
        pw_s3cret = secrets::password("s3cret")
    );
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

async fn get_as(app: &Router, host: &str, uri: &str, user: &str) -> StatusCode {
    let req = Request::builder()
        .uri(uri)
        .header(HOST, host)
        .header(AUTHORIZATION, basic(user))
        .body(Body::empty())
        .expect("request");
    app.clone().oneshot(req).await.expect("response").status()
}

/// The same user id holds a codename in alpha only: beta's ViewSet refuses it.
#[tokio::test]
async fn a_grant_in_one_tenant_does_not_open_the_other() {
    let (ctx, alpha_db, _beta_db) = tenants("vsgrant").await;
    let view = permissions::codename_for::<User>("view");
    grant(&alpha_db, 1, &view).await;
    let app = ViewSet::for_model(User::SCHEMA, &["id", "username"])
        .permissions_for_model::<User>()
        .tenant_router("/users")
        .require_auth(backends())
        .layer(Extension(ctx));
    assert_eq!(
        get_as(&app, "alpha.localhost", "/users", "ann").await,
        StatusCode::OK
    );
    assert_eq!(
        get_as(&app, "beta.localhost", "/users", "ann").await,
        StatusCode::FORBIDDEN
    );
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "authx_invoice", app = "authx")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub customer_id: i64,
    #[rustango(max_length = 50)]
    pub memo: String,
}

/// Every principal acts for customer 7: the lookup trusts the principal.
struct Customer7;

impl SubjectResolver for Customer7 {
    async fn resolve(&self, _p: &Principal, _parts: &mut Parts) -> Option<ActingSubject> {
        Some(ActingSubject::new("customer", 7))
    }
}

/// A GET on `host` as `principal`, set the way an auth layer sets it.
async fn invoices(app: &Router, host: &str, principal: Principal) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .uri("/invoices")
        .header(HOST, host)
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(principal);
    let resp = app.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("body");
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn memos(v: &Value) -> Vec<String> {
    v["results"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| r["memo"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Customer 7 exists in both tenants. Only a principal bound to beta reads
/// beta's customer 7; alpha's and an untenanted one are refused.
#[tokio::test]
async fn an_acting_subject_counts_only_on_its_principals_tenant() {
    let (ctx, alpha_db, beta_db) = tenants("subject").await;
    for (pool, memo) in [(&alpha_db, "alpha-7"), (&beta_db, "beta-7")] {
        testkit::create_tables_for::<Invoice>(pool)
            .await
            .expect("invoice table");
        let mut row = Invoice {
            id: Auto::Unset,
            customer_id: 7,
            memo: memo.to_owned(),
        };
        row.insert(pool).await.expect("seed invoice");
    }
    let app = ViewSet::for_model(Invoice::SCHEMA, &["id", "customer_id", "memo"])
        .allow_anonymous()
        .filter_backend(OwnedBy::subject("customer", "customer_id"))
        .tenant_router("/invoices")
        .resolve_subject(Customer7)
        .layer(Extension(ctx));
    let user = || Principal::user(UserId::new(1));

    let (s, v) = invoices(&app, "beta.localhost", user().tenant(beta())).await;
    assert_eq!((s, memos(&v)), (StatusCode::OK, vec!["beta-7".to_owned()]));

    let (s, v) = invoices(&app, "beta.localhost", user().tenant(alpha())).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "alpha's principal: {v}");

    let (s, v) = invoices(&app, "beta.localhost", user()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "untenanted principal: {v}");
}

/// A credential counts only on its own tenant's host, its superuser bit
/// included, and a registry outage is a 503.
#[cfg(feature = "media")]
#[tokio::test]
async fn media_perms_refuse_another_tenants_credential() {
    use rustango::auth::AuthenticatedUser;
    use rustango::media::router::{media_router_with, MediaPerms};
    use rustango::media::MediaManager;
    use rustango::storage::StorageRegistry;

    let (ctx, alpha_db, beta_db) = tenants("media_bound").await;
    grant(&beta_db, 1, "rustango_media.view").await;
    let manager = MediaManager::new(alpha_db.clone(), StorageRegistry::new());
    let app = media_router_with(manager, MediaPerms::new(alpha_db.clone())).layer(Extension(ctx));
    let get = |host: &'static str, tenant: Option<TenantSlug>, superuser: bool| {
        let mut req = Request::builder()
            .uri("/media/1")
            .header(HOST, host)
            .body(Body::empty())
            .expect("request");
        let user = AuthenticatedUser::new(UserId::new(1), "ann").superuser(superuser);
        req.extensions_mut().insert(user);
        if let Some(t) = tenant {
            req.extensions_mut().insert(t);
        }
        let app = app.clone();
        async move { app.oneshot(req).await.expect("response").status() }
    };
    for superuser in [false, true] {
        // No such row: the policy let it through.
        let own = get("beta.localhost", Some(beta()), superuser).await;
        assert_eq!(own, StatusCode::NOT_FOUND);
        let foreign = get("beta.localhost", Some(alpha()), superuser).await;
        assert_eq!(foreign, StatusCode::FORBIDDEN, "superuser: {superuser}");
        let unbound = get("beta.localhost", None, superuser).await;
        assert_eq!(unbound, StatusCode::FORBIDDEN, "superuser: {superuser}");
    }
    let down = get("down.localhost", Some(beta()), false).await;
    assert_eq!(down, StatusCode::SERVICE_UNAVAILABLE);
}

/// `MediaPerms` mounted on alpha's pool reads beta's grants on beta's host.
#[cfg(feature = "media")]
#[tokio::test]
async fn media_perms_read_the_routed_tenants_grants() {
    use rustango::media::router::{media_router_with, MediaPerms};
    use rustango::media::MediaManager;
    use rustango::storage::{InMemoryStorage, StorageRegistry};

    let (ctx, alpha_db, beta_db) = tenants("media").await;
    // ann may view media in alpha only, bob in beta only.
    grant(&alpha_db, 1, "rustango_media.view").await;
    grant(&beta_db, 2, "rustango_media.view").await;
    let registry = StorageRegistry::new()
        .set("default", Arc::new(InMemoryStorage::new()))
        .with_default("default");
    let manager = MediaManager::new(alpha_db.clone(), registry);
    let app = media_router_with(manager, MediaPerms::new(alpha_db.clone()))
        .require_auth(backends())
        .layer(Extension(ctx));
    let refused = |s: StatusCode| s == StatusCode::FORBIDDEN || s == StatusCode::UNAUTHORIZED;
    assert!(!refused(
        get_as(&app, "alpha.localhost", "/media/1", "ann").await
    ));
    assert_eq!(
        get_as(&app, "beta.localhost", "/media/1", "ann").await,
        StatusCode::FORBIDDEN
    );
    assert!(!refused(
        get_as(&app, "beta.localhost", "/media/1", "bob").await
    ));
}
