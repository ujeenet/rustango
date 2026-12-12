//! `OwnedBy::subject`: rows scoped to the verified acting subject, not the
//! signed-in user, on every action and every backend.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "tenancy"
))]

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{header, Method, Request, StatusCode};
use rustango::api::viewset::{OwnedBy, ViewSet};
use rustango::auth::{ActingSubject, Principal, SubjectResolver, UserId};
use rustango::core::Model as _;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::tenancy::middleware::RouterAuthExt as _;
use rustango::{tri_dialect_test, Model};
use serde_json::Value;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_subject_invoice")]
#[rustango(app = "vs_subject_tri")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub customer_id: i64,
    #[rustango(max_length = 50)]
    pub memo: String,
}

/// Customers 10 and 20, acted for by users 1 and 2. User 3 acts for nobody.
const A: i64 = 10;
const B: i64 = 20;

/// The app's verified lookup: a fixed user-to-customer map, never the request.
struct PortalCustomers;

impl SubjectResolver for PortalCustomers {
    async fn resolve(&self, p: &Principal, _parts: &mut Parts) -> Option<ActingSubject> {
        let customer = match p.user_id().get() {
            1 => A,
            2 => B,
            _ => return None,
        };
        Some(ActingSubject::new("customer", customer))
    }
}

/// Acts for a vendor: the right id, the wrong kind.
struct Vendor;

impl SubjectResolver for Vendor {
    async fn resolve(&self, _p: &Principal, _parts: &mut Parts) -> Option<ActingSubject> {
        Some(ActingSubject::new("vendor", A))
    }
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Invoice>(pool).await;
}

fn fields() -> &'static [&'static str] {
    &["id", "customer_id", "memo"]
}

fn plain(pool: &Pool) -> axum::Router {
    ViewSet::for_model(Invoice::SCHEMA, fields())
        .allow_anonymous()
        .router("/invoices", pool.clone())
}

fn scoped(pool: &Pool) -> axum::Router {
    ViewSet::for_model(Invoice::SCHEMA, fields())
        .allow_anonymous()
        .filter_backend(OwnedBy::subject("customer", "customer_id"))
        .router("/invoices", pool.clone())
        .resolve_subject(PortalCustomers)
}

/// `uid` stands in for what an auth layer proved. The header and the raw
/// `ActingSubject` extension are what a client or a careless layer could set.
async fn send(
    app: &axum::Router,
    (method, uri): (Method, &str),
    body: &str,
    uid: Option<i64>,
    forged: Option<i64>,
) -> (StatusCode, Value) {
    let mut r = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(f) = forged {
        r = r.header("x-acting-subject", format!("customer:{f}"));
    }
    let mut r = r.body(Body::from(body.to_owned())).unwrap();
    if let Some(uid) = uid {
        r.extensions_mut().insert(Principal::user(UserId::new(uid)));
    }
    if let Some(f) = forged {
        r.extensions_mut().insert(ActingSubject::new("customer", f));
    }
    let resp = app.clone().oneshot(r).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// One invoice of `customer`; returns its id.
async fn seed(pool: &Pool, customer: i64) -> i64 {
    let body = format!(r#"{{"customer_id":{customer},"memo":"seed"}}"#);
    let (status, v) = send(&plain(pool), (Method::POST, "/invoices"), &body, None, None).await;
    assert_eq!(status, StatusCode::CREATED, "seed: {v}");
    v["id"].as_i64().expect("id")
}

async fn stored(pool: &Pool) -> Vec<(i64, i64, String)> {
    let mut rows: Vec<Invoice> = Invoice::objects().fetch(pool).await.expect("fetch");
    rows.sort_by_key(|r| *r.id.get().expect("pk"));
    rows.into_iter()
        .map(|r| (*r.id.get().expect("pk"), r.customer_id, r.memo))
        .collect()
}

fn customers(list: &Value) -> Vec<i64> {
    list["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["customer_id"].as_i64().expect("customer_id"))
        .collect()
}

async fn subject_a_cannot_reach_subject_b(pool: &Pool) {
    let (a1, b1) = (seed(pool, A).await, seed(pool, B).await);
    let app = scoped(pool);
    let (s, v) = send(&app, (Method::GET, "/invoices"), "", Some(1), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(customers(&v), vec![A]);
    let (s, v) = send(&app, (Method::GET, "/invoices"), "", Some(2), None).await;
    assert_eq!(customers(&v), vec![B], "{s}");

    let a_uri = format!("/invoices/{a1}");
    let b_uri = format!("/invoices/{b1}");
    let (s, _) = send(&app, (Method::GET, a_uri.as_str()), "", Some(1), None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, (Method::GET, b_uri.as_str()), "", Some(1), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let patch = r#"{"memo":"taken"}"#;
    let (s, _) = send(&app, (Method::PATCH, b_uri.as_str()), patch, Some(1), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(&app, (Method::DELETE, b_uri.as_str()), "", Some(1), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // An update cannot move A's row to B either.
    let mv = format!(r#"{{"customer_id":{B},"memo":"moved"}}"#);
    let (s, v) = send(&app, (Method::PATCH, a_uri.as_str()), &mv, Some(1), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        stored(pool).await,
        vec![(a1, A, "moved".into()), (b1, B, "seed".into())]
    );
}

async fn a_forged_subject_is_ignored(pool: &Pool) {
    seed(pool, A).await;
    let b1 = seed(pool, B).await;
    let app = scoped(pool);
    // User 1 claims customer B by header and by a raw extension: still A.
    let (s, v) = send(&app, (Method::GET, "/invoices"), "", Some(1), Some(B)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(customers(&v), vec![A]);
    let b_uri = format!("/invoices/{b1}");
    let (s, _) = send(&app, (Method::GET, b_uri.as_str()), "", Some(1), Some(B)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // User 3 acts for nobody: a forged subject does not make one.
    let (s, v) = send(&app, (Method::GET, "/invoices"), "", Some(3), Some(B)).await;
    assert_eq!(customers(&v), Vec::<i64>::new(), "{s}");
    let body = format!(r#"{{"customer_id":{B},"memo":"forged"}}"#);
    let (s, _) = send(&app, (Method::POST, "/invoices"), &body, Some(3), Some(B)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

async fn a_missing_subject_fails_closed(pool: &Pool) {
    let a1 = seed(pool, A).await;
    let a_uri = format!("/invoices/{a1}");
    let body = format!(r#"{{"customer_id":{A},"memo":"new"}}"#);
    let vendor = ViewSet::for_model(Invoice::SCHEMA, fields())
        .allow_anonymous()
        .filter_backend(OwnedBy::subject("customer", "customer_id"))
        .router("/invoices", pool.clone())
        .resolve_subject(Vendor);
    // No principal, a principal acting for nobody, a subject of another kind.
    for (app, uid) in [
        (scoped(pool), None),
        (scoped(pool), Some(3)),
        (vendor, Some(1)),
    ] {
        let (s, v) = send(&app, (Method::GET, "/invoices"), "", uid, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(customers(&v), Vec::<i64>::new(), "uid {uid:?}");
        let (s, _) = send(&app, (Method::GET, a_uri.as_str()), "", uid, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "uid {uid:?}");
        let (s, _) = send(&app, (Method::POST, "/invoices"), &body, uid, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "uid {uid:?}");
        let (s, _) = send(&app, (Method::DELETE, a_uri.as_str()), "", uid, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "uid {uid:?}");
    }
    assert_eq!(stored(pool).await, vec![(a1, A, "seed".into())]);
}

async fn create_pins_the_subject(pool: &Pool) {
    let app = scoped(pool);
    let body = format!(r#"{{"customer_id":{B},"memo":"mine"}}"#);
    let (s, v) = send(&app, (Method::POST, "/invoices"), &body, Some(1), None).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["customer_id"], A);
    let id = v["id"].as_i64().expect("id");
    assert_eq!(stored(pool).await, vec![(id, A, "mine".into())]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        subject_a_cannot_reach_subject_b,
        a_forged_subject_is_ignored,
        a_missing_subject_fails_closed,
        create_pins_the_subject,
    ],
}
