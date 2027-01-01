//! What the tower layers share: a named response future that runs one step on
//! the inner response, so a hot layer needs no boxed future, and [`take_ready`].

use std::future::Future;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

/// The service `poll_ready` made ready, for the response future; a fresh clone
/// stays behind. Calling the clone instead panics in a limited or buffered service.
#[allow(dead_code)] // which layers use it depends on the features
pub(crate) fn take_ready<S: Clone>(service: &mut S) -> S {
    let clone = service.clone();
    std::mem::replace(service, clone)
}

pin_project_lite::pin_project! {
    pub(crate) struct After<F, T, R> {
        #[pin]
        inner: F,
        step: Option<(T, fn(T, &mut R))>,
        first_poll: Option<fn(&T)>,
    }
}

impl<F, T, R> After<F, T, R> {
    /// Run `step(state, &mut response)` when `inner` yields `Ok`.
    pub(crate) fn new(inner: F, state: T, step: fn(T, &mut R)) -> Self {
        Self {
            inner,
            step: Some((state, step)),
            first_poll: None,
        }
    }

    /// Also run `f(&state)` once, on the first poll, inside the caller's span.
    #[cfg_attr(not(feature = "_http_layers"), allow(dead_code))]
    pub(crate) fn on_first_poll(mut self, f: fn(&T)) -> Self {
        self.first_poll = Some(f);
        self
    }

    /// No step: the response passes through untouched.
    pub(crate) fn passthrough(inner: F) -> Self {
        Self {
            inner,
            step: None,
            first_poll: None,
        }
    }
}

impl<F, T, R, E> Future for After<F, T, R>
where
    F: Future<Output = Result<R, E>>,
{
    type Output = Result<R, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if let (Some(f), Some((state, _))) = (this.first_poll.take(), this.step.as_ref()) {
            f(state);
        }
        let mut out = ready!(this.inner.poll(cx));
        if let (Ok(resp), Some((state, step))) = (&mut out, this.step.take()) {
            step(state, resp);
        }
        Poll::Ready(out)
    }
}

#[cfg(all(
    test,
    feature = "admin",
    feature = "csrf",
    feature = "hmac-auth",
    feature = "sessions"
))]
mod tests {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode};
    use tower::{Layer, Service, ServiceExt as _};

    /// Like a concurrency limit: only the value `poll_ready` ran on may be called.
    #[derive(Default)]
    struct Limited(bool);

    impl Clone for Limited {
        fn clone(&self) -> Self {
            Self(false)
        }
    }

    impl Service<Request<Body>> for Limited {
        type Response = Response<Body>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Response<Body>, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            self.0 = true;
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: Request<Body>) -> Self::Future {
            let status = if std::mem::take(&mut self.0) {
                StatusCode::OK
            } else {
                StatusCode::IM_A_TEAPOT
            };
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = status;
            std::future::ready(Ok(resp))
        }
    }

    async fn status<L>(layer: L, req: Request<Body>) -> StatusCode
    where
        L: Layer<Limited>,
        L::Service: Service<Request<Body>, Response = Response<Body>, Error = Infallible>,
    {
        let svc = layer.layer(Limited::default());
        svc.oneshot(req).await.unwrap().status()
    }

    /// Every layer that calls the inner service later calls the one made ready.
    #[tokio::test]
    async fn layers_call_the_service_they_made_ready() {
        use crate::auth::hmac_auth::{sign_now, HmacAuthLayer};
        use crate::auth::session_store::{SessionLayer, SessionStore};
        use crate::cache::{BoxedCache, InMemoryCache};

        let get = || Request::builder().uri("/r").body(Body::empty()).unwrap();
        assert_eq!(
            status(crate::forms::csrf::layer(), get()).await,
            StatusCode::OK,
            "csrf"
        );
        let layer = crate::middleware::method_override::MethodOverrideLayer::new();
        assert_eq!(
            status(layer, get()).await,
            StatusCode::OK,
            "method override"
        );

        let (date, auth) = sign_now("k", b"secret", "GET", "api.test", "/r", "", b"");
        let signed = Request::builder()
            .uri("/r")
            .header("host", "api.test")
            .header("x-date", date)
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap();
        let layer = HmacAuthLayer::new(Arc::new(|_| Some(b"secret".to_vec())));
        assert_eq!(status(layer, signed).await, StatusCode::OK, "hmac");

        let cache: BoxedCache = Arc::new(InMemoryCache::new());
        let layer = SessionLayer::new(SessionStore::new(cache)).allow_global();
        assert_eq!(status(layer, get()).await, StatusCode::OK, "session");
    }
}
