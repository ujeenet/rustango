//! Browser auto-reload — refreshes the page when the server restarts.
//!
//! Use it with `cargo watch -x run` or `bacon run`. The watcher rebuilds
//! and restarts the server; this middleware adds a `<script>` to HTML
//! responses that polls a version endpoint. After a restart the version
//! differs and the browser reloads.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::livereload::{LiveReloadLayer, LiveReloadRouterExt, livereload_router};
//!
//! let app = Router::new()
//!     .route("/", get(index))
//!     .merge(livereload_router())            // serves /__livereload__/check
//!     .livereload(LiveReloadLayer::dev());   // injects <script> into HTML
//! ```
//!
//! In another terminal:
//!
//! ```bash
//! cargo install bacon
//! bacon run                                  # rebuilds + restarts on save
//! ```
//!
//! Open `http://localhost:8080`. Save a source file and the browser
//! reloads once the rebuilt server is back up.
//!
//! ## How it works
//!
//! 1. The layer picks a random session ID at startup.
//! 2. Each HTML response gets a `<script>` before `</body>`, carrying the
//!    request's CSP nonce when `.csp_nonce(...)` is layered outside it.
//! 3. The script polls `/__livereload__/check` every `poll_ms`.
//! 4. The endpoint returns the session ID. A different ID means the
//!    server restarted, so the script calls `location.reload()`.
//!
//! ## Never enable this in production
//!
//! It injects script into every HTML page and adds a poll request per
//! second from every open tab. Gate the mount on
//! `RUSTANGO_ENV != "prod"`:
//!
//! ```ignore
//! let app = Router::new().route(...);
//! let app = if std::env::var("RUSTANGO_ENV").as_deref() != Ok("prod") {
//!     app.merge(livereload_router()).livereload(LiveReloadLayer::dev())
//! } else {
//!     app
//! };
//! ```

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::header::{HeaderValue, CONTENT_TYPE};
use axum::http::Response;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;

const ENDPOINT: &str = "/__livereload__/check";
const SESSION_HEADER: &str = "X-LiveReload-Session";

/// Layer configuration.
#[derive(Clone)]
pub struct LiveReloadLayer {
    session: String,
    poll_ms: u32,
    inject_into_html: bool,
}

impl LiveReloadLayer {
    /// Dev defaults: 1-second poll, HTML injection on, new session ID.
    #[must_use]
    pub fn dev() -> Self {
        Self {
            session: random_session(),
            poll_ms: 1000,
            inject_into_html: true,
        }
    }

    /// New layer with a custom poll interval (ms).
    #[must_use]
    pub fn with_poll_ms(mut self, ms: u32) -> Self {
        self.poll_ms = ms.max(100); // floor at 100ms
        self
    }

    /// Turn off HTML injection. The version endpoint still works; use
    /// this when your templates include the script themselves.
    #[must_use]
    pub fn without_injection(mut self) -> Self {
        self.inject_into_html = false;
        self
    }

    /// This layer's session ID, used by the version endpoint.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }
}

impl Default for LiveReloadLayer {
    fn default() -> Self {
        Self::dev()
    }
}

/// Extension trait — `.livereload(layer)` on Router.
pub trait LiveReloadRouterExt {
    #[must_use]
    fn livereload(self, layer: LiveReloadLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> LiveReloadRouterExt for Router<S> {
    fn livereload(self, layer: LiveReloadLayer) -> Self {
        let cfg = Arc::new(layer);
        let cfg_for_middleware = cfg.clone();
        self.layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let cfg = cfg_for_middleware.clone();
                async move { handle(cfg, req, next).await }
            },
        ))
    }
}

#[derive(Clone, Default)]
struct EndpointSession {
    session: String,
}

/// Build the version endpoint router. Mount alongside your app routes.
#[must_use]
pub fn livereload_router() -> Router {
    livereload_router_with(LiveReloadLayer::dev())
}

/// Build the version endpoint router with an explicit layer (so the session
/// matches the injected script).
#[must_use]
pub fn livereload_router_with(layer: LiveReloadLayer) -> Router {
    let session = layer.session.clone();
    Router::new()
        .route(ENDPOINT, get(check))
        .layer(axum::Extension(EndpointSession { session }))
}

async fn check(axum::Extension(es): axum::Extension<EndpointSession>) -> impl IntoResponse {
    (
        [(
            SESSION_HEADER,
            HeaderValue::from_str(&es.session).unwrap_or(HeaderValue::from_static("?")),
        )],
        es.session.clone(),
    )
}

async fn handle(cfg: Arc<LiveReloadLayer>, req: Request<Body>, next: Next) -> Response<Body> {
    let response = next.run(req).await;

    if !cfg.inject_into_html {
        return response;
    }

    // Only inject into successful HTML responses
    if !response.status().is_success() {
        return response;
    }
    let is_html = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map_or(false, |ct| ct.starts_with("text/html"));
    if !is_html {
        return response;
    }

    let (parts, body) = response.into_parts();
    let bytes = match to_bytes(body, 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return Response::from_parts(parts, Body::empty()),
    };

    let html = String::from_utf8_lossy(&bytes);
    // Inside `.csp_nonce(...)`, so a strict CSP runs the script.
    let nonce = crate::middleware::csp_nonce::nonce_attr();
    let injected = inject_script(&html, &cfg.session, cfg.poll_ms, &nonce);
    let mut response = Response::from_parts(parts, Body::from(injected));
    // The body grew, so the old Content-Length is wrong: drop it.
    response
        .headers_mut()
        .remove(axum::http::header::CONTENT_LENGTH);
    response
}

/// `nonce` is a ready ` nonce="…"` attribute, or empty.
fn inject_script(html: &str, session: &str, poll_ms: u32, nonce: &str) -> String {
    let script = format!(
        r#"<script{nonce}>(function(){{var s="{session}";function p(){{fetch("{ENDPOINT}").then(r=>r.text()).then(v=>{{if(v.trim()&&v.trim()!==s)location.reload();}}).catch(()=>{{}});}}setInterval(p,{poll_ms});}})();</script>"#,
    );
    if let Some(idx) = html.rfind("</body>") {
        let mut out = String::with_capacity(html.len() + script.len());
        out.push_str(&html[..idx]);
        out.push_str(&script);
        out.push_str(&html[idx..]);
        out
    } else {
        // No </body>: append at the end.
        format!("{html}{script}")
    }
}

fn random_session() -> String {
    crate::crypto::random::token_b64url(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_session_unique() {
        let a = random_session();
        let b = random_session();
        assert_ne!(a, b);
        assert_eq!(a.len(), 11); // 8 bytes base64-no-pad
    }

    #[test]
    fn dev_preset_uses_1s_poll() {
        let l = LiveReloadLayer::dev();
        assert_eq!(l.poll_ms, 1000);
        assert!(l.inject_into_html);
    }

    #[test]
    fn poll_ms_floor_at_100() {
        let l = LiveReloadLayer::dev().with_poll_ms(0);
        assert_eq!(l.poll_ms, 100);
        let l = LiveReloadLayer::dev().with_poll_ms(50);
        assert_eq!(l.poll_ms, 100);
    }

    #[test]
    fn without_injection_disables_script() {
        let l = LiveReloadLayer::dev().without_injection();
        assert!(!l.inject_into_html);
    }

    #[test]
    fn inject_script_inserts_before_body_close() {
        let html = "<html><body>Hello</body></html>";
        let session = crate::testkit::secrets::password("session");
        let out = inject_script(html, &session, 1000, "");
        assert!(out.contains("<script>"));
        let body_close = out.find("</body>").unwrap();
        let script_pos = out.find("<script>").unwrap();
        assert!(script_pos < body_close, "script must come before </body>");
        assert!(out.contains(&format!("\"{session}\"")));
        assert!(out.contains("1000"));
    }

    #[test]
    fn inject_script_appends_when_no_body_tag() {
        let html = "<p>fragment</p>";
        let out = inject_script(html, &crate::testkit::secrets::password("session"), 500, "");
        assert!(out.starts_with("<p>fragment</p>"));
        assert!(out.contains("<script>"));
    }

    #[test]
    fn inject_script_uses_endpoint_constant() {
        let out = inject_script(
            "<body></body>",
            &crate::testkit::secrets::password("session"),
            100,
            "",
        );
        assert!(out.contains(ENDPOINT));
    }

    #[test]
    fn session_method_returns_value() {
        let l = LiveReloadLayer::dev();
        assert!(!l.session().is_empty());
    }

    /// Under a strict CSP the injected script needs the request's nonce.
    #[tokio::test]
    async fn injected_script_carries_the_csp_nonce() {
        use crate::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt};
        use tower::ServiceExt;
        let app = Router::new()
            .route("/", get(|| async { axum::response::Html("<body></body>") }))
            .livereload(LiveReloadLayer::dev())
            .csp_nonce(CspNonceLayer::default());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("<script nonce=\""), "{body}");
    }
}
