//! Boot migrate's gate (6.11): the server binds before migrating, answers
//! `/health` 200, `/ready` 503 `migrating` and every other route 503 with
//! `Retry-After`, and opens on the real app once the run ends.

use std::convert::Infallible;
use std::future::{ready, Ready};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::future::Either;
use tower::util::Oneshot;
use tower::ServiceExt as _;

use crate::server::shutdown::App;

/// Clones share one gate. A service, not a router around the app: an open
/// gate costs a request one look.
pub(crate) struct BootGate<A>(Arc<OnceLock<A>>);

impl<A> Default for BootGate<A> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<A> Clone for BootGate<A> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<A: App> BootGate<A> {
    /// Serve `app` from now on.
    pub(crate) fn open(&self, app: A) {
        let _ = self.0.set(app);
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.0.get().is_some()
    }
}

impl<A: App> tower::Service<Request<Body>> for BootGate<A> {
    type Response = Response;
    type Error = Infallible;
    type Future = Either<Oneshot<A, Request<Body>>, Ready<Result<Response, Infallible>>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        match self.0.get() {
            Some(app) => Either::Left(app.clone().oneshot(req)),
            None => Either::Right(ready(Ok(closed(req.uri().path())))),
        }
    }
}

/// The answer to `path` while the gate is closed.
fn closed(path: &str) -> Response {
    match path {
        "/health" => (StatusCode::OK, "ok").into_response(),
        "/ready" => (StatusCode::SERVICE_UNAVAILABLE, "migrating").into_response(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
            "migrating",
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::shutdown::BuiltRouter;
    use axum::Router;

    async fn get(app: &impl App, path: &str) -> (StatusCode, Option<String>, String) {
        let res = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let retry = res
            .headers()
            .get(header::RETRY_AFTER)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, retry, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn the_gate_holds_routes_until_it_opens() {
        let gate = BootGate::default();
        let served = gate.clone();
        assert_eq!(get(&served, "/health").await.0, StatusCode::OK);
        let ready = get(&served, "/ready").await;
        assert_eq!(
            (ready.0, ready.2.as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "migrating")
        );
        let other = get(&served, "/api/x").await;
        assert_eq!(other.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(other.1.as_deref(), Some("5"));
        gate.open(BuiltRouter::new(
            Router::new().route("/api/x", axum::routing::get(|| async { "app" })),
        ));
        assert!(gate.is_open());
        let other = get(&served, "/api/x").await;
        assert_eq!((other.0, other.2.as_str()), (StatusCode::OK, "app"));
    }

    /// The opened app builds its route layers once, so a layer's state
    /// (a concurrency limit, say) is shared by every request.
    #[tokio::test]
    async fn the_opened_app_builds_its_layers_once() {
        let built = crate::server::shutdown::CountBuilds::default();
        let gate = BootGate::default();
        let served = gate.clone();
        gate.open(BuiltRouter::new(
            Router::new()
                .route("/api/x", axum::routing::get(|| async { "app" }))
                .layer(built.clone()),
        ));
        assert_eq!(get(&served, "/api/x").await.0, StatusCode::OK);
        let once = built.count();
        for _ in 0..3 {
            assert_eq!(get(&served, "/api/x").await.0, StatusCode::OK);
        }
        assert_eq!(built.count(), once, "layers rebuilt per request");
    }
}
