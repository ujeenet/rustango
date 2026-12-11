//! Request ID middleware: give every request a unique ID.
//!
//! It sets an `X-Request-Id` response header and exposes the value
//! through the [`RequestId`] extractor. By default an inbound
//! `X-Request-Id` is reused only from a proxy named in
//! [`crate::middleware::real_ip::RealIpLayer::trust_proxies`], so an ID can follow a
//! call across services. [`RequestIdLayer::always_generate`] ignores it.
//!
//! ## Getting the id into your logs
//!
//! Mount [`crate::middleware::tracing_layer::TracingLayer`] as well. Its request
//! span declares a `request_id` field and [`record`] fills it, so
//! every event during the request carries the id, including events
//! from the ORM. Without that layer [`record`] does nothing and you
//! get only the response header. `Cli::mount_observability` mounts
//! both for you.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::request_id::{RequestIdLayer, RequestIdRouterExt, RequestId};
//! use rustango::middleware::tracing_layer::TracingLayer;
//!
//! let app = Router::new()
//!     .route("/me", get(handler))
//!     .request_id(RequestIdLayer::default())
//!     // Without this the id reaches the response header but not the log.
//!     .layer(TracingLayer::new());
//!
//! // No `req_id = …`: the span carries `request_id` for every event.
//! async fn handler(id: RequestId) -> String {
//!     tracing::info!("handling /me");
//!     format!("request {}", id.0)
//! }
//! ```
//!
//! [`RequestId`]: crate::middleware::request_id::RequestId
//! [`RequestIdLayer::always_generate`]: crate::middleware::request_id::RequestIdLayer::always_generate
//! [`record`]: crate::middleware::request_id::record

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequestParts, Request};
use axum::http::header::HeaderValue;
use axum::http::request::Parts;
use axum::http::Response;
use axum::middleware::Next;
use axum::Router;

const HEADER_NAME: &str = "x-request-id";

/// Settings for the request-ID middleware.
#[derive(Clone)]
#[non_exhaustive]
pub struct RequestIdLayer {
    /// Generate a fresh ID even when a trusted proxy sent one.
    pub always_generate: bool,
}

with_setters!(RequestIdLayer {
    with_always_generate => always_generate: bool,
});

impl Default for RequestIdLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestIdLayer {
    /// Reuse an inbound `X-Request-Id` from a trusted proxy, else generate one.
    #[must_use]
    pub fn new() -> Self {
        Self {
            always_generate: false,
        }
    }

    /// Always generate a fresh ID and ignore what the client sent.
    #[must_use]
    pub fn always_generate() -> Self {
        Self {
            always_generate: true,
        }
    }
}

/// Adds `.request_id(layer)` to a router.
pub trait RequestIdRouterExt {
    #[must_use]
    fn request_id(self, layer: RequestIdLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> RequestIdRouterExt for Router<S> {
    fn request_id(self, layer: RequestIdLayer) -> Self {
        let cfg = Arc::new(layer);
        self.layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let cfg = cfg.clone();
                async move { handle(cfg, req, next).await }
            },
        ))
    }
}

/// The request ID. Set when [`RequestIdLayer`] is mounted, and an
/// empty string when it is not.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

impl<S: Send + Sync> FromRequestParts<S> for RequestId {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<RequestId>()
            .cloned()
            .unwrap_or_else(|| RequestId(String::new())))
    }
}

/// Request marker: the id came from a trusted proxy's header.
#[derive(Clone, Copy)]
struct FromHeader;

/// Response marker: an inner layer replaced the id, so an outer one must
/// write this one to the header.
#[derive(Clone)]
struct Replaced(String);

async fn handle(cfg: Arc<RequestIdLayer>, mut req: Request<Body>, next: Next) -> Response<Body> {
    // A second mounted layer reuses the outer one's id, so the extension,
    // span and header carry one value. Only `always_generate` over an id
    // taken from a header replaces it: it was asked to trust no upstream.
    let inherited = req
        .extensions()
        .get::<RequestId>()
        .is_some_and(|r| !r.0.is_empty());
    let replaces =
        inherited && cfg.always_generate && req.extensions().get::<FromHeader>().is_some();
    if inherited && !replaces {
        return next.run(req).await;
    }
    // Any client can send the header, so only a trusted proxy's is kept.
    let trusted = req
        .extensions()
        .get::<crate::middleware::real_ip::TrustedPeer>()
        .is_some();
    let from_header = !cfg.always_generate
        && trusted
        && req
            .headers()
            .get(HEADER_NAME)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.is_empty() && is_safe(s));
    let id = if from_header {
        req.headers()[HEADER_NAME]
            .to_str()
            .unwrap_or_default()
            .to_owned()
    } else {
        generate_id()
    };

    // Put the id on the enclosing request span so every event during
    // this request carries it. Without that span this is a no-op and
    // the extractor below still works.
    record(&id);

    req.extensions_mut().remove::<FromHeader>();
    if from_header {
        req.extensions_mut().insert(FromHeader);
    }
    req.extensions_mut().insert(RequestId(id.clone()));
    let mut response = next.run(req).await;
    // An inner layer that replaced the id wins over this one's.
    let id = response
        .extensions()
        .get::<Replaced>()
        .map_or(id, |r| r.0.clone());
    if let Ok(v) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(HEADER_NAME, v);
    }
    if replaces {
        response.extensions_mut().insert(Replaced(id));
    }
    response
}

/// Record `id` on the current request span.
///
/// Like [`crate::middleware::tenant_log::record`]: the span declares an empty
/// `request_id` field and this fills it, so every event under the
/// span carries the id. It does nothing if no such span is active.
pub fn record(id: &str) {
    tracing::Span::current().record("request_id", id);
}

/// Generate a 16-byte URL-safe random ID.
fn generate_id() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Accept at most 128 visible ASCII characters, no quote or backslash,
/// so an inbound id cannot inject a header or a log field.
fn is_safe(s: &str) -> bool {
    s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_id_is_22_chars() {
        let id = generate_id();
        // 16 bytes base64-no-pad = ceil(16 * 4 / 3) = 22 chars
        assert_eq!(id.len(), 22);
    }

    #[test]
    fn generated_ids_are_unique() {
        let a = generate_id();
        let b = generate_id();
        assert_ne!(a, b);
    }

    #[test]
    fn is_safe_accepts_normal() {
        assert!(is_safe("abc-123_xyz"));
        assert!(is_safe("550e8400-e29b-41d4-a716-446655440000"));
    }

    #[test]
    fn is_safe_rejects_long_strings() {
        let long = "x".repeat(129);
        assert!(!is_safe(&long));
    }

    #[test]
    fn is_safe_rejects_newlines() {
        assert!(!is_safe("abc\ndef"));
        assert!(!is_safe("abc\rdef"));
    }

    #[test]
    fn is_safe_rejects_null_bytes() {
        assert!(!is_safe("abc\0def"));
    }

    /// The id served for `id` sent from `peer`, behind a layer trusting 10/8.
    async fn served_id_from(id: &str, peer: [u8; 4], xff: Option<&str>) -> String {
        use crate::middleware::real_ip::{RealIpLayer, RealIpRouterExt as _};
        use tower::ServiceExt as _;
        let app = Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .request_id(RequestIdLayer::default())
            .real_ip(
                RealIpLayer::default()
                    .trust_proxies(["10.0.0.0/8"])
                    .unwrap(),
            );
        let mut req = Request::builder().uri("/").header(HEADER_NAME, id);
        if let Some(xff) = xff {
            req = req.header("x-forwarded-for", xff);
        }
        let mut req = req.body(Body::empty()).unwrap();
        let addr = std::net::SocketAddr::from((peer, 4000));
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        let resp = app.oneshot(req).await.unwrap();
        resp.headers()[HEADER_NAME].to_str().unwrap().to_owned()
    }

    async fn served_id(id: &str, via_trusted_proxy: bool) -> String {
        let peer = if via_trusted_proxy {
            [10, 0, 0, 1]
        } else {
            [203, 0, 113, 9]
        };
        served_id_from(id, peer, Some("198.51.100.4")).await
    }

    /// Any client can send the header; only a trusted proxy's is kept.
    #[tokio::test]
    async fn inbound_id_is_kept_only_from_a_trusted_proxy() {
        assert_ne!(served_id("client-chosen", false).await, "client-chosen");
        assert_eq!(served_id("edge-1:abc", true).await, "edge-1:abc");
        let spaced = "a request_id=forged";
        assert_ne!(served_id(spaced, true).await, spaced);
        assert_ne!(served_id("a\"b", true).await, "a\"b");
    }

    /// Trust follows the peer, not whether it also sent X-Forwarded-For.
    #[tokio::test]
    async fn trusted_peer_without_forwarded_for_keeps_its_id() {
        assert_eq!(
            served_id_from("edge-2", [10, 0, 0, 5], None).await,
            "edge-2"
        );
        assert_ne!(
            served_id_from("edge-3", [203, 0, 113, 9], None).await,
            "edge-3"
        );
    }

    /// Two mounted layers still give one id: handler, response header and
    /// the outer layer's id agree.
    #[tokio::test]
    async fn double_mounted_layer_keeps_one_id() {
        use tower::ServiceExt as _;
        let app = Router::new()
            .route("/", axum::routing::get(|id: RequestId| async move { id.0 }))
            .request_id(RequestIdLayer::default())
            .request_id(RequestIdLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let header = resp.headers()[HEADER_NAME].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(header.as_bytes(), &body[..]);
    }

    /// An inner `always_generate` layer replaces an id the outer one took
    /// from a trusted proxy, and handler and header agree on the new one.
    #[tokio::test]
    async fn inner_always_generate_replaces_an_inbound_id() {
        use crate::middleware::real_ip::{RealIpLayer, RealIpRouterExt as _};
        use tower::ServiceExt as _;
        let app = Router::new()
            .route("/", axum::routing::get(|id: RequestId| async move { id.0 }))
            .request_id(RequestIdLayer::always_generate())
            .request_id(RequestIdLayer::default())
            .real_ip(
                RealIpLayer::default()
                    .trust_proxies(["10.0.0.0/8"])
                    .unwrap(),
            );
        let mut req = Request::builder()
            .uri("/")
            .header(HEADER_NAME, "edge-9")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [10, 0, 0, 1],
                4000,
            ))));
        let resp = app.oneshot(req).await.unwrap();
        let header = resp.headers()[HEADER_NAME].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_ne!(header, "edge-9");
        assert_eq!(header.as_bytes(), &body[..]);
    }

    /// The inherited id is not recorded on the span a second time.
    // `runtime` gates `tracing_subscriber`, which renders the span here.
    #[cfg(feature = "runtime")]
    #[tokio::test]
    async fn double_mounted_layer_records_the_id_once() {
        use tower::ServiceExt as _;
        use tracing::Instrument as _;
        let buf = crate::testkit::CaptureWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(sub);
        let app = Router::new()
            .route(
                "/",
                axum::routing::get(|| async {
                    tracing::info!(target: "rustango::request_id::tests", "in handler");
                    "ok"
                }),
            )
            .request_id(RequestIdLayer::default())
            .request_id(RequestIdLayer::default());
        let span = tracing::info_span!(
            target: "rustango::request_id::tests",
            "req",
            request_id = tracing::field::Empty
        );
        app.oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .instrument(span)
            .await
            .unwrap();
        assert_eq!(buf.contents().matches("request_id=").count(), 1);
    }

    #[test]
    fn defaults_honor_inbound() {
        let l = RequestIdLayer::default();
        assert!(!l.always_generate);
    }

    #[test]
    fn always_generate_overrides() {
        let l = RequestIdLayer::always_generate();
        assert!(l.always_generate);
    }
}
