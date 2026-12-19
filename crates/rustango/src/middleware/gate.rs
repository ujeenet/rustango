//! A request-side check as a tower layer: answer here, or pass on. No
//! boxed service or future per request, so it stacks for free.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response};

/// A check that may answer the request itself.
pub(crate) trait Gate: Send + Sync + 'static {
    /// `Some` answers now; `None` passes the (possibly edited) request on.
    fn check(&self, req: &mut Request<Body>) -> Option<Response<Body>>;
}

/// The layer for a [`Gate`].
pub(crate) struct GateLayer<G>(Arc<G>);

impl<G> GateLayer<G> {
    pub(crate) fn new(gate: G) -> Self {
        Self(Arc::new(gate))
    }
}

impl<G> Clone for GateLayer<G> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S, G> tower::Layer<S> for GateLayer<G> {
    type Service = GateService<S, G>;
    fn layer(&self, inner: S) -> Self::Service {
        GateService {
            inner,
            gate: self.0.clone(),
        }
    }
}

pub(crate) struct GateService<S, G> {
    inner: S,
    gate: Arc<G>,
}

impl<S: Clone, G> Clone for GateService<S, G> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            gate: self.gate.clone(),
        }
    }
}

impl<S, G> tower::Service<Request<Body>> for GateService<S, G>
where
    S: tower::Service<Request<Body>, Response = Response<Body>>,
    G: Gate,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = GateFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        match self.gate.check(&mut req) {
            Some(answer) => GateFuture::Answered {
                answer: Some(answer),
            },
            None => GateFuture::Passed {
                fut: self.inner.call(req),
            },
        }
    }
}

pin_project_lite::pin_project! {
    #[project = GateProj]
    pub(crate) enum GateFuture<F> {
        Answered { answer: Option<Response<Body>> },
        Passed { #[pin] fut: F },
    }
}

impl<F, E> Future for GateFuture<F>
where
    F: Future<Output = Result<Response<Body>, E>>,
{
    type Output = Result<Response<Body>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            GateProj::Answered { answer } => {
                Poll::Ready(Ok(answer.take().expect("polled after completion")))
            }
            GateProj::Passed { fut } => fut.poll(cx),
        }
    }
}
