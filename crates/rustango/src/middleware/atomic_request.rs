//! One `atomic` block per write request, so a request that fails rolls back
//! every write it made on the request's pool.
//!
//! The server builders take [`AtomicRequests`]; a hand-built router takes
//! the layer:
//!
//! ```no_run
//! # fn demo(pool: rustango::sql::Pool, routes: axum::Router) -> axum::Router {
//! use rustango::middleware::atomic_request::AtomicRequestLayer;
//! use rustango::sql::{AtomicOptions, Isolation};
//!
//! routes.layer(AtomicRequestLayer::new(pool).options(
//!     AtomicOptions::new().isolation(Isolation::ReadCommitted),
//! ))
//! # }
//! ```
//!
//! - POST, PUT, PATCH, DELETE and other unsafe methods run the handler in
//!   [`atomic`](crate::sql::atomic) on the request's pool. GET, HEAD,
//!   OPTIONS, TRACE and QUERY pass through with no `BEGIN`.
//! - A response that is not 2xx or 3xx rolls back and is sent as is. A
//!   panic rolls back and unwinds on to the outer panic guard.
//! - A failed `COMMIT` drops the handler's response, cookies included:
//!   a serialization failure, deadlock, lock timeout or `SQLITE_BUSY` is a
//!   `503` with `Retry-After`, anything else a `500`. Nothing is retried.
//!   A response that rolls back after a statement in the block lost such a
//!   conflict is replaced by the same `503`.
//! - Each write request holds one pool connection from the start of its
//!   handler to its end, so at most `max_connections` write requests run at
//!   once per pool: size the pool for your concurrent writes, and keep slow
//!   outbound calls out of write handlers. Its body is read before the block
//!   begins, up to 2 MiB, so a client that sends it slowly holds none.
//! - SQLite blocks begin deferred, so a POST that writes nothing takes no
//!   write lock.
//!
//! Layers inside this one (those on your own router) run in the block;
//! what they write on the pool commits or rolls back with the request.
//! Writes that must survive a rollback go through
//! [`outside_atomic`](crate::sql::outside_atomic), which runs them when the
//! block ends. A `DatabaseCache` on the request's pool reads in the block,
//! queues its writes the same way, and refuses `incr` and `add`.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use tower::{Layer, Service, ServiceExt as _};

use super::logged_path::LoggedPath;
use crate::http::api_errors::ApiError;
use crate::sql::{AtomicOptions, ExecError, Pool};

/// What the server builders wrap the app's routes with. Its only knob is
/// the [`AtomicOptions`] each block begins with.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct AtomicRequests {
    opts: AtomicOptions,
}

impl AtomicRequests {
    /// Blocks begin as [`AtomicOptions::new`] says, but deferred on SQLite.
    pub fn new() -> Self {
        Self::default()
    }

    /// How each request's block begins.
    pub fn options(mut self, opts: AtomicOptions) -> Self {
        self.opts = opts;
        self
    }
}

#[derive(Clone)]
enum Source {
    Fixed(Pool),
    #[cfg(feature = "tenancy")]
    Tenant,
}

/// The layer behind [`AtomicRequests`], for a hand-built router. Put it
/// inside every layer that must see the final response after `COMMIT`
/// (idempotency stores, response caches) and outside the handler; on a
/// `Router` add it before those layers.
#[derive(Clone)]
#[must_use]
pub struct AtomicRequestLayer {
    source: Source,
    opts: AtomicOptions,
}

impl AtomicRequestLayer {
    /// Each write request runs in a block on `pool`.
    pub fn new(pool: Pool) -> Self {
        Self {
            source: Source::Fixed(pool),
            opts: AtomicOptions::new(),
        }
    }

    /// Each write request runs in a block on its tenant's pool, the one
    /// every tenant extractor in the request then serves. Requests with no
    /// tenant pass through; one whose tenant cannot be resolved gets `500`.
    #[cfg(feature = "tenancy")]
    pub fn tenant() -> Self {
        Self {
            source: Source::Tenant,
            opts: AtomicOptions::new(),
        }
    }

    /// How each request's block begins.
    pub fn options(mut self, opts: AtomicOptions) -> Self {
        self.opts = opts;
        self
    }

    /// This layer with `requests`' settings.
    #[cfg(any(feature = "runserver", feature = "tenancy"))]
    pub(crate) fn with(self, requests: &AtomicRequests) -> Self {
        self.options(requests.opts.clone())
    }
}

impl<S> Layer<S> for AtomicRequestLayer {
    type Service = AtomicRequestService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AtomicRequestService {
            inner,
            source: self.source.clone(),
            opts: self.opts.clone(),
        }
    }
}

/// The service [`AtomicRequestLayer`] wraps a router in.
#[derive(Clone)]
pub struct AtomicRequestService<S> {
    inner: S,
    source: Source,
    opts: AtomicOptions,
}

impl<S> Service<Request<Body>> for AtomicRequestService<S>
where
    S: Service<Request<Body>, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        // Each call drives its own clone of `inner` to readiness.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let inner = self.inner.clone();
        let (source, opts) = (self.source.clone(), self.opts.clone());
        Box::pin(async move {
            if !writes(req.method()) {
                return inner.oneshot(req).await;
            }
            let req = read_ahead(req).await;
            let (req, pool) = match source {
                Source::Fixed(pool) => (req, pool),
                #[cfg(feature = "tenancy")]
                Source::Tenant => match tenant_pool(req).await {
                    Choice::Pool(req, pool) => (req, pool),
                    Choice::Pass(req) => return inner.oneshot(req).await,
                    Choice::Refuse(resp) => return Ok(resp),
                },
            };
            Ok(run(&pool, opts, inner, req).await)
        })
    }
}

/// Whether `m` may write: everything but the safe methods.
fn writes(m: &Method) -> bool {
    !crate::http::urls::is_safe_method(m.as_str())
}

/// How much of a write's body is read before its block begins: axum's
/// default extractor limit, so most bodies are read whole.
const READ_AHEAD: usize = 2 << 20;

/// `req` with its body read first, so a client sending it slowly holds no
/// pool connection. A longer body streams on after what was read.
async fn read_ahead(req: Request<Body>) -> Request<Body> {
    let (parts, body) = req.into_parts();
    let body = match crate::http::body::collect_capped(body, READ_AHEAD).await {
        Ok(Ok(bytes)) => Body::from(bytes),
        Ok(Err(whole)) => whole,
        // Handed on, so the handler answers it as before (413 past a cap).
        Err(e) => {
            let failed: Result<axum::body::Bytes, _> = Err(e.into_inner());
            Body::from_stream(futures_util::stream::iter([failed]))
        }
    };
    Request::from_parts(parts, body)
}

/// A 2xx or 3xx response commits; anything else rolls back.
fn keeps(status: StatusCode) -> bool {
    status.is_success() || status.is_redirection()
}

/// Run `inner` for `req` in one block on `pool`.
async fn run<S>(pool: &Pool, opts: AtomicOptions, inner: S, req: Request<Body>) -> Response
where
    S: Service<Request<Body>, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send + 'static,
{
    let at = Arc::new(At {
        request_id: request_id(&req),
        method: req.method().clone(),
        path: LoggedPath::of(&req),
    });
    let inside = Arc::clone(&at);
    let out = crate::sql::atomic_request(
        pool,
        opts,
        move |tx| {
            Box::pin(async move {
                let ran = crate::panic_guard::catch_unwind(inner.oneshot(req)).await;
                Ok(ran.map(|r| match r {
                    // A failure after a lost conflict is the conflict's: a retry can win.
                    Ok(resp) if !keeps(resp.status()) && tx.lost_a_conflict() => {
                        conflict(&inside, &"a statement lost a conflict")
                    }
                    Ok(resp) => resp,
                    Err(never) => match never {},
                }))
            })
        },
        |ran: &std::thread::Result<Response>| ran.as_ref().is_ok_and(|r| keeps(r.status())),
    )
    .await;
    match out {
        Ok(Ok(resp)) => resp,
        // Rolled back; the outer panic guard logs it and answers 500.
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(e) => failed(&e, &at),
    }
}

/// What a log line names of a request the handler consumed.
struct At {
    request_id: String,
    method: Method,
    path: LoggedPath,
}

/// `503` with `Retry-After` for a request whose block lost a conflict.
fn conflict(at: &At, e: &dyn std::fmt::Display) -> Response {
    tracing::warn!(
        target: "rustango::atomic_request",
        request_id = at.request_id, method = %at.method, path = %at.path, error = %e,
        "request transaction lost a conflict; answered 503"
    );
    ApiError::unavailable("conflict, try again", 1).into_response()
}

fn request_id(req: &Request<Body>) -> String {
    #[cfg(feature = "_http_layers")]
    if let Some(id) = req
        .extensions()
        .get::<crate::middleware::request_id::RequestId>()
    {
        return id.0.clone();
    }
    let _ = req;
    "-".to_owned()
}

/// The response for a block that could not begin or commit. The handler's
/// response describes writes that did not happen, so it is dropped.
fn failed(e: &ExecError, at: &At) -> Response {
    let context = format!(
        "request transaction failed: {} {} {}",
        at.request_id, at.method, at.path
    );
    ApiError::database(&context, e, StatusCode::INTERNAL_SERVER_ERROR).into_response()
}

#[cfg(feature = "tenancy")]
enum Choice {
    Pool(Request<Body>, Pool),
    Pass(Request<Body>),
    Refuse(Response),
}

/// The tenant pool `req` writes to, stored on it so every extractor
/// further in serves the same one. Fails closed: a tenant whose pool is
/// unknown is refused, never served from the registry pool.
#[cfg(feature = "tenancy")]
async fn tenant_pool(req: Request<Body>) -> Choice {
    use crate::core::tenant::RequestTenant;
    use crate::core::tenant::{store_org, DispatchedOrg, RequestPool};
    use crate::tenancy::extractors::{MountedTenantContext, TenantRejection};

    let refuse = |r: TenantRejection| Choice::Refuse(r.into_response());
    let fault = |what: String| refuse(TenantRejection::Internal(what));
    let (mut parts, body) = req.into_parts();
    match RequestTenant::get(&parts.extensions) {
        Some(RequestTenant::Global | RequestTenant::Unmatched) => {
            return Choice::Pass(Request::from_parts(parts, body));
        }
        Some(RequestTenant::Unknown) => {
            return Choice::Refuse(crate::core::tenant::refusal(&parts.extensions));
        }
        _ => {}
    }
    let Some(mounted) = MountedTenantContext::of(&parts.extensions) else {
        // No tenant context: no tenant pool for the handler to write to.
        return Choice::Pass(Request::from_parts(parts, body));
    };
    if parts.extensions.get::<DispatchedOrg>().is_none() {
        // A hand-built stack: resolve once here, for every layer further in.
        let org = match mounted.resolve(&parts).await {
            Ok(Some(org)) => org,
            Ok(None) => return Choice::Pass(Request::from_parts(parts, body)),
            Err(e) => return refuse(e.into()),
        };
        store_org(&mut parts.extensions, org);
    }
    let Some(org) = parts.extensions.get::<DispatchedOrg>().map(|d| d.0.clone()) else {
        return fault("no tenant org".into());
    };
    if !RequestPool::stored(&parts.extensions) {
        return fault(format!("tenant `{}` has no stored pool", org.slug));
    }
    let Some(mounted) = MountedTenantContext::of(&parts.extensions) else {
        return refuse(TenantRejection::MissingContext);
    };
    match mounted.pool_for(&parts.extensions, &org).await {
        Ok(pool) => Choice::Pool(Request::from_parts(parts, body), pool),
        Err(e) => refuse(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(feature = "sqlite", feature = "tenancy"))]
    use axum::Extension;

    /// The line of a failed block hides the path segments the access log hides.
    #[cfg(all(feature = "sqlite", feature = "_http_layers", feature = "runtime"))]
    #[test]
    fn a_failed_block_logs_the_path_without_its_token() {
        use crate::middleware::access_log::{AccessLogLayer, AccessLogRouterExt as _};
        use crate::testkit::CaptureWriter;
        let buf = CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let status = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                let pool = Pool::connect("sqlite::memory:").await.unwrap();
                pool.close().await;
                let app = axum::Router::new()
                    .route("/reset/{token}", axum::routing::post(|| async { "ran" }))
                    .layer(AtomicRequestLayer::new(pool))
                    .access_log(AccessLogLayer::default().redact_path("/reset/{token}"));
                let req = Request::post("/reset/SECRET1").body(Body::empty()).unwrap();
                app.oneshot(req).await.unwrap().status()
            })
        });
        assert!(status.is_server_error(), "{status}");
        let out = buf.contents();
        assert!(out.contains("request transaction failed"), "{out}");
        assert!(!out.contains("SECRET1"), "{out}");
    }

    /// A mounted tenant context whose org has no stored pool (no id) is
    /// refused, never served from another pool.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn a_tenant_without_a_stored_pool_is_refused() {
        use crate::core::tenant::Org;
        use crate::tenancy::extractors::TenantContext;
        use crate::tenancy::session::SessionSecret;
        use crate::tenancy::{ChainResolver, OrgResolver, TenancyError, TenantPools};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct NoId;
        #[async_trait::async_trait]
        impl OrgResolver for NoId {
            async fn resolve(
                &self,
                _: &axum::http::request::Parts,
                _: &Pool,
            ) -> Result<Option<Org>, TenancyError> {
                Ok(Some(Org::new("noid")))
            }
        }
        let reg = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let ctx = Arc::new(TenantContext::new(
            Arc::new(TenantPools::new(reg)),
            ChainResolver::new().push(NoId),
            SessionSecret::from_bytes(vec![7u8; 32]),
            SessionSecret::from_bytes(vec![7u8; 32]),
        ));
        let ran = Arc::new(AtomicBool::new(false));
        let seen = ran.clone();
        let app = axum::Router::new()
            .route(
                "/",
                axum::routing::post(move || {
                    seen.store(true, Ordering::SeqCst);
                    async { "ran" }
                }),
            )
            .layer(AtomicRequestLayer::tenant())
            .layer(Extension(ctx.clone()));
        // Resolved here, and by a layer further out: the same answer.
        let outer = app.clone().layer(axum::middleware::from_fn(
            |req: Request<Body>, next: axum::middleware::Next| async move {
                let (mut parts, body) = req.into_parts();
                crate::core::tenant::RequestTenant::resolve(&mut parts).await;
                next.run(Request::from_parts(parts, body)).await
            },
        ));
        let outer = outer.layer(Extension(ctx.clone()));
        for app in [app, outer] {
            let req = Request::post("/").body(Body::empty()).unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        }
        assert!(
            !ran.load(Ordering::SeqCst),
            "the handler ran without a block"
        );
    }

    #[test]
    fn only_safe_methods_skip_the_block() {
        for m in ["GET", "HEAD", "OPTIONS", "TRACE", "QUERY"] {
            assert!(!writes(&Method::from_bytes(m.as_bytes()).unwrap()), "{m}");
        }
        for m in ["POST", "PUT", "PATCH", "DELETE", "PURGE"] {
            assert!(writes(&Method::from_bytes(m.as_bytes()).unwrap()), "{m}");
        }
    }

    #[test]
    fn only_2xx_and_3xx_commit() {
        assert!(keeps(StatusCode::CREATED));
        assert!(keeps(StatusCode::SEE_OTHER));
        for s in [400, 403, 404, 409, 500, 503] {
            assert!(!keeps(StatusCode::from_u16(s).unwrap()), "{s}");
        }
    }
}
