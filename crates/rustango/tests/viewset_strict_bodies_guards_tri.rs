//! `strict_bodies(true)` with a serializer `source` rename, a pinned field
//! and a superuser-only field.

#![cfg(all(
    feature = "serializer",
    feature = "admin",
    feature = "tenancy",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use rustango::api::viewset::{ViewSet, ViewSetFilter, WritePin};
use rustango::auth::AuthenticatedUser;
use rustango::core::Model as _;
use rustango::core::ModelSchema;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model, Serializer};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vssbg_doc", app = "vssbg")]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64, blank, default = "''")]
    pub memo: String,
    #[rustango(default = "0")]
    pub owner_id: i64,
    #[rustango(default = "0")]
    pub tier: i64,
}

rustango::register_admin_superuser_fields!(Doc, Change, [tier]);
rustango::register_admin_superuser_fields!(Doc, Add, [tier]);

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Doc)]
struct DocSerializer {
    pub id: Auto<i64>,
    /// JSON key `remark`, model field `memo`.
    #[serializer(source = "memo")]
    pub remark: String,
}

struct PinOwner;

impl ViewSetFilter for PinOwner {
    fn filter(
        &self,
        _p: &std::collections::HashMap<String, String>,
        _s: &'static ModelSchema,
    ) -> Vec<rustango::core::WhereExpr> {
        Vec::new()
    }

    fn write_pins(
        &self,
        _parts: &axum::http::request::Parts,
        _s: &'static ModelSchema,
    ) -> Vec<WritePin> {
        vec![WritePin::field("owner_id", 7_i64)]
    }
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Doc>(pool).await;
}

async fn call(app: Router, method: Method, uri: &str, body: &str) -> (StatusCode, String) {
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn docs() -> ViewSet {
    ViewSet::for_model(Doc::SCHEMA, &["id", "memo", "owner_id", "tier"])
        .strict_bodies(true)
        .allow_anonymous()
}

/// The public key is read, the model column behind it is not.
async fn source_rename(pool: &Pool) {
    let app = || {
        docs()
            .serializer::<DocSerializer>()
            .router("/docs", pool.clone())
    };
    let (s, b) = call(app(), Method::POST, "/docs", r#"{"remark":"hi"}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = call(app(), Method::POST, "/docs", r#"{"memo":"hi"}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("memo"), "{b}");
}

/// A pinned column is server-owned: a body naming it is refused.
async fn pinned_field(pool: &Pool) {
    let app = || {
        docs()
            .filter_backend(PinOwner)
            .router("/docs", pool.clone())
    };
    let (s, b) = call(app(), Method::POST, "/docs", r#"{"memo":"hi"}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = call(
        app(),
        Method::POST,
        "/docs",
        r#"{"memo":"hi","owner_id":1}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("owner_id"), "{b}");
}

fn as_caller(pool: &Pool, superuser: bool) -> Router {
    docs().router("/docs", pool.clone()).layer(axum::Extension(
        AuthenticatedUser::new(rustango::auth::UserId::new(1), "caller").superuser(superuser),
    ))
}

/// A member naming a superuser-only field is refused, not silently dropped;
/// a superuser may write it.
async fn superuser_only_field(pool: &Pool) {
    let (s, b) = call(
        as_caller(pool, false),
        Method::POST,
        "/docs",
        r#"{"tier":2}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("tier"), "{b}");
    let (s, b) = call(
        as_caller(pool, true),
        Method::POST,
        "/docs",
        r#"{"memo":"x","tier":2}"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = call(
        as_caller(pool, false),
        Method::PATCH,
        "/docs/1",
        r#"{"tier":3}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("tier"), "{b}");
    let (s, b) = call(
        as_caller(pool, true),
        Method::PATCH,
        "/docs/1",
        r#"{"tier":3}"#,
    )
    .await;
    assert!(s.is_success(), "{s}: {b}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [source_rename, pinned_field, superuser_only_field],
}
