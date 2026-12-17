//! A named response future that runs one step on the inner response, so
//! a hot layer needs no boxed future and no clone of the inner service.

use std::future::Future;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

pin_project_lite::pin_project! {
    pub(crate) struct After<F, T, R> {
        #[pin]
        inner: F,
        step: Option<(T, fn(T, &mut R))>,
    }
}

impl<F, T, R> After<F, T, R> {
    /// Run `step(state, &mut response)` when `inner` yields `Ok`.
    pub(crate) fn new(inner: F, state: T, step: fn(T, &mut R)) -> Self {
        Self {
            inner,
            step: Some((state, step)),
        }
    }

    /// No step: the response passes through untouched.
    #[cfg_attr(not(feature = "_http_layers"), allow(dead_code))]
    pub(crate) fn passthrough(inner: F) -> Self {
        Self { inner, step: None }
    }
}

impl<F, T, R, E> Future for After<F, T, R>
where
    F: Future<Output = Result<R, E>>,
{
    type Output = Result<R, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let mut out = ready!(this.inner.poll(cx));
        if let (Ok(resp), Some((state, step))) = (&mut out, this.step.take()) {
            step(state, resp);
        }
        Poll::Ready(out)
    }
}
