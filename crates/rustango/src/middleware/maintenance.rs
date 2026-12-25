//! Maintenance-mode middleware: a shared flag turns every response into
//! a 503 with `Retry-After`. Use it to drain traffic before a deploy or
//! a migration without cutting off requests already running.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::maintenance::{MaintenanceFlag, MaintenanceLayer, MaintenanceRouterExt};
//! use std::time::Duration;
//!
//! let flag = MaintenanceFlag::new();
//!
//! let app = axum::Router::new()
//!     .route("/api/posts", axum::routing::get(list))
//!     .maintenance(MaintenanceLayer::new(flag.clone())
//!         .retry_after(Duration::from_secs(30))
//!         .allow_path("/health")
//!         .allow_path("/ready"));
//!
//! // Some other place (signal handler, control-plane endpoint, ...):
//! flag.enable();   // start serving 503
//! flag.disable();  // resume normal operation
//! ```
//!
//! ## What it does
//!
//! - Flag off: requests pass through unchanged.
//! - Flag on: `503 Service Unavailable` with a JSON body you choose,
//!   `Retry-After`, and `Cache-Control: no-store` so no cache keeps the
//!   maintenance page.
//! - Exact paths can be allow-listed, usually `/health` and `/ready`,
//!   so orchestrators still get real answers.
//!
//! Mount it outermost in the router stack: then a flipped flag answers
//! before any handler work runs.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, Response, StatusCode};
use axum::middleware::Next;
use axum::Router;

/// Shared on/off flag. Cheap to clone; threadsafe.
#[derive(Clone, Default, Debug)]
pub struct MaintenanceFlag {
    inner: Arc<AtomicBool>,
}

impl MaintenanceFlag {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Flag with a starting state. Handy in tests.
    #[must_use]
    pub fn with_state(on: bool) -> Self {
        Self {
            inner: Arc::new(AtomicBool::new(on)),
        }
    }

    /// Turn maintenance mode on. New requests outside the allow-list
    /// get a 503.
    pub fn enable(&self) {
        self.inner.store(true, Ordering::SeqCst);
    }

    /// Turn maintenance mode off.
    pub fn disable(&self) {
        self.inner.store(false, Ordering::SeqCst);
    }

    /// Set the state and return the previous one.
    pub fn swap(&self, on: bool) -> bool {
        self.inner.swap(on, Ordering::SeqCst)
    }

    #[must_use]
    pub fn is_on(&self) -> bool {
        self.inner.load(Ordering::SeqCst)
    }
}

/// Maintenance-mode middleware configuration. Cheap to clone.
#[derive(Clone)]
pub struct MaintenanceLayer {
    flag: MaintenanceFlag,
    retry_after: Duration,
    /// `None` is the framework's tagged `503`; a custom body is sent as is.
    body: Option<Arc<String>>,
    allow_paths: Arc<HashSet<String>>,
}

impl MaintenanceLayer {
    /// Layer driven by `flag`. `Retry-After` defaults to 60 s and the
    /// body to a `503` [`ApiError`](crate::http::api_errors::ApiError).
    #[must_use]
    pub fn new(flag: MaintenanceFlag) -> Self {
        Self {
            flag,
            retry_after: Duration::from_secs(60),
            body: None,
            allow_paths: Arc::new(HashSet::new()),
        }
    }

    #[must_use]
    pub fn retry_after(mut self, d: Duration) -> Self {
        self.retry_after = d;
        self
    }

    /// Set the body returned during maintenance. It is sent as
    /// `application/json` and is not validated, so pass valid JSON.
    #[must_use]
    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(Arc::new(body.into()));
        self
    }

    /// Add an exact path that stays up during maintenance, usually
    /// `/health` or `/ready`.
    #[must_use]
    pub fn allow_path(mut self, path: impl Into<String>) -> Self {
        let mut set = (*self.allow_paths).clone();
        set.insert(path.into());
        self.allow_paths = Arc::new(set);
        self
    }
}

pub trait MaintenanceRouterExt {
    #[must_use]
    fn maintenance(self, layer: MaintenanceLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> MaintenanceRouterExt for Router<S> {
    fn maintenance(self, layer: MaintenanceLayer) -> Self {
        let cfg = Arc::new(layer);
        self.layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let cfg = cfg.clone();
                async move { handle(cfg, req, next).await }
            },
        ))
    }
}

async fn handle(cfg: Arc<MaintenanceLayer>, req: Request<Body>, next: Next) -> Response<Body> {
    if !cfg.flag.is_on() {
        return next.run(req).await;
    }
    if cfg.allow_paths.contains(req.uri().path()) {
        return next.run(req).await;
    }
    build_503(&cfg)
}

fn build_503(cfg: &MaintenanceLayer) -> Response<Body> {
    let secs = cfg.retry_after.as_secs().to_string();
    let mut resp = match &cfg.body {
        Some(body) => {
            let mut resp = Response::new(Body::from((**body).clone()));
            *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            resp
        }
        None => crate::http::error_pages::with_page_words(
            axum::response::IntoResponse::into_response(crate::http::api_errors::ApiError::fixed(
                StatusCode::SERVICE_UNAVAILABLE,
                "under maintenance",
            )),
        ),
    };
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&secs) {
        h.insert(header::RETRY_AFTER, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tower::ServiceExt;

    fn app(flag: MaintenanceFlag) -> Router {
        Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/health", get(|| async { "alive" }))
            .maintenance(MaintenanceLayer::new(flag).allow_path("/health"))
    }

    #[tokio::test]
    async fn flag_off_passes_through() {
        let flag = MaintenanceFlag::new();
        let resp = app(flag)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn flag_on_returns_503_with_retry_after() {
        let flag = MaintenanceFlag::with_state(true);
        let resp = app(flag)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().get(header::RETRY_AFTER).is_some());
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "application/json"
        );
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap(),
            "no-store"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"], "service_unavailable");
        assert_eq!(v["message"], "under maintenance");
    }

    #[tokio::test]
    async fn allow_listed_path_bypasses_maintenance() {
        let flag = MaintenanceFlag::with_state(true);
        let resp = app(flag)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn flag_can_be_toggled_at_runtime() {
        let flag = MaintenanceFlag::new();
        let app = app(flag.clone());

        // OFF -> 200
        let r1 = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), 200);

        // Flip ON -> 503
        flag.enable();
        let r2 = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), 503);

        // Flip OFF -> 200 again
        flag.disable();
        let r3 = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status(), 200);
    }

    #[tokio::test]
    async fn custom_body_is_returned_verbatim() {
        let flag = MaintenanceFlag::with_state(true);
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .maintenance(
                MaintenanceLayer::new(flag).body(r#"{"error":"deploying","eta_minutes":2}"#),
            );
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["eta_minutes"], 2);
    }

    #[tokio::test]
    async fn retry_after_header_value_matches_config() {
        let flag = MaintenanceFlag::with_state(true);
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .maintenance(MaintenanceLayer::new(flag).retry_after(Duration::from_secs(123)));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = resp
            .headers()
            .get(header::RETRY_AFTER)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(v, "123");
    }

    #[test]
    fn swap_returns_previous_value() {
        let f = MaintenanceFlag::new();
        assert!(!f.swap(true), "previous value was OFF");
        assert!(f.swap(false), "previous value was ON");
    }

    #[test]
    fn flag_clone_shares_state() {
        let a = MaintenanceFlag::new();
        let b = a.clone();
        a.enable();
        assert!(b.is_on(), "clone observes the same atomic");
    }
}
