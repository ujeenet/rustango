//! Method override: turn a POST into PUT, PATCH or DELETE from a
//! hidden form field or a header.
//!
//! An HTML `<form>` can only send GET or POST. The usual workaround,
//! is a hidden `_method` field or an
//! `X-HTTP-Method-Override` header naming the real verb, which the
//! server applies before routing.
//!
//! ## Why a tower Layer, not `Router::layer`
//!
//! `Router::layer(...)` runs after routing, around the chosen handler.
//! The method has to change before routing, so the layer must wrap the
//! whole Router. Use [`tower::ServiceBuilder`]:
//!
//! ```ignore
//! use rustango::middleware::method_override::MethodOverrideLayer;
//! use tower::ServiceBuilder;
//!
//! let inner: axum::Router = axum::Router::new()
//!     .route("/posts/{id}", axum::routing::delete(destroy));
//!
//! let app = ServiceBuilder::new()
//!     .layer(MethodOverrideLayer::default())
//!     .service(inner);
//!
//! // app is a Service — pass to axum::serve(listener, app.into_make_service()).
//! ```
//!
//! ```html
//! <form method="POST" action="/posts/42">
//!     <input type="hidden" name="_method" value="DELETE">
//!     <button>Delete</button>
//! </form>
//! ```
//!
//! ## Strategies
//!
//! The first one that matches wins:
//!
//! 1. The `X-HTTP-Method-Override` header. Preferred: it works with
//!    any Content-Type and needs no body parse.
//! 2. The `_method` form field, when the request is
//!    `application/x-www-form-urlencoded` and the body fits the limit
//!    (64 KiB by default).
//!
//! ## Safety
//!
//! - Only POST is rewritten. GET, HEAD and OPTIONS never are, whatever
//!   the client sends.
//! - The target verb must be in the allow-list. Default: PUT, PATCH,
//!   DELETE. Anything else is ignored.
//! - **Keep CSRF protection on.** A form now picks the verb, so a
//!   cross-site POST can reach a DELETE route. A rewritten request is
//!   no safer than the POST it arrived as.
//! - The form-field path reads the whole body into memory. A form over
//!   the limit gets `413`. For large uploads, use the header instead.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, Response};
use tower::Service;

use crate::http::api_errors::read_or_refuse;
use crate::http::content_negotiation::media_type;
use crate::middleware::after::take_ready;

const DEFAULT_HEADER: &str = "x-http-method-override";
const DEFAULT_FORM_FIELD: &str = "_method";
const DEFAULT_BODY_LIMIT: usize = 64 * 1024;

/// Settings for [`MethodOverrideService`]. It is a [`tower::Layer`],
/// so it works with `ServiceBuilder`.
#[derive(Clone)]
pub struct MethodOverrideLayer {
    cfg: Arc<MethodOverrideConfig>,
}

#[derive(Clone)]
struct MethodOverrideConfig {
    header_name: &'static str,
    form_field: &'static str,
    body_limit: usize,
    allowed: Vec<Method>,
}

impl Default for MethodOverrideLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl MethodOverrideLayer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cfg: Arc::new(MethodOverrideConfig {
                header_name: DEFAULT_HEADER,
                form_field: DEFAULT_FORM_FIELD,
                body_limit: DEFAULT_BODY_LIMIT,
                allowed: vec![Method::PUT, Method::PATCH, Method::DELETE],
            }),
        }
    }

    fn with<F: FnOnce(&mut MethodOverrideConfig)>(mut self, edit: F) -> Self {
        let inner = Arc::make_mut(&mut self.cfg);
        edit(inner);
        self
    }

    #[must_use]
    pub fn header(self, name: &'static str) -> Self {
        self.with(|c| c.header_name = name)
    }

    #[must_use]
    pub fn form_field(self, name: &'static str) -> Self {
        self.with(|c| c.form_field = name)
    }

    #[must_use]
    pub fn body_limit(self, n: usize) -> Self {
        self.with(|c| c.body_limit = n)
    }

    #[must_use]
    pub fn allowed(self, methods: Vec<Method>) -> Self {
        self.with(|c| c.allowed = methods)
    }
}

impl<S> tower::Layer<S> for MethodOverrideLayer {
    type Service = MethodOverrideService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        MethodOverrideService {
            inner,
            cfg: Arc::clone(&self.cfg),
        }
    }
}

/// The wrapped service. It checks each POST for an override and
/// changes the method before calling `inner`.
#[derive(Clone)]
pub struct MethodOverrideService<S> {
    inner: S,
    cfg: Arc<MethodOverrideConfig>,
}

impl<S> Service<Request<Body>> for MethodOverrideService<S>
where
    S: Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Response<Body>, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let cfg = Arc::clone(&self.cfg);
        let mut inner = take_ready(&mut self.inner);
        Box::pin(async move {
            match maybe_rewrite(req, &cfg).await {
                Ok(req) => inner.call(req).await,
                Err(refused) => Ok(refused),
            }
        })
    }
}

/// `Err` is the response to send instead: the body was consumed and
/// could not be read whole, so the handler must not see it empty.
async fn maybe_rewrite(
    req: Request<Body>,
    cfg: &MethodOverrideConfig,
) -> Result<Request<Body>, Response<Body>> {
    if req.method() != Method::POST {
        return Ok(req);
    }

    // 1. Header: cheap, no body parse.
    if let Some(target) = header_method(req.headers(), cfg.header_name) {
        if cfg.allowed.contains(&target) {
            return Ok(swap_method(req, target));
        }
    }

    // 2. Form field: only for a urlencoded body.
    if is_form_content_type(req.headers()) {
        let (parts, body) = req.into_parts();
        let bytes = read_or_refuse(body, cfg.body_limit).await?;
        if let Some(target) = form_method(&bytes, cfg.form_field) {
            if cfg.allowed.contains(&target) {
                let mut parts = parts;
                parts.method = target;
                return Ok(Request::from_parts(parts, Body::from(bytes)));
            }
        }
        return Ok(Request::from_parts(parts, Body::from(bytes)));
    }

    Ok(req)
}

fn header_method(headers: &HeaderMap, name: &str) -> Option<Method> {
    let raw = headers.get(name)?.to_str().ok()?.trim();
    Method::from_bytes(raw.to_ascii_uppercase().as_bytes()).ok()
}

fn is_form_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| media_type(ct) == "application/x-www-form-urlencoded")
}

fn form_method(bytes: &[u8], field: &str) -> Option<Method> {
    let body = std::str::from_utf8(bytes).ok()?;
    for pair in body.split('&') {
        // A field without `=` is not the end of the form.
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if percent_decode_eq(k, field) {
            let decoded = percent_decode_string(v);
            return Method::from_bytes(decoded.to_ascii_uppercase().as_bytes()).ok();
        }
    }
    None
}

// The crate's form decoder; the old copy decoded bytes as Latin-1.
use crate::http::url_codec::url_decode as percent_decode_string;

fn percent_decode_eq(encoded: &str, expected: &str) -> bool {
    percent_decode_string(encoded) == expected
}

fn swap_method(req: Request<Body>, target: Method) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts.method = target;
    Request::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc as StdArc;
    use tower::{Layer, ServiceExt};

    /// Wrap a Router so routing sees the rewritten method.
    fn wrap(
        inner: Router,
        layer: MethodOverrideLayer,
    ) -> MethodOverrideService<axum::routing::RouterIntoService<Body>> {
        layer.layer(inner.into_service::<Body>())
    }

    fn router_with_flags() -> (
        Router,
        StdArc<AtomicBool>,
        StdArc<AtomicBool>,
        StdArc<AtomicBool>,
        StdArc<AtomicBool>,
    ) {
        let post_seen = StdArc::new(AtomicBool::new(false));
        let put_seen = StdArc::new(AtomicBool::new(false));
        let patch_seen = StdArc::new(AtomicBool::new(false));
        let delete_seen = StdArc::new(AtomicBool::new(false));

        let p = post_seen.clone();
        let pu = put_seen.clone();
        let pa = patch_seen.clone();
        let d = delete_seen.clone();

        let r = Router::new().route(
            "/r",
            post(move || {
                let p = p.clone();
                async move {
                    p.store(true, Ordering::SeqCst);
                    "post"
                }
            })
            .put({
                let pu = pu.clone();
                move || {
                    let pu = pu.clone();
                    async move {
                        pu.store(true, Ordering::SeqCst);
                        "put"
                    }
                }
            })
            .patch({
                let pa = pa.clone();
                move || {
                    let pa = pa.clone();
                    async move {
                        pa.store(true, Ordering::SeqCst);
                        "patch"
                    }
                }
            })
            .delete({
                let d = d.clone();
                move || {
                    let d = d.clone();
                    async move {
                        d.store(true, Ordering::SeqCst);
                        "delete"
                    }
                }
            }),
        );
        (r, post_seen, put_seen, patch_seen, delete_seen)
    }

    fn req_with_header(method: Method, header: Option<(&str, &str)>) -> Request<Body> {
        let mut b = Request::builder().method(method).uri("/r");
        if let Some((k, v)) = header {
            b = b.header(k, v);
        }
        b.body(Body::empty()).unwrap()
    }

    fn req_form_body(form_body: &str) -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri("/r")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form_body.to_owned()))
            .unwrap()
    }

    #[tokio::test]
    async fn header_override_post_to_delete() {
        let (router, p, _, _, d) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_with_header(
                Method::POST,
                Some(("x-http-method-override", "DELETE")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(!p.load(Ordering::SeqCst), "post handler should NOT fire");
        assert!(d.load(Ordering::SeqCst), "delete handler should fire");
    }

    #[tokio::test]
    async fn header_override_post_to_put() {
        let (router, _, pu, _, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_with_header(
                Method::POST,
                Some(("x-http-method-override", "PUT")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(pu.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn header_override_post_to_patch_case_insensitive() {
        let (router, _, _, pa, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_with_header(
                Method::POST,
                Some(("x-http-method-override", "patch")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(pa.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn header_override_to_get_is_ignored() {
        let (router, p, _, _, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_with_header(
                Method::POST,
                Some(("x-http-method-override", "GET")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(p.load(Ordering::SeqCst), "POST handler still fires");
    }

    #[tokio::test]
    async fn form_field_override() {
        let (router, _, _, _, d) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_form_body("_method=DELETE&id=42"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(d.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn form_field_lowercase_value() {
        let (router, _, _, pa, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc.oneshot(req_form_body("_method=patch")).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(pa.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn form_field_url_encoded_value() {
        let (router, _, pu, _, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc.oneshot(req_form_body("_method=P%55T")).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(pu.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn form_field_unsupported_method_passes_through_as_post() {
        let (router, p, _, _, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc.oneshot(req_form_body("_method=GET")).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(p.load(Ordering::SeqCst), "fall back to POST");
    }

    #[tokio::test]
    async fn header_takes_precedence_over_form() {
        let (router, _, _, pa, d) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let req = Request::builder()
            .method(Method::POST)
            .uri("/r")
            .header("x-http-method-override", "PATCH")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("_method=DELETE"))
            .unwrap();
        let resp = svc.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(pa.load(Ordering::SeqCst), "header wins");
        assert!(!d.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn get_is_never_overridden() {
        let r = Router::new().route(
            "/r",
            axum::routing::get(|| async { "get" }).delete(|| async { "delete" }),
        );
        let svc = wrap(r, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_with_header(
                Method::GET,
                Some(("x-http-method-override", "DELETE")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"get");
    }

    /// An over-limit form must not reach the handler with an empty body.
    #[tokio::test]
    async fn body_above_limit_is_413_and_never_reaches_the_handler() {
        let p = StdArc::new(AtomicBool::new(false));
        let pc = p.clone();
        let r = Router::new().route(
            "/r",
            post(move || {
                let pc = pc.clone();
                async move {
                    pc.store(true, Ordering::SeqCst);
                    "post"
                }
            }),
        );
        let svc = wrap(r, MethodOverrideLayer::default().body_limit(8));

        let req = Request::builder()
            .method(Method::POST)
            .uri("/r")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(
                "_method=DELETE&pad=".to_owned() + &"x".repeat(100),
            ))
            .unwrap();
        let resp = svc.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            !p.load(Ordering::SeqCst),
            "the handler ran on a consumed, empty body"
        );
    }

    #[tokio::test]
    async fn non_form_body_does_not_get_parsed() {
        let p = StdArc::new(AtomicBool::new(false));
        let pc = p.clone();
        let r = Router::new().route(
            "/r",
            post(move || {
                let pc = pc.clone();
                async move {
                    pc.store(true, Ordering::SeqCst);
                    "post"
                }
            }),
        );
        let svc = wrap(r, MethodOverrideLayer::default());
        let req = Request::builder()
            .method(Method::POST)
            .uri("/r")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"_method":"DELETE"}"#))
            .unwrap();
        let resp = svc.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(p.load(Ordering::SeqCst));
    }

    // -------- pure helpers

    #[test]
    fn percent_decode_basic() {
        assert_eq!(percent_decode_string("hello"), "hello");
        assert_eq!(percent_decode_string("hello%20world"), "hello world");
        assert_eq!(percent_decode_string("hello+world"), "hello world");
        assert_eq!(percent_decode_string("a%21"), "a!");
    }

    /// UTF-8, not Latin-1: `%C3%A9` is one `é`, not `Ã©`.
    #[test]
    fn percent_decode_reads_utf8() {
        assert_eq!(percent_decode_string("caf%C3%A9"), "café");
    }

    #[test]
    fn percent_decode_handles_bad_escape() {
        assert_eq!(percent_decode_string("100%"), "100%");
        assert_eq!(percent_decode_string("a%ZZ"), "a%ZZ");
    }

    /// A field without `=` does not hide the one after it.
    #[tokio::test]
    async fn a_field_without_a_value_does_not_end_the_form() {
        let (router, _, _, _, d) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let resp = svc
            .oneshot(req_form_body("draft&_method=DELETE"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(d.load(Ordering::SeqCst), "sent as POST");
    }

    /// A smaller limit set outside this layer is a `413` too, with a body.
    #[tokio::test]
    async fn an_outer_body_limit_is_413() {
        let (router, _, _, _, _) = router_with_flags();
        let svc = wrap(router, MethodOverrideLayer::default());
        let body = http_body_util::Limited::new(Body::from("_method=DELETE"), 4);
        let mut req = req_form_body("");
        *req.body_mut() = Body::new(body);
        let resp = svc.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        assert!(!bytes.is_empty(), "an empty answer");
    }
}
