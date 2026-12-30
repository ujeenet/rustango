//! Per-request CSP nonce middleware.
//!
//! A strict Content-Security-Policy blocks inline `<script>` tags.
//! The standard way around that is a nonce per request: the server
//! makes a random token, puts it in the CSP header as
//! `script-src 'nonce-XYZ'`, and writes the same token on each
//! inline tag. The browser runs only the tags whose nonce matches.
//!
//! ## Wire-up
//!
//! ```ignore
//! use rustango::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt, Nonce};
//! use rustango::middleware::security_headers::{SecurityHeadersLayer, CspBuilder};
//! use rustango::middleware::csp_nonce::CSP_NONCE_PLACEHOLDER;
//!
//! // 1. Reference the placeholder in your CSP. The middleware
//! //    substitutes the real nonce per-request.
//! let csp = CspBuilder::strict_starter()
//!     .script_src(&["'self'", CSP_NONCE_PLACEHOLDER])
//!     .style_src(&["'self'", CSP_NONCE_PLACEHOLDER])
//!     .build();
//!
//! let app = axum::Router::new()
//!     .route("/", axum::routing::get(home))
//!     .security_headers(SecurityHeadersLayer::strict().csp(csp))
//!     .csp_nonce(CspNonceLayer::default());
//!
//! // 2. Read the nonce in your handler so you can render it.
//! async fn home(axum::Extension(nonce): axum::Extension<Nonce>) -> axum::response::Html<String> {
//!     axum::response::Html(format!(
//!         "<script nonce=\"{}\">console.log('hi')</script>",
//!         nonce.value()
//!     ))
//! }
//! ```
//!
//! ## How substitution works
//!
//! After the handler runs, the middleware reads the response's
//! `content-security-policy` header, or the report-only one. Every
//! copy of [`CSP_NONCE_PLACEHOLDER`] becomes this request's nonce.
//! If the placeholder is absent, the header is left as it is.
//!
//! [`CSP_NONCE_PLACEHOLDER`]: crate::middleware::csp_nonce::CSP_NONCE_PLACEHOLDER

use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::HeaderValue;
use axum::http::Response;
use axum::Router;

/// Put this in your CSP wherever the per-request nonce should go,
/// inside the source list of `script-src`, `style-src` and so on:
///
/// ```ignore
/// CspBuilder::strict_starter()
///     .script_src(&["'self'", CSP_NONCE_PLACEHOLDER])
/// ```
///
/// The CSP ends up with `'nonce-XYZ'`, so the placeholder already
/// includes the quotes and the `nonce-` prefix.
pub const CSP_NONCE_PLACEHOLDER: &str = "'nonce-__RUSTANGO_NONCE__'";

const PLACEHOLDER_TOKEN: &str = "__RUSTANGO_NONCE__";

/// Per-request nonce. Stored in `request.extensions` by the middleware;
/// pull it out via `axum::Extension<Nonce>` in your handler.
///
/// Drawn on first read, so a response that never uses it costs no
/// randomness. Every clone of one request's nonce reads the same value.
#[derive(Debug, Clone)]
pub struct Nonce {
    inner: Arc<LazyNonce>,
}

#[derive(Debug)]
struct LazyNonce {
    bytes: usize,
    value: OnceLock<String>,
}

impl Nonce {
    fn lazy(bytes: usize) -> Self {
        Self {
            inner: Arc::new(LazyNonce {
                bytes,
                value: OnceLock::new(),
            }),
        }
    }

    #[must_use]
    pub fn value(&self) -> &str {
        self.inner
            .value
            .get_or_init(|| generate_nonce(self.inner.bytes))
    }

    /// The value if something already read it; never draws one.
    #[cfg_attr(not(feature = "cache-page"), allow(dead_code))]
    pub(crate) fn drawn(&self) -> Option<&str> {
        self.inner.value.get().map(String::as_str)
    }

    #[must_use]
    pub fn into_string(self) -> String {
        let _ = self.value();
        Arc::try_unwrap(self.inner).map_or_else(
            |arc| arc.value.get().cloned().unwrap_or_default(),
            |n| n.value.into_inner().unwrap_or_default(),
        )
    }
}

const MIN_BYTES: usize = 8;
const MAX_BYTES: usize = 64;

/// CSP nonce middleware configuration.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CspNonceLayer {
    /// Random bytes per nonce, before base64. OWASP recommends 16.
    pub bytes: usize,
}

with_setters!(CspNonceLayer {
    with_bytes => bytes: usize,
});

impl Default for CspNonceLayer {
    fn default() -> Self {
        Self { bytes: 16 }
    }
}

impl CspNonceLayer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the nonce byte length. Min 8, max 64.
    #[must_use]
    pub fn bytes(mut self, n: usize) -> Self {
        self.bytes = n.clamp(MIN_BYTES, MAX_BYTES);
        self
    }
}

pub trait CspNonceRouterExt {
    #[must_use]
    fn csp_nonce(self, layer: CspNonceLayer) -> Self;
}

tokio::task_local! {
    static CURRENT_NONCE: Nonce;
}

/// This request's nonce, for a template rendered inside the layer.
/// The bundled admin, console and tenant login read it.
#[must_use]
pub fn current() -> Option<String> {
    CURRENT_NONCE.try_with(|n| n.value().to_owned()).ok()
}

/// Run `f` as if under the layer with `nonce`, for render tests.
#[cfg(all(test, feature = "admin"))]
pub(crate) async fn scoped<F: std::future::Future>(nonce: &str, f: F) -> F::Output {
    let nonce = Nonce {
        inner: Arc::new(LazyNonce {
            bytes: 0,
            value: OnceLock::from(nonce.to_owned()),
        }),
    };
    CURRENT_NONCE.scope(nonce, f).await
}

/// ` nonce="…"` for an inline tag built in Rust; empty outside the layer.
/// The nonce is base64url, so it needs no escaping.
#[must_use]
// Its callers (admin pages, livereload, member auth) are gated off a bare `csp-nonce` build.
#[cfg_attr(not(feature = "admin"), allow(dead_code))]
pub(crate) fn nonce_attr() -> String {
    current().map_or_else(String::new, |n| format!(r#" nonce="{n}""#))
}

impl<S: Clone + Send + Sync + 'static> CspNonceRouterExt for Router<S> {
    fn csp_nonce(self, layer: CspNonceLayer) -> Self {
        self.layer(NonceLayer::from(layer))
    }
}

impl From<CspNonceLayer> for NonceLayer {
    fn from(layer: CspNonceLayer) -> Self {
        // Clamped here too: the field and `with_bytes` skip the setter's clamp.
        Self {
            bytes: layer.bytes.clamp(MIN_BYTES, MAX_BYTES),
        }
    }
}

/// The tower layer behind [`CspNonceRouterExt::csp_nonce`].
#[derive(Clone, Copy)]
pub(crate) struct NonceLayer {
    bytes: usize,
}

impl<S> tower::Layer<S> for NonceLayer {
    type Service = NonceService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        NonceService {
            inner,
            bytes: self.bytes,
        }
    }
}

#[derive(Clone)]
pub(crate) struct NonceService<S> {
    inner: S,
    bytes: usize,
}

impl<S> tower::Service<Request<Body>> for NonceService<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = crate::middleware::after::After<
        tokio::task::futures::TaskLocalFuture<Nonce, S::Future>,
        Nonce,
        Response<Body>,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        // A nested layer reuses the outer nonce, so page and header agree.
        let nonce = match req.extensions().get::<Nonce>() {
            Some(outer) => outer.clone(),
            None => {
                let n = Nonce::lazy(self.bytes);
                req.extensions_mut().insert(n.clone());
                n
            }
        };
        // In scope for the inner `call` and every poll of its future.
        let inner = CURRENT_NONCE.sync_scope(nonce.clone(), || self.inner.call(req));
        let scoped = CURRENT_NONCE.scope(nonce.clone(), inner);
        crate::middleware::after::After::new(scoped, nonce, substitute_nonce)
    }
}

fn generate_nonce(byte_len: usize) -> String {
    // A CSPRNG: a guessable nonce lets an attacker write an inline
    // script that the strict CSP would then run.
    crate::crypto::random::token_b64url(byte_len)
}

#[allow(clippy::needless_pass_by_value)] // the `After` step owns its state
fn substitute_nonce(nonce: Nonce, response: &mut Response<Body>) {
    use axum::http::header::{CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY_REPORT_ONLY};
    for name in [CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY_REPORT_ONLY] {
        // Every line: a browser enforces them all.
        let axum::http::header::Entry::Occupied(mut lines) = response.headers_mut().entry(name)
        else {
            continue;
        };
        for line in lines.iter_mut() {
            let replaced = line
                .to_str()
                .ok()
                .filter(|s| s.contains(PLACEHOLDER_TOKEN))
                .and_then(|s| {
                    HeaderValue::from_str(&s.replace(PLACEHOLDER_TOKEN, nonce.value())).ok()
                });
            if let Some(value) = replaced {
                *line = value;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::{HeaderName, HeaderValue};
    use axum::http::Request;
    use axum::routing::get;
    use axum::Extension;
    use tower::ServiceExt;

    #[test]
    fn placeholder_format_includes_nonce_prefix_and_quotes() {
        // Sanity check — used directly in user CSPs.
        assert_eq!(CSP_NONCE_PLACEHOLDER, "'nonce-__RUSTANGO_NONCE__'");
    }

    #[test]
    fn nonce_bytes_is_clamped() {
        assert_eq!(CspNonceLayer::new().bytes(0).bytes, 8);
        assert_eq!(CspNonceLayer::new().bytes(1000).bytes, 64);
        assert_eq!(CspNonceLayer::new().bytes(20).bytes, 20);
    }

    #[test]
    fn generated_nonce_is_url_safe_base64() {
        let n = generate_nonce(16);
        assert!(n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        // 16 raw bytes -> ceil(16 * 4 / 3) = 22 chars (no padding).
        assert_eq!(n.len(), 22);
    }

    #[test]
    fn each_nonce_is_unique() {
        let a = generate_nonce(16);
        let b = generate_nonce(16);
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn handler_can_read_nonce_via_extension() {
        async fn h(Extension(nonce): Extension<Nonce>) -> String {
            nonce.value().to_owned()
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        // Each call generates a fresh 22-char token.
        assert_eq!(body.len(), 22);
    }

    #[tokio::test]
    async fn nonce_substituted_into_csp_header() {
        async fn h() -> ([(&'static str, &'static str); 1], &'static str) {
            (
                [(
                    "content-security-policy",
                    "script-src 'self' 'nonce-__RUSTANGO_NONCE__'",
                )],
                "ok",
            )
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = resp
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            !csp.contains("__RUSTANGO_NONCE__"),
            "placeholder should be replaced"
        );
        assert!(csp.contains("'nonce-"), "rendered nonce should be present");
    }

    #[tokio::test]
    async fn nonce_substituted_into_report_only_csp_too() {
        async fn h() -> ([(&'static str, &'static str); 1], &'static str) {
            (
                [(
                    "content-security-policy-report-only",
                    "script-src 'nonce-__RUSTANGO_NONCE__'",
                )],
                "ok",
            )
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = resp
            .headers()
            .get("content-security-policy-report-only")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!csp.contains("__RUSTANGO_NONCE__"));
    }

    #[tokio::test]
    async fn csp_without_placeholder_is_untouched() {
        async fn h() -> ([(&'static str, &'static str); 1], &'static str) {
            ([("content-security-policy", "script-src 'self'")], "ok")
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.headers()
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap(),
            "script-src 'self'"
        );
    }

    #[tokio::test]
    async fn csp_substitutes_consistently_with_handler_nonce() {
        // The same nonce should appear in BOTH the header AND whatever
        // the handler rendered into the body.
        async fn h(Extension(nonce): Extension<Nonce>) -> ([(HeaderName, HeaderValue); 1], String) {
            let csp = format!("script-src 'nonce-{}'", "__RUSTANGO_NONCE__");
            (
                [(
                    HeaderName::from_static("content-security-policy"),
                    HeaderValue::from_str(&csp).unwrap(),
                )],
                format!("nonce={}", nonce.value()),
            )
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = resp
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        let body_nonce = body.strip_prefix("nonce=").unwrap();
        assert!(
            csp.contains(&format!("'nonce-{body_nonce}'")),
            "header CSP should embed the same nonce the handler saw\nCSP: {csp}\nbody: {body}"
        );
    }

    #[tokio::test]
    async fn task_local_extension_and_header_share_one_lazy_nonce() {
        // `current()` reads the task-local copy; the header must match it.
        async fn h() -> ([(&'static str, &'static str); 1], String) {
            let n = current().unwrap();
            ([("content-security-policy", CSP_NONCE_PLACEHOLDER)], n)
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = resp.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(body.len(), 22);
        assert_eq!(csp, format!("'nonce-{body}'"));
    }

    #[tokio::test]
    async fn an_unread_nonce_is_never_drawn() {
        let seen = Arc::new(std::sync::Mutex::new(None::<Nonce>));
        let keep = seen.clone();
        let app = Router::new()
            .route(
                "/",
                get(move |Extension(n): Extension<Nonce>| {
                    *keep.lock().unwrap() = Some(n);
                    async { "ok" }
                }),
            )
            .csp_nonce(CspNonceLayer::default());
        app.oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let n = seen.lock().unwrap().take().unwrap();
        assert!(n.inner.value.get().is_none(), "no CSP placeholder, no read");
        assert_eq!(n.value().len(), 22);
    }

    #[tokio::test]
    async fn nested_layers_share_one_nonce() {
        async fn h(Extension(n): Extension<Nonce>) -> ([(&'static str, &'static str); 1], String) {
            (
                [("content-security-policy", CSP_NONCE_PLACEHOLDER)],
                n.value().to_owned(),
            )
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default())
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = resp.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(csp, format!("'nonce-{body}'"));
    }

    #[tokio::test]
    async fn a_tiny_byte_count_is_clamped_at_mount() {
        async fn h(Extension(n): Extension<Nonce>) -> String {
            n.value().to_owned()
        }
        for bytes in [0, 3] {
            let mut layer = CspNonceLayer::default();
            layer.bytes = bytes;
            let app = Router::new().route("/", get(h)).csp_nonce(layer);
            let resp = app
                .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            // 8 bytes -> 11 base64url chars.
            assert_eq!(body.len(), 11, "bytes = {bytes}");
        }
    }

    /// A browser enforces every policy line, so each one gets the nonce.
    #[tokio::test]
    async fn every_policy_line_gets_the_nonce() {
        use axum::http::header::CONTENT_SECURITY_POLICY as CSP;
        async fn h(Extension(nonce): Extension<Nonce>) -> impl axum::response::IntoResponse {
            let line = |d: &str| (CSP, format!("{d} {CSP_NONCE_PLACEHOLDER}"));
            let lines = [
                line("script-src"),
                (CSP, "img-src *".into()),
                line("style-src"),
            ];
            (
                axum::response::AppendHeaders(lines),
                nonce.value().to_owned(),
            )
        }
        let app = Router::new()
            .route("/", get(h))
            .csp_nonce(CspNonceLayer::default());
        let req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let lines: Vec<String> = resp
            .headers()
            .get_all(CSP)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let nonce = std::str::from_utf8(&body).unwrap();
        assert_eq!(
            lines,
            [
                format!("script-src 'nonce-{nonce}'"),
                "img-src *".to_owned(),
                format!("style-src 'nonce-{nonce}'"),
            ]
        );
    }
}
