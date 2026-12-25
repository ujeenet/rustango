//! A `SessionLayer` login counts as one user in a throttle, also in a build
//! without `tenancy`.

#![cfg(all(feature = "admin", feature = "sessions", feature = "sqlite"))]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, Response, StatusCode};
use axum::routing::{get, post};
use axum::{Extension, Router};
use rustango::api::viewset::{HookError, ListCtx, RouteAction, ViewSet};
use rustango::auth::session_store::{CurrentSession, SessionLayer, SessionStore};
use rustango::core::Model as _;
use rustango::middleware::rate_limit::{KeyBy, RateLimitLayer, RateLimitRouterExt as _};
use tower::ServiceExt as _;

#[derive(rustango::Model)]
#[rustango(table = "session_throttle_note")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
}

/// Two limited routes, each at most 2 an hour, inside a `SessionLayer`.
async fn app() -> Router {
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let notes = ViewSet::for_model(Note::SCHEMA, &["id"])
        .allow_anonymous()
        .list_action(
            RouteAction::new("ping", Method::GET),
            |_: ListCtx<Note>| async { Ok::<_, HookError>("pong") },
        )
        .throttle_all(2, 3600)
        .router("/notes", pool);
    let plain = Router::new()
        .route("/plain", get(|| async { "ok" }))
        .rate_limit(RateLimitLayer::keyed(
            KeyBy::User,
            2,
            Duration::from_secs(3600),
        ));
    let login = |Extension(s): Extension<CurrentSession>, name: String| async move {
        s.login(name).await.unwrap();
    };
    let store = SessionStore::new(Arc::new(rustango::cache::InMemoryCache::new()));
    notes
        .merge(plain)
        .route("/login", post(login))
        .layer(SessionLayer::new(store).allow_global())
}

async fn send(app: &Router, mut req: Request<Body>, ip: &str) -> Response<Body> {
    let addr: SocketAddr = format!("{ip}:1").parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    app.clone().oneshot(req).await.unwrap()
}

async fn login(app: &Router, name: &str) -> String {
    let req = Request::post("/login")
        .body(Body::from(name.to_owned()))
        .unwrap();
    let resp = send(app, req, "192.0.2.1").await;
    let cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap();
    cookie.split(';').next().unwrap().to_owned()
}

async fn hit(app: &Router, uri: &str, cookie: &str, ip: &str) -> StatusCode {
    let req = Request::get(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    send(app, req, ip).await.status()
}

#[tokio::test]
async fn a_session_login_counts_as_one_user() {
    let app = app().await;
    let (ann, bob) = (login(&app, "ann").await, login(&app, "bob").await);
    for uri in ["/notes/ping", "/plain"] {
        // One user from three addresses is still one user.
        assert_eq!(hit(&app, uri, &ann, "192.0.2.1").await, StatusCode::OK);
        assert_eq!(hit(&app, uri, &ann, "192.0.2.2").await, StatusCode::OK);
        let third = hit(&app, uri, &ann, "192.0.2.3").await;
        assert_eq!(third, StatusCode::TOO_MANY_REQUESTS, "{uri}");
        // Two users behind one address do not share.
        assert_eq!(hit(&app, uri, &bob, "192.0.2.1").await, StatusCode::OK);
        // No login: by address.
        assert_eq!(hit(&app, uri, "", "192.0.2.1").await, StatusCode::OK);
        assert_eq!(hit(&app, uri, "", "192.0.2.1").await, StatusCode::OK);
        let third = hit(&app, uri, "", "192.0.2.1").await;
        assert_eq!(third, StatusCode::TOO_MANY_REQUESTS, "{uri}");
    }
}
