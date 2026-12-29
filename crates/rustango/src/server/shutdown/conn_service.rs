//! The app as one connection calls it.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Waker};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use futures_util::future::Either;
use hyper::body::Incoming;
use tower::util::{Oneshot, ServiceExt as _};

use super::{App, ConnClock, Shutdown};

/// One connection's own copy of the app, called in place. A copy per request
/// would write to reference counts all cores share, which gets slower with
/// every core.
pub(super) struct ConnService<A> {
    app: RefCell<A>,
    addr: SocketAddr,
    shutdown: Shutdown,
    clock: Arc<ConnClock>,
}

impl<A> ConnService<A> {
    pub(super) fn new(app: A, addr: SocketAddr, shutdown: Shutdown, clock: Arc<ConnClock>) -> Self {
        Self {
            app: RefCell::new(app),
            addr,
            shutdown,
            clock,
        }
    }
}

/// HTTP/2 names the host in `:authority`. Give the app the `Host` it reads,
/// as RFC 9113 (8.3.1) has a proxy to HTTP/1.1 do.
#[cfg(feature = "http2")]
fn fill_host<B>(req: &mut Request<B>) {
    use axum::http::{header::HOST, HeaderValue, Version};
    if req.version() != Version::HTTP_2 || req.headers().contains_key(HOST) {
        return;
    }
    let authority = req.uri().authority();
    if let Some(host) = authority.and_then(|a| HeaderValue::from_str(a.as_str()).ok()) {
        req.headers_mut().insert(HOST, host);
    }
}

impl<A: App> hyper::service::Service<Request<Incoming>> for ConnService<A> {
    type Response = A::Response;
    type Error = A::Error;
    type Future = Either<A::Future, Oneshot<A, Request<Body>>>;

    fn call(&self, mut req: Request<Incoming>) -> Self::Future {
        // `ConnectInfo` feeds `access_log`, IP filters and per-IP limits.
        req.extensions_mut().insert(ConnectInfo(self.addr));
        req.extensions_mut().insert(self.shutdown.clone());
        self.clock.mark_served();
        #[cfg(feature = "http2")]
        fill_host(&mut req);
        let req = req.map(Body::new);
        let mut app = self.app.borrow_mut();
        // hyper gives no waker here, so an app that must wait moves into the
        // future, with any place it took in a queue.
        if app
            .poll_ready(&mut Context::from_waker(Waker::noop()))
            .is_ready()
        {
            Either::Left(app.call(req))
        } else {
            let fresh = app.clone();
            Either::Right(std::mem::replace(&mut *app, fresh).oneshot(req))
        }
    }
}
