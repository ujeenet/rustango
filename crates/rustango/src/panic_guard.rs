//! `catch_unwind` for a future, without a `futures` dependency.

#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
use axum::Router;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

pin_project_lite::pin_project! {
    /// [`catch_unwind`]'s future: no box per call.
    pub(crate) struct CatchUnwind<F> {
        #[pin]
        fut: F,
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let fut = self.project().fut;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(v)) => Poll::Ready(Ok(v)),
            Err(panic) => Poll::Ready(Err(panic)),
        }
    }
}

/// Drive `fut` to completion, turning a panic in any single `poll`
/// into an `Err`.
pub(crate) fn catch_unwind<F: Future>(fut: F) -> CatchUnwind<F> {
    CatchUnwind { fut }
}

/// The message of a caught panic, when it carried a string.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

/// Turn a panicking handler into a logged, opaque 500 instead of a
/// dropped connection. Layers added after this one see that 500,
/// so call it before your own header or request-id layers:
///
/// ```ignore
/// let api = rustango::server::catch_panics(routes).layer(my_headers);
/// ```
///
/// It takes a stateless `Router`, so call `.with_state` first.
/// A panic inside a streaming body, after the headers are sent, is not caught.
#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
#[must_use]
pub fn catch_panics(router: Router) -> Router {
    router.layer(service::CatchPanicsLayer)
}

#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
pub(crate) use service::CatchPanicsLayer;

#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
mod service {
    use super::{catch_unwind, panic_message, CatchUnwind};
    use crate::error::body;
    #[cfg(feature = "_http_layers")]
    use crate::middleware::access_log::RedactPaths;
    use axum::body::Body;
    use axum::http::{Method, Request, Response, StatusCode, Uri};
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    #[derive(Clone, Copy)]
    pub(crate) struct CatchPanicsLayer;

    impl<S> tower::Layer<S> for CatchPanicsLayer {
        type Service = CatchPanics<S>;
        fn layer(&self, inner: S) -> Self::Service {
            CatchPanics { inner }
        }
    }

    #[derive(Clone)]
    pub(crate) struct CatchPanics<S> {
        inner: S,
    }

    /// What the log line names when the handler panics.
    struct Seen {
        request_id: Option<String>,
        method: Method,
        uri: Uri,
        #[cfg(feature = "_http_layers")]
        hidden: Option<std::sync::Arc<RedactPaths>>,
    }

    impl Seen {
        fn path(&self) -> std::borrow::Cow<'_, str> {
            #[cfg(feature = "_http_layers")]
            if let Some(hidden) = &self.hidden {
                return hidden.apply(self.uri.path());
            }
            self.uri.path().into()
        }
    }

    impl<S> tower::Service<Request<Body>> for CatchPanics<S>
    where
        S: tower::Service<Request<Body>, Response = Response<Body>>,
    {
        type Response = Response<Body>;
        type Error = S::Error;
        type Future = PanicFuture<S::Future>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, req: Request<Body>) -> Self::Future {
            // A `runserver`-only build has no request-id layer.
            #[cfg(feature = "_http_layers")]
            let request_id = req
                .extensions()
                .get::<crate::middleware::request_id::RequestId>()
                .map(|id| id.0.clone());
            #[cfg(not(feature = "_http_layers"))]
            let request_id: Option<String> = None;
            #[cfg(feature = "_http_layers")]
            let hidden = RedactPaths::shared(req.extensions());
            #[cfg(feature = "_http_layers")]
            let uri = match &hidden {
                // Templates are full paths; `nest` strips its prefix.
                Some(_) => crate::http::urls::original_uri(req.uri(), req.extensions()),
                None => req.uri(),
            };
            #[cfg(not(feature = "_http_layers"))]
            let uri = req.uri();
            let seen = Seen {
                request_id,
                method: req.method().clone(),
                uri: uri.clone(),
                #[cfg(feature = "_http_layers")]
                hidden,
            };
            let inner = &mut self.inner;
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.call(req))) {
                Ok(fut) => PanicFuture::Running {
                    fut: catch_unwind(fut),
                    seen: Some(seen),
                },
                Err(panic) => PanicFuture::Done {
                    resp: Some(opaque_500(&seen, &*panic)),
                },
            }
        }
    }

    pin_project_lite::pin_project! {
        #[project = PanicProj]
        pub(crate) enum PanicFuture<F> {
            Running { #[pin] fut: CatchUnwind<F>, seen: Option<Seen> },
            Done { resp: Option<Response<Body>> },
        }
    }

    impl<F, E> Future for PanicFuture<F>
    where
        F: Future<Output = Result<Response<Body>, E>>,
    {
        type Output = Result<Response<Body>, E>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match self.project() {
                PanicProj::Running { fut, seen } => match fut.poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Ok(out)) => Poll::Ready(out),
                    Poll::Ready(Err(panic)) => {
                        let seen = seen.take().expect("polled after completion");
                        Poll::Ready(Ok(opaque_500(&seen, &*panic)))
                    }
                },
                PanicProj::Done { resp } => {
                    Poll::Ready(Ok(resp.take().expect("polled after completion")))
                }
            }
        }
    }

    fn opaque_500(seen: &Seen, panic: &(dyn std::any::Any + Send)) -> Response<Body> {
        tracing::error!(
            target: "rustango::error",
            request_id = seen.request_id.as_deref().unwrap_or("-"),
            method = %seen.method,
            path = %seen.path(),
            panic = panic_message(panic),
            "handler panicked"
        );
        let mut resp = Response::new(Body::from(body::OPAQUE_SERVER_ERROR));
        *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        crate::http::error_format::tagged(
            resp,
            crate::http::api_errors::ApiError::fixed(
                StatusCode::INTERNAL_SERVER_ERROR,
                body::OPAQUE_SERVER_ERROR,
            ),
        )
    }
}

#[cfg(all(
    test,
    any(feature = "manage", feature = "tenancy", feature = "runserver")
))]
mod tests {
    use super::service::CatchPanicsLayer;
    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode};
    use std::convert::Infallible;
    use tower::{Layer as _, ServiceExt as _};

    async fn boom() -> Result<Response<Body>, Infallible> {
        panic!("in poll")
    }

    fn req() -> Request<Body> {
        Request::builder().uri("/p").body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn a_panic_in_the_inner_call_or_its_future_is_a_500() {
        let in_call = CatchPanicsLayer.layer(tower::service_fn(
            |_: Request<Body>| -> std::future::Ready<Result<Response<Body>, Infallible>> {
                panic!("in call")
            },
        ));
        let resp = in_call.oneshot(req()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let in_poll = CatchPanicsLayer.layer(tower::service_fn(|_: Request<Body>| boom()));
        let resp = in_poll.oneshot(req()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let fine = CatchPanicsLayer.layer(tower::service_fn(|_: Request<Body>| async {
            Ok::<_, Infallible>(Response::new(Body::from("ok")))
        }));
        let resp = fine.oneshot(req()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
