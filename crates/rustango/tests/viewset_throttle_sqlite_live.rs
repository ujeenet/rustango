//! End-to-end live test for `ViewSet` per-action throttling on SQLite
//! (issue #1010). Fixed-window, process-local,
//! keyed by signed-in user, else client (trusted IP → socket → global). Asserts the
//! limit trips with a 429 + `Retry-After`, buckets are per-client, and
//! throttles are per-action.

#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "serializer"))]

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use rustango::api::viewset::{ViewSet, ViewSetThrottle};
use rustango::core::Model as _;
use rustango::sql::{sqlx, Auto, Pool};
use rustango::Model;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone, serde::Serialize, serde::Deserialize)]
#[rustango(table = "vs_thr_post")]
#[rustango(app = "vs_thr_app")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

async fn router(throttle: ViewSetThrottle) -> axum::Router {
    let sq = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite pool");
    sqlx::query(
        "CREATE TABLE vs_thr_post (\
            id INTEGER PRIMARY KEY AUTOINCREMENT, \
            title TEXT NOT NULL)",
    )
    .execute(&sq)
    .await
    .expect("create");
    ViewSet::for_model(Post::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .throttle(throttle)
        .router("/posts", Pool::Sqlite(sq))
}

/// A GET from the socket address `ip`, if any.
fn get(ip: Option<&str>) -> Request<Body> {
    let mut req = Request::builder()
        .method(Method::GET)
        .uri("/posts")
        .body(Body::empty())
        .unwrap();
    if let Some(ip) = ip {
        let addr: SocketAddr = format!("{ip}:4000").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    req
}

async fn status(app: &axum::Router, req: Request<Body>) -> StatusCode {
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn throttle_trips_with_429_and_retry_after() {
    // 2 list requests per 60s window.
    let app = router(ViewSetThrottle::all(2, 60)).await;

    assert_eq!(status(&app, get(Some("9.9.9.9"))).await, StatusCode::OK);
    assert_eq!(status(&app, get(Some("9.9.9.9"))).await, StatusCode::OK);

    // Third within the window is throttled, with a Retry-After header.
    let resp = app.clone().oneshot(get(Some("9.9.9.9"))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        resp.headers().get(header::RETRY_AFTER).is_some(),
        "429 should carry Retry-After"
    );
}

#[tokio::test]
async fn throttle_buckets_are_per_client() {
    let app = router(ViewSetThrottle::all(2, 60)).await;

    // Exhaust client A's window.
    assert_eq!(status(&app, get(Some("1.1.1.1"))).await, StatusCode::OK);
    assert_eq!(status(&app, get(Some("1.1.1.1"))).await, StatusCode::OK);
    assert_eq!(
        status(&app, get(Some("1.1.1.1"))).await,
        StatusCode::TOO_MANY_REQUESTS
    );

    // A different client has its own fresh bucket.
    assert_eq!(status(&app, get(Some("2.2.2.2"))).await, StatusCode::OK);
}

#[tokio::test]
async fn throttle_is_per_action() {
    // Throttle only `list`; `create` (POST) stays unlimited.
    let throttle = ViewSetThrottle::default()
        .with_list(Some(rustango::api::viewset::ThrottleRule::new(1, 60)));
    let app = router(throttle).await;

    // First list OK, second throttled.
    assert_eq!(status(&app, get(Some("3.3.3.3"))).await, StatusCode::OK);
    assert_eq!(
        status(&app, get(Some("3.3.3.3"))).await,
        StatusCode::TOO_MANY_REQUESTS
    );

    // create is a different action — not throttled.
    let mut create = Request::builder()
        .method(Method::POST)
        .uri("/posts")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"title":"hi"}"#))
        .unwrap();
    create
        .extensions_mut()
        .insert(ConnectInfo("3.3.3.3:4000".parse::<SocketAddr>().unwrap()));
    assert!(
        app.clone()
            .oneshot(create)
            .await
            .unwrap()
            .status()
            .is_success(),
        "create must not be throttled by the list rule"
    );
}

/// A forged `X-Forwarded-For` does not pick a fresh bucket (#1745).
#[tokio::test]
async fn forged_forwarded_for_does_not_escape_the_throttle() {
    let app = router(ViewSetThrottle::all(2, 60)).await;
    let forged = |xff: &str| {
        let mut req = get(Some("4.4.4.4"));
        req.headers_mut()
            .insert("x-forwarded-for", xff.parse().unwrap());
        req
    };
    assert_eq!(status(&app, forged("5.5.5.1")).await, StatusCode::OK);
    assert_eq!(status(&app, forged("5.5.5.2")).await, StatusCode::OK);
    assert_eq!(
        status(&app, forged("5.5.5.3")).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // With no socket address either, the header still names no bucket.
    let app = router(ViewSetThrottle::all(2, 60)).await;
    for n in 1..=2 {
        let mut req = get(None);
        req.headers_mut()
            .insert("x-forwarded-for", format!("6.6.6.{n}").parse().unwrap());
        assert_eq!(status(&app, req).await, StatusCode::OK);
    }
    let mut req = get(None);
    req.headers_mut()
        .insert("x-forwarded-for", "6.6.6.3".parse().unwrap());
    assert_eq!(status(&app, req).await, StatusCode::TOO_MANY_REQUESTS);
}

/// One IPv6 client rotating inside its /64 stays in one bucket.
#[tokio::test]
async fn ipv6_clients_share_a_bucket_per_64() {
    let app = router(ViewSetThrottle::all(2, 60)).await;
    for n in 1..=2 {
        let req = get(Some(&format!("[2001:db8:1:2::{n}]")));
        assert_eq!(status(&app, req).await, StatusCode::OK);
    }
    assert_eq!(
        status(&app, get(Some("[2001:db8:1:2::3]"))).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The next /64 is another client.
    assert_eq!(
        status(&app, get(Some("[2001:db8:1:3::1]"))).await,
        StatusCode::OK
    );
}

/// Behind a trusted proxy each forwarded client gets its own bucket,
/// not the proxy's (#1745).
#[cfg(feature = "admin")]
#[tokio::test]
async fn trusted_clients_behind_one_proxy_get_their_own_buckets() {
    use rustango::middleware::real_ip::TrustedRealIp;
    let app = router(ViewSetThrottle::all(2, 60)).await;
    let via_proxy = |client: &str| {
        let mut req = get(Some("10.0.0.1"));
        req.extensions_mut()
            .insert(TrustedRealIp(client.parse().unwrap()));
        req
    };
    assert_eq!(status(&app, via_proxy("7.7.7.1")).await, StatusCode::OK);
    assert_eq!(status(&app, via_proxy("7.7.7.1")).await, StatusCode::OK);
    assert_eq!(
        status(&app, via_proxy("7.7.7.1")).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(status(&app, via_proxy("7.7.7.2")).await, StatusCode::OK);
}

/// A request from `ip` with `method` and a JSON `body`.
fn send(method: Method, ip: &str, body: &str) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri("/posts")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let addr: SocketAddr = format!("{ip}:4000").parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    req
}

/// QUERY returns the list, so it spends the list budget (#1997).
#[cfg(feature = "admin")]
#[tokio::test]
async fn query_spends_the_list_throttle() {
    let app = router(ViewSetThrottle::all(2, 60)).await;
    let query = || send(Method::from_bytes(b"QUERY").unwrap(), "8.8.4.4", "{}");
    assert_eq!(status(&app, get(Some("8.8.4.4"))).await, StatusCode::OK);
    assert_eq!(status(&app, query()).await, StatusCode::OK);
    assert_eq!(status(&app, query()).await, StatusCode::TOO_MANY_REQUESTS);
}

/// A bulk create spends one unit per row (#1999).
#[tokio::test]
async fn bulk_create_spends_one_unit_per_row() {
    let app = router(ViewSetThrottle::all(3, 60)).await;
    let bulk = r#"[{"title":"a"},{"title":"b"},{"title":"c"}]"#;
    let resp = app.clone().oneshot(send(Method::POST, "8.8.8.8", bulk));
    assert_eq!(resp.await.unwrap().status(), StatusCode::CREATED);
    let one = send(Method::POST, "8.8.8.8", r#"{"title":"d"}"#);
    assert_eq!(status(&app, one).await, StatusCode::TOO_MANY_REQUESTS);
}

/// [`get`] as user `id`, whose credential names `tenant` when there is one.
fn get_as(ip: &str, id: i64, tenant: Option<i64>) -> Request<Body> {
    use rustango::auth::{AuthenticatedUser, UserId};
    let mut req = get(Some(ip));
    let ext = req.extensions_mut();
    ext.insert(AuthenticatedUser::new(UserId::new(id), "ann"));
    if let Some(org) = tenant {
        ext.insert(rustango::core::tenant::TenantSlug::new(
            org,
            format!("t{org}"),
        ));
    }
    req
}

/// On shared rows the credential's tenant keeps two users 7 apart.
#[tokio::test]
async fn shared_rows_count_a_user_in_their_own_tenant() {
    let app = router(ViewSetThrottle::all(1, 60)).await;
    assert_eq!(
        status(&app, get_as("1.0.0.1", 7, Some(1))).await,
        StatusCode::OK
    );
    assert_eq!(
        status(&app, get_as("1.0.0.2", 7, Some(1))).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        status(&app, get_as("1.0.0.1", 7, Some(2))).await,
        StatusCode::OK,
        "user 7 of tenant 2 is someone else"
    );
    assert_eq!(
        status(&app, get_as("1.0.0.1", 7, None)).await,
        StatusCode::OK
    );
}

/// A user id whose tenant is not known names nobody: count by IP.
#[tokio::test]
async fn a_user_of_an_unknown_tenant_counts_by_ip() {
    let app = router(ViewSetThrottle::all(1, 60)).await;
    let routed = |id| {
        let mut req = get_as("2.0.0.1", id, None);
        req.extensions_mut()
            .insert(rustango::core::tenant::RequestTenant::Unknown);
        req
    };
    assert_eq!(status(&app, routed(7)).await, StatusCode::OK);
    assert_eq!(status(&app, routed(8)).await, StatusCode::TOO_MANY_REQUESTS);
}
