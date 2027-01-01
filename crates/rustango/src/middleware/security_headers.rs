//! Security headers middleware — HSTS, X-Frame-Options, X-Content-Type-Options,
//! Referrer-Policy, Cross-Origin-Opener-Policy, and a Content-Security-Policy builder.
//!
//! Nothing is added for you: you **must mount the layer yourself**.
//! The presets cover the common cases.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt};
//!
//! let app = Router::new()
//!     .route("/api/posts", get(list_posts))
//!     .security_headers(SecurityHeadersLayer::strict());
//! ```
//!
//! ## Presets
//!
//! - [`SecurityHeadersLayer::strict`]: for production.
//! - [`SecurityHeadersLayer::relaxed`]: allows same-origin framing.
//! - [`SecurityHeadersLayer::dev`]: `nosniff` only. HSTS is left out
//!   so you do not pin your dev machine to HTTPS.
//!
//! ## Custom CSP
//!
//! ```ignore
//! let csp = CspBuilder::new()
//!     .default_src(&["'self'"])
//!     .script_src(&["'self'", "https://cdn.example.com"])
//!     .style_src(&["'self'", "'unsafe-inline'"])
//!     .img_src(&["'self'", "data:", "https:"])
//!     .build();
//!
//! let layer = SecurityHeadersLayer::strict().csp(csp);
//! ```
//!
//! [`SecurityHeadersLayer::strict`]: crate::middleware::security_headers::SecurityHeadersLayer::strict
//! [`SecurityHeadersLayer::relaxed`]: crate::middleware::security_headers::SecurityHeadersLayer::relaxed
//! [`SecurityHeadersLayer::dev`]: crate::middleware::security_headers::SecurityHeadersLayer::dev

use super::access_log::RedactPaths;
use super::after::After;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::HeaderValue;
use axum::http::{Extensions, HeaderName, Request, Response, StatusCode};
use axum::Router;

/// Configuration for the security headers middleware.
///
/// A header the handler already set is kept, not overwritten.
#[derive(Clone)]
#[non_exhaustive]
pub struct SecurityHeadersLayer {
    pub hsts: Option<String>,
    pub xfo: Option<&'static str>,
    pub nosniff: bool,
    pub referrer_policy: Option<&'static str>,
    pub coop: Option<&'static str>,
    pub permissions_policy: Option<String>,
    pub csp: Option<String>,
    pub csp_report_only: bool,
    /// Custom additional headers — applied last.
    pub custom: BTreeMap<String, String>,
}

with_setters!(SecurityHeadersLayer {
    with_hsts => hsts: Option<String>,
    with_xfo => xfo: Option<&'static str>,
    with_nosniff => nosniff: bool,
    with_referrer_policy => referrer_policy: Option<&'static str>,
    with_coop => coop: Option<&'static str>,
    with_permissions_policy => permissions_policy: Option<String>,
    with_csp => csp: Option<String>,
    with_csp_report_only => csp_report_only: bool,
    with_custom => custom: BTreeMap<String, String>,
});

impl Default for SecurityHeadersLayer {
    fn default() -> Self {
        Self::strict()
    }
}

impl SecurityHeadersLayer {
    /// Empty config — no headers set. Build up with the chainable setters.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            hsts: None,
            xfo: None,
            nosniff: false,
            referrer_policy: None,
            coop: None,
            permissions_policy: None,
            csp: None,
            csp_report_only: false,
            custom: BTreeMap::new(),
        }
    }

    /// Production preset.
    ///
    /// - HSTS: `max-age=31536000; includeSubDomains; preload`
    /// - X-Frame-Options: `DENY`
    /// - X-Content-Type-Options: `nosniff`
    /// - Referrer-Policy: `same-origin` (not `no-referrer`: that makes browsers send `Origin: null`)
    /// - Cross-Origin-Opener-Policy: `same-origin`
    /// - Permissions-Policy: `camera=(), microphone=(), geolocation=()`
    #[must_use]
    pub fn strict() -> Self {
        Self {
            hsts: Some("max-age=31536000; includeSubDomains; preload".into()),
            xfo: Some("DENY"),
            nosniff: true,
            referrer_policy: Some("same-origin"),
            coop: Some("same-origin"),
            permissions_policy: Some("camera=(), microphone=(), geolocation=()".into()),
            csp: None,
            csp_report_only: false,
            custom: BTreeMap::new(),
        }
    }

    /// Preset that allows same-origin framing.
    ///
    /// - HSTS: 1 year (no preload, no subdomains)
    /// - X-Frame-Options: `SAMEORIGIN`
    /// - X-Content-Type-Options: `nosniff`
    /// - Referrer-Policy: `strict-origin-when-cross-origin`
    #[must_use]
    pub fn relaxed() -> Self {
        Self {
            hsts: Some("max-age=31536000".into()),
            xfo: Some("SAMEORIGIN"),
            nosniff: true,
            referrer_policy: Some("strict-origin-when-cross-origin"),
            coop: None,
            permissions_policy: None,
            csp: None,
            csp_report_only: false,
            custom: BTreeMap::new(),
        }
    }

    /// Development preset: `nosniff` only. HSTS is left out on
    /// purpose, so you do not pin your dev machine to HTTPS.
    #[must_use]
    pub fn dev() -> Self {
        Self {
            hsts: None,
            xfo: None,
            nosniff: true,
            referrer_policy: None,
            coop: None,
            permissions_policy: None,
            csp: None,
            csp_report_only: false,
            custom: BTreeMap::new(),
        }
    }

    /// Override the HSTS header value (or set to None to remove).
    #[must_use]
    pub fn hsts(mut self, value: impl Into<String>) -> Self {
        self.hsts = Some(value.into());
        self
    }

    /// Set X-Frame-Options (`DENY`, `SAMEORIGIN`, or remove with `None`).
    #[must_use]
    pub fn xfo(mut self, value: &'static str) -> Self {
        self.xfo = Some(value);
        self
    }

    /// Attach a Content-Security-Policy. Build via [`CspBuilder`].
    #[must_use]
    pub fn csp(mut self, csp: String) -> Self {
        self.csp = Some(csp);
        self
    }

    /// Send CSP as `Content-Security-Policy-Report-Only` instead of enforcing.
    /// Use during rollout to monitor without breaking the page.
    #[must_use]
    pub fn csp_report_only(mut self, yes: bool) -> Self {
        self.csp_report_only = yes;
        self
    }

    /// Set the CSP `report-uri`. The browser POSTs violation reports
    /// there. Use [`csp_report_router`] to receive them.
    ///
    /// `report-uri` is deprecated in favour of `report-to`, which also
    /// needs a `Report-To` header naming an endpoint group.
    #[must_use]
    pub fn csp_report_uri(mut self, uri: &str) -> Self {
        if let Some(existing) = self.csp.as_mut() {
            existing.push_str(&format!("; report-uri {uri}"));
        } else {
            self.csp = Some(format!("default-src 'self'; report-uri {uri}"));
        }
        self
    }

    /// Add an arbitrary custom header. Overrides the preset's value
    /// for the same name.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.custom.insert(name.into(), value.into());
        self
    }

    /// Build the layer from a preset name:
    ///
    /// | name              | preset            |
    /// |-------------------|-------------------|
    /// | `"strict"`        | [`Self::strict`]  |
    /// | `"relaxed"`       | [`Self::relaxed`] |
    /// | `"dev"`           | [`Self::dev`]     |
    /// | `"none"`/`"empty"`| [`Self::empty`]   |
    ///
    /// Any other name gives [`Self::strict`]. A typo must not strip
    /// the security headers.
    #[must_use]
    pub fn from_preset(name: &str) -> Self {
        match name {
            "strict" => Self::strict(),
            "relaxed" => Self::relaxed(),
            "dev" => Self::dev(),
            "none" | "empty" => Self::empty(),
            // Unknown names get strict headers, never no headers.
            // `manage check --deploy` warns about the typo separately.
            _ => Self::strict(),
        }
    }

    /// Build the layer from a [`crate::config::SecuritySettings`]
    /// section. It starts from [`Self::from_preset`], using `strict`
    /// when `headers_preset` is unset, then applies overrides:
    ///
    /// - `csp` sets the Content-Security-Policy header as given.
    /// - `hsts_max_age_secs = 0` turns HSTS off.
    /// - A larger value sets that age and keeps the preset's other
    ///   directives; a preset with no HSTS gets a bare `max-age`.
    ///
    /// ```no_run
    /// # use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt};
    /// # fn wire(app: axum::Router) -> Result<axum::Router, Box<dyn std::error::Error>> {
    /// let cfg = rustango::config::Settings::load_from_env()?;
    /// let layer = SecurityHeadersLayer::from_settings(&cfg.security);
    /// let app = app.security_headers(layer);
    /// # Ok(app) }
    /// ```
    #[cfg(feature = "config")]
    #[must_use]
    pub fn from_settings(s: &crate::config::SecuritySettings) -> Self {
        let mut layer = match s.headers_preset.as_deref() {
            Some(name) => Self::from_preset(name),
            None => Self::strict(),
        };
        if let Some(csp) = s.csp.as_ref() {
            layer.csp = Some(csp.clone());
        }
        if let Some(secs) = s.hsts_max_age_secs {
            layer.hsts = (secs != 0).then(|| with_max_age(layer.hsts.as_deref(), secs));
        }
        layer
    }
}

/// `preset`'s HSTS value with its `max-age` set to `secs`; its other
/// directives (`includeSubDomains`, `preload`) stay as they were.
#[cfg(feature = "config")]
fn with_max_age(preset: Option<&str>, secs: u64) -> String {
    std::iter::once(format!("max-age={secs}"))
        .chain(
            preset
                .unwrap_or_default()
                .split(';')
                .map(str::trim)
                .filter(|d| !d.is_empty() && !d.to_ascii_lowercase().starts_with("max-age"))
                .map(str::to_owned),
        )
        .collect::<Vec<_>>()
        .join("; ")
}

/// Extension trait — `.security_headers(layer)` on Router.
pub trait SecurityHeadersRouterExt {
    #[must_use]
    fn security_headers(self, layer: SecurityHeadersLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> SecurityHeadersRouterExt for Router<S> {
    fn security_headers(self, layer: SecurityHeadersLayer) -> Self {
        self.layer(OwnHeaders::from(layer))
    }
}

type HeaderList = Arc<Vec<(HeaderName, HeaderValue)>>;

/// The tower layer behind [`SecurityHeadersRouterExt::security_headers`].
#[derive(Clone)]
pub(crate) struct OwnHeaders(HeaderList);

impl From<SecurityHeadersLayer> for OwnHeaders {
    fn from(layer: SecurityHeadersLayer) -> Self {
        Self(Arc::new(own_headers(&layer)))
    }
}

impl<S> tower::Layer<S> for OwnHeaders {
    type Service = OwnHeadersService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        OwnHeadersService {
            inner,
            own: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct OwnHeadersService<S> {
    inner: S,
    own: HeaderList,
}

impl<S> tower::Service<Request<Body>> for OwnHeadersService<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = After<S::Future, HeaderList, Response<Body>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        After::new(self.inner.call(req), self.own.clone(), add_missing)
    }
}

/// The layer's own headers, parsed once at mount. A `.header()`
/// overrides the preset; invalid names or values are skipped.
fn own_headers(cfg: &SecurityHeadersLayer) -> Vec<(HeaderName, HeaderValue)> {
    use axum::http::header;
    let mut own = axum::http::HeaderMap::new();
    let mut set = |name: HeaderName, value: &str| {
        if let Ok(v) = HeaderValue::from_str(value) {
            own.insert(name, v);
        }
    };

    if let Some(v) = &cfg.hsts {
        set(header::STRICT_TRANSPORT_SECURITY, v);
    }
    if let Some(v) = cfg.xfo {
        set(header::X_FRAME_OPTIONS, v);
    }
    if cfg.nosniff {
        set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    }
    if let Some(v) = cfg.referrer_policy {
        set(header::REFERRER_POLICY, v);
    }
    if let Some(v) = cfg.coop {
        set(HeaderName::from_static("cross-origin-opener-policy"), v);
    }
    if let Some(v) = &cfg.permissions_policy {
        set(HeaderName::from_static("permissions-policy"), v);
    }
    if let Some(v) = &cfg.csp {
        let name = if cfg.csp_report_only {
            header::CONTENT_SECURITY_POLICY_REPORT_ONLY
        } else {
            header::CONTENT_SECURITY_POLICY
        };
        set(name, v);
    }
    for (k, v) in &cfg.custom {
        if let Ok(n) = HeaderName::try_from(k.as_str()) {
            set(n, v);
        }
    }
    own.into_iter()
        .filter_map(|(name, value)| Some((name?, value)))
        .collect()
}

/// Add only what the handler did not set.
#[allow(clippy::needless_pass_by_value)] // the `After` step owns its state
fn add_missing(own: HeaderList, response: &mut Response<Body>) {
    let headers = response.headers_mut();
    // One table growth up front instead of one per doubling.
    headers.reserve(own.len());
    for (name, value) in own.iter() {
        headers.entry(name).or_insert_with(|| value.clone());
    }
}

// ------------------------------------------------------------------ CSP report endpoint

/// Build a router with a CSP-violation report endpoint at `path`,
/// usually `/__csp-report`. The browser POSTs a JSON report there
/// when a directive is violated, and the handler logs it with
/// `tracing::warn!`.
///
/// ## Quick start
///
/// ```ignore
/// use rustango::middleware::security_headers::{csp_report_router, SecurityHeadersLayer, CspBuilder};
///
/// let app = Router::new()
///     .route("/", get(home))
///     .merge(csp_report_router("/__csp-report"))
///     .security_headers(
///         SecurityHeadersLayer::strict()
///             .csp(CspBuilder::strict_starter().build())
///             .csp_report_uri("/__csp-report"),
///     );
/// ```
///
/// Reports look like:
/// ```json
/// {"csp-report": {
///   "document-uri": "https://app.example.com/page",
///   "violated-directive": "script-src 'self'",
///   "blocked-uri": "inline",
///   ...
/// }}
/// ```
///
/// It takes `application/csp-report` (`report-uri`), the Reporting API's
/// `application/reports+json` and plain JSON, up to 64 KiB. The CSRF layer
/// lets the two report types through without a token only at a path in
/// [`crate::forms::csrf::CsrfConfig::report_paths`] (default `/__csp-report`).
pub fn csp_report_router(path: &str) -> Router {
    use axum::routing::post;
    let path = path.to_owned();
    Router::new().route(
        &path,
        post(handle_csp_report).layer(axum::extract::DefaultBodyLimit::max(CSP_REPORT_MAX_BYTES)),
    )
}

/// Largest CSP report body accepted.
const CSP_REPORT_MAX_BYTES: usize = 64 * 1024;

async fn handle_csp_report(extensions: Extensions, body: axum::body::Bytes) -> StatusCode {
    let hidden = RedactPaths::shared(&extensions).unwrap_or_default();
    let Ok(value) = crate::text::json::parse_max::<Value>(&body, CSP_REPORT_MAX_BYTES) else {
        return StatusCode::BAD_REQUEST;
    };
    match value {
        // Reporting API: `[{"type": "csp-violation", "body": {...}}, ...]`.
        Value::Array(reports) => {
            let mut violations = reports.iter().filter(|r| r["type"] == "csp-violation");
            for r in violations.by_ref().take(CSP_REPORTS_LOGGED) {
                let b = &r["body"];
                log_csp_violation(
                    &hidden,
                    str_at(b, "documentURL"),
                    str_at(b, "effectiveDirective"),
                    str_at(b, "blockedURL"),
                );
            }
            let skipped = violations.count();
            if skipped > 0 {
                tracing::warn!(target: "rustango::security_headers", skipped, "CSP violation reports not logged");
            }
        }
        // `report-uri`: `{"csp-report": {...}}`.
        v => {
            let report = v.get("csp-report").unwrap_or(&v);
            log_csp_violation(
                &hidden,
                str_at(report, "document-uri"),
                str_at(report, "violated-directive"),
                str_at(report, "blocked-uri"),
            );
        }
    }
    StatusCode::NO_CONTENT
}

fn str_at<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(|v| v.as_str()).unwrap_or("?")
}

/// Violations logged per request; one body of tiny reports was thousands of lines.
const CSP_REPORTS_LOGGED: usize = 10;

// `?` escapes the newlines a forged report may carry.
fn log_csp_violation(hidden: &RedactPaths, document_uri: &str, violated: &str, blocked: &str) {
    // Query and fragment can carry tokens (`?token=`, `?code=`): log the path
    // only, without the segments `[audit] redact_paths` hides.
    let shown = |u: &str| hidden.apply_url(u.split(['?', '#']).next().unwrap_or_default());
    tracing::warn!(
        target: "rustango::security_headers", document_uri = ?shown(document_uri),
        violated_directive = ?violated,
        blocked_uri = ?shown(blocked),
        "CSP violation report",
    );
}

// ------------------------------------------------------------------ CspBuilder

/// Builder for a Content-Security-Policy header value.
///
/// ```
/// use rustango::middleware::security_headers::CspBuilder;
/// let csp = CspBuilder::new()
///     .default_src(&["'self'"])
///     .script_src(&["'self'", "https://cdn.example.com"])
///     .img_src(&["'self'", "data:"])
///     .build();
/// assert!(csp.contains("default-src 'self'"));
/// assert!(csp.contains("script-src 'self' https://cdn.example.com"));
/// ```
#[derive(Debug, Clone, Default)]
pub struct CspBuilder {
    directives: BTreeMap<String, Vec<String>>,
}

impl CspBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&mut self, name: &str, sources: &[&str]) {
        self.directives.insert(
            name.to_owned(),
            sources.iter().map(|s| (*s).to_owned()).collect(),
        );
    }

    #[must_use]
    pub fn default_src(mut self, sources: &[&str]) -> Self {
        self.set("default-src", sources);
        self
    }

    #[must_use]
    pub fn script_src(mut self, sources: &[&str]) -> Self {
        self.set("script-src", sources);
        self
    }

    #[must_use]
    pub fn style_src(mut self, sources: &[&str]) -> Self {
        self.set("style-src", sources);
        self
    }

    #[must_use]
    pub fn img_src(mut self, sources: &[&str]) -> Self {
        self.set("img-src", sources);
        self
    }

    #[must_use]
    pub fn font_src(mut self, sources: &[&str]) -> Self {
        self.set("font-src", sources);
        self
    }

    #[must_use]
    pub fn connect_src(mut self, sources: &[&str]) -> Self {
        self.set("connect-src", sources);
        self
    }

    #[must_use]
    pub fn frame_src(mut self, sources: &[&str]) -> Self {
        self.set("frame-src", sources);
        self
    }

    #[must_use]
    pub fn frame_ancestors(mut self, sources: &[&str]) -> Self {
        self.set("frame-ancestors", sources);
        self
    }

    #[must_use]
    pub fn object_src(mut self, sources: &[&str]) -> Self {
        self.set("object-src", sources);
        self
    }

    /// Add any other directive that has no named method here.
    #[must_use]
    pub fn directive(mut self, name: impl Into<String>, sources: &[&str]) -> Self {
        let name = name.into();
        self.directives
            .insert(name, sources.iter().map(|s| (*s).to_owned()).collect());
        self
    }

    /// Strict starter preset: `default-src 'self'; object-src 'none'; base-uri 'self'`.
    #[must_use]
    pub fn strict_starter() -> Self {
        Self::new()
            .default_src(&["'self'"])
            .object_src(&["'none'"])
            .directive("base-uri", &["'self'"])
    }

    /// Strict preset for a same-origin WebAssembly app: WASM may compile
    /// (`'wasm-unsafe-eval'`) but no JS `eval`, no inline script or style,
    /// and DOM script sinks need Trusted Types.
    ///
    /// ```text
    /// default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self';
    /// style-src 'self'; img-src 'self' blob:; media-src 'self' blob:;
    /// connect-src 'self'; object-src 'none'; base-uri 'none';
    /// form-action 'self'; frame-ancestors 'none'; require-trusted-types-for 'script'
    /// ```
    ///
    /// Widen it with [`Self::add_source`], [`Self::blob_workers`] and
    /// [`Self::script_hash`] (for an inline import map, the map text the
    /// page embeds):
    ///
    /// ```
    /// use rustango::middleware::security_headers::CspBuilder;
    /// let import_map = r#"{"imports":{}}"#;
    /// let csp = CspBuilder::strict_wasm_app()
    ///     .add_source("connect-src", "https://bucket.example.com")
    ///     .blob_workers("app-boot")
    ///     .script_hash(import_map)
    ///     .build();
    /// assert!(csp.contains("worker-src 'self' blob:"));
    /// assert!(csp.contains("trusted-types app-boot"));
    /// assert!(csp.contains("script-src 'self' 'wasm-unsafe-eval' 'sha256-"));
    /// ```
    #[must_use]
    pub fn strict_wasm_app() -> Self {
        Self::new()
            .default_src(&["'none'"])
            .script_src(&["'self'", "'wasm-unsafe-eval'"])
            .directive("worker-src", &["'self'"])
            .style_src(&["'self'"])
            .img_src(&["'self'", "blob:"])
            .directive("media-src", &["'self'", "blob:"])
            .connect_src(&["'self'"])
            .object_src(&["'none'"])
            .directive("base-uri", &["'none'"])
            .directive("form-action", &["'self'"])
            .frame_ancestors(&["'none'"])
            .directive("require-trusted-types-for", &["'script'"])
    }

    /// Append one source to `directive`, keeping the ones already set.
    #[must_use]
    pub fn add_source(mut self, directive: &str, source: &str) -> Self {
        let sources = self.directives.entry(directive.to_owned()).or_default();
        if !sources.iter().any(|s| s == source) {
            sources.push(source.to_owned());
        }
        self
    }

    /// Let workers start from `blob:` URLs, which only `policy` (a Trusted
    /// Types policy name) may mint. Fetch the worker script with SRI and
    /// have the policy admit only that blob, so no other code can start one.
    #[must_use]
    pub fn blob_workers(self, policy: &str) -> Self {
        self.add_source("worker-src", "blob:")
            .add_source("trusted-types", policy)
            .add_source("require-trusted-types-for", "'script'")
    }

    /// Admit one inline script by its hash. Pass the text your code puts
    /// between the tags (an import map, say), never text read back from
    /// the HTML, where injected markup could choose it; see [`csp_hash`].
    #[must_use]
    pub fn script_hash(self, inline_script: &str) -> Self {
        self.add_source("script-src", &csp_hash(inline_script.as_bytes()))
    }

    /// Render the policy as a string ready to drop into the CSP header.
    #[must_use]
    pub fn build(&self) -> String {
        self.directives
            .iter()
            .map(|(k, v)| format!("{k} {}", v.join(" ")))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// A CSP hash source for `content`: `'sha256-<base64>'`, quotes included.
#[must_use]
pub fn csp_hash(content: &[u8]) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(content);
    format!(
        "'sha256-{}'",
        base64::engine::general_purpose::STANDARD.encode(digest)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "config")]
    use crate::config::SecuritySettings;
    use axum::routing::get;

    #[test]
    fn strict_preset_has_all_canonical_headers() {
        let l = SecurityHeadersLayer::strict();
        assert!(l.hsts.is_some());
        assert_eq!(l.xfo, Some("DENY"));
        assert!(l.nosniff);
        assert_eq!(l.referrer_policy, Some("same-origin"));
        assert_eq!(l.coop, Some("same-origin"));
        assert!(l.permissions_policy.is_some());
    }

    /// A header the handler set is kept: the impersonation
    /// handoff's `no-referrer` must survive the outer layer.
    #[tokio::test]
    async fn a_header_the_handler_set_wins() {
        use tower::ServiceExt as _;
        let app = Router::new()
            .route(
                "/",
                get(|| async { ([("referrer-policy", "no-referrer")], "ok") }),
            )
            .security_headers(SecurityHeadersLayer::strict());
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers()["referrer-policy"], "no-referrer");
        assert_eq!(resp.headers()["x-frame-options"], "DENY");
    }

    /// `.header()` still overrides the preset for the same name.
    #[tokio::test]
    async fn a_custom_header_overrides_the_preset() {
        use tower::ServiceExt as _;
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .security_headers(
                SecurityHeadersLayer::strict().header("x-frame-options", "SAMEORIGIN"),
            );
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers()["x-frame-options"], "SAMEORIGIN");
    }

    /// Under `no-referrer` browsers send `Origin: null` on every POST,
    /// and the CSRF Origin check refuses it, so no form works.
    #[test]
    fn no_preset_makes_browsers_send_a_null_origin() {
        for l in [
            SecurityHeadersLayer::strict(),
            SecurityHeadersLayer::relaxed(),
            SecurityHeadersLayer::dev(),
        ] {
            assert_ne!(l.referrer_policy, Some("no-referrer"));
        }
    }

    #[test]
    fn relaxed_preset_allows_same_origin_framing() {
        let l = SecurityHeadersLayer::relaxed();
        assert_eq!(l.xfo, Some("SAMEORIGIN"));
        assert!(l.hsts.is_some());
        assert!(l.coop.is_none());
    }

    #[test]
    fn dev_preset_only_nosniff() {
        let l = SecurityHeadersLayer::dev();
        assert!(
            l.hsts.is_none(),
            "dev must NOT set HSTS — would lock localhost to https"
        );
        assert!(l.xfo.is_none());
        assert!(l.nosniff);
    }

    #[test]
    fn empty_preset_sets_nothing() {
        let l = SecurityHeadersLayer::empty();
        assert!(l.hsts.is_none());
        assert!(!l.nosniff);
        assert!(l.csp.is_none());
    }

    #[test]
    fn custom_header_chained_in() {
        let l = SecurityHeadersLayer::strict().header("x-custom", "value");
        assert_eq!(l.custom.get("x-custom").map(String::as_str), Some("value"));
    }

    #[test]
    fn csp_builder_basic() {
        let csp = CspBuilder::new().default_src(&["'self'"]).build();
        assert_eq!(csp, "default-src 'self'");
    }

    #[test]
    fn csp_builder_multi_source() {
        let csp = CspBuilder::new()
            .script_src(&["'self'", "https://cdn.example.com"])
            .build();
        assert_eq!(csp, "script-src 'self' https://cdn.example.com");
    }

    #[test]
    fn csp_builder_multiple_directives_joined_by_semicolon() {
        let csp = CspBuilder::new()
            .default_src(&["'self'"])
            .img_src(&["'self'", "data:"])
            .build();
        // BTreeMap orders alphabetically: default-src then img-src
        assert_eq!(csp, "default-src 'self'; img-src 'self' data:");
    }

    #[test]
    fn csp_builder_strict_starter_preset() {
        let csp = CspBuilder::strict_starter().build();
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("object-src 'none'"));
        assert!(csp.contains("base-uri 'self'"));
    }

    #[test]
    fn csp_builder_directive_helper() {
        let csp = CspBuilder::new()
            .directive("upgrade-insecure-requests", &[])
            .build();
        assert!(csp.contains("upgrade-insecure-requests"));
    }

    #[test]
    fn csp_attached_to_layer() {
        let csp = CspBuilder::new().default_src(&["'self'"]).build();
        let l = SecurityHeadersLayer::strict().csp(csp.clone());
        assert_eq!(l.csp.as_deref(), Some(csp.as_str()));
    }

    #[test]
    fn report_only_flag_toggles() {
        let l = SecurityHeadersLayer::strict()
            .csp("default-src 'self'".into())
            .csp_report_only(true);
        assert!(l.csp_report_only);
    }

    #[test]
    fn csp_report_uri_appends_to_existing_csp() {
        let l = SecurityHeadersLayer::strict()
            .csp("default-src 'self'".into())
            .csp_report_uri("/__csp-report");
        let csp = l.csp.unwrap();
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("report-uri /__csp-report"));
    }

    #[test]
    fn csp_report_uri_creates_default_csp_if_missing() {
        let l = SecurityHeadersLayer::strict().csp_report_uri("/__csp-report");
        let csp = l.csp.unwrap();
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("report-uri"));
    }

    // ---- from_preset + from_settings ----

    #[test]
    fn from_preset_maps_known_names() {
        assert_eq!(
            SecurityHeadersLayer::from_preset("strict").hsts.as_deref(),
            SecurityHeadersLayer::strict().hsts.as_deref(),
        );
        assert!(SecurityHeadersLayer::from_preset("dev").hsts.is_none());
        assert!(SecurityHeadersLayer::from_preset("none").hsts.is_none());
        assert!(!SecurityHeadersLayer::from_preset("none").nosniff);
    }

    /// An unknown preset name falls back to `strict()`. A typo in the
    /// TOML must not strip security headers in production.
    #[test]
    fn from_preset_unknown_name_fails_safe_to_strict() {
        let l = SecurityHeadersLayer::from_preset("strixt"); // typo
        assert_eq!(
            l.hsts.as_deref(),
            SecurityHeadersLayer::strict().hsts.as_deref(),
            "unknown preset should yield strict, not empty"
        );
    }

    #[cfg(feature = "config")]
    #[test]
    fn from_settings_default_picks_strict() {
        let s = SecuritySettings::default();
        let l = SecurityHeadersLayer::from_settings(&s);
        assert_eq!(
            l.hsts.as_deref(),
            SecurityHeadersLayer::strict().hsts.as_deref(),
        );
    }

    #[cfg(feature = "config")]
    #[test]
    fn from_settings_honors_preset_name() {
        let mut s = SecuritySettings::default();
        s.headers_preset = Some("dev".into());
        let l = SecurityHeadersLayer::from_settings(&s);
        assert!(l.hsts.is_none());
    }

    /// `hsts_max_age_secs = 0` turns HSTS off even if the preset set
    /// it. Useful on a staging tier with a self-signed certificate.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_zero_hsts_disables_header() {
        let mut s = SecuritySettings::default();
        s.headers_preset = Some("strict".into());
        s.hsts_max_age_secs = Some(0);
        let l = SecurityHeadersLayer::from_settings(&s);
        assert!(l.hsts.is_none(), "hsts_max_age_secs = 0 should drop HSTS");
    }

    #[cfg(feature = "config")]
    #[test]
    fn from_settings_custom_hsts_max_age() {
        let mut s = SecuritySettings::default();
        s.hsts_max_age_secs = Some(60);
        let l = SecurityHeadersLayer::from_settings(&s);
        let hsts = l.hsts.expect("hsts present");
        assert!(hsts.contains("max-age=60"), "got: {hsts}");
        assert!(
            hsts.contains("includeSubDomains"),
            "preserved subdomain inclusion"
        );
    }

    /// A max-age keeps the preset's directives: `relaxed` gains no
    /// `preload`, and a preset with no HSTS gets a bare `max-age`.
    #[cfg(feature = "config")]
    #[test]
    fn a_max_age_keeps_the_presets_directives() {
        let hsts = |preset: &str, secs| {
            let mut s = SecuritySettings::default();
            s.headers_preset = Some(preset.into());
            s.hsts_max_age_secs = Some(secs);
            SecurityHeadersLayer::from_settings(&s).hsts
        };
        let relaxed = hsts("relaxed", 60).unwrap();
        assert!(relaxed.starts_with("max-age=60"), "{relaxed}");
        assert!(!relaxed.contains("preload"), "{relaxed}");
        assert_eq!(
            hsts("strict", 60).as_deref(),
            Some("max-age=60; includeSubDomains; preload")
        );
        assert_eq!(hsts("dev", 60).as_deref(), Some("max-age=60"));
        assert_eq!(hsts("strict", 0), None);
    }

    #[cfg(feature = "config")]
    #[test]
    fn from_settings_custom_csp_overrides_preset() {
        let mut s = SecuritySettings::default();
        s.csp = Some("default-src 'self'; img-src *".into());
        let l = SecurityHeadersLayer::from_settings(&s);
        assert_eq!(l.csp.as_deref(), Some("default-src 'self'; img-src *"));
    }

    #[test]
    fn strict_wasm_app_is_the_documented_policy() {
        let csp = CspBuilder::strict_wasm_app().build();
        let mut got: Vec<&str> = csp.split("; ").collect();
        got.sort_unstable();
        let mut want = vec![
            "default-src 'none'",
            "script-src 'self' 'wasm-unsafe-eval'",
            "worker-src 'self'",
            "style-src 'self'",
            "img-src 'self' blob:",
            "media-src 'self' blob:",
            "connect-src 'self'",
            "object-src 'none'",
            "base-uri 'none'",
            "form-action 'self'",
            "frame-ancestors 'none'",
            "require-trusted-types-for 'script'",
        ];
        want.sort_unstable();
        assert_eq!(got, want);
    }

    /// `blob:` workers come only with a Trusted Types policy and enforcement.
    #[test]
    fn blob_workers_bind_blob_to_a_trusted_types_policy() {
        let csp = CspBuilder::new()
            .directive("worker-src", &["'self'"])
            .blob_workers("app-boot")
            .build();
        assert!(csp.contains("worker-src 'self' blob:"), "{csp}");
        assert!(csp.contains("trusted-types app-boot"), "{csp}");
        assert!(csp.contains("require-trusted-types-for 'script'"), "{csp}");
    }

    #[test]
    fn add_source_appends_once() {
        let csp = CspBuilder::strict_wasm_app()
            .add_source("connect-src", "https://b.example")
            .add_source("connect-src", "https://b.example")
            .build();
        assert!(
            csp.contains("connect-src 'self' https://b.example;"),
            "{csp}"
        );
    }

    #[test]
    fn script_hash_hashes_the_given_text() {
        // sha256("") is a known vector.
        assert_eq!(
            csp_hash(b""),
            "'sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU='"
        );
        let map = r#"{"imports":{"a":"/app/a.1.js"}}"#;
        let csp = CspBuilder::strict_wasm_app().script_hash(map).build();
        let want = format!(
            "script-src 'self' 'wasm-unsafe-eval' {}",
            csp_hash(map.as_bytes())
        );
        assert!(csp.contains(&want), "{csp}");
    }
}

#[cfg(all(test, feature = "csrf"))]
mod csp_report_tests {
    use crate::forms::csrf;
    #[cfg(feature = "runtime")]
    use crate::middleware::access_log::{AccessLogLayer, AccessLogRouterExt as _};
    #[cfg(feature = "runtime")]
    use crate::testkit::CaptureWriter;
    use axum::body::Body;
    #[cfg(feature = "runtime")]
    use axum::http::Extensions;
    use axum::http::Request;
    #[cfg(feature = "runtime")]
    use tokio::runtime::Builder;
    use tower::ServiceExt as _;

    /// The app as deployed: report route behind the CSRF layer.
    async fn post(content_type: &str, origin: Option<&str>, body: String) -> u16 {
        let app = super::csp_report_router("/__csp-report").layer(csrf::layer());
        let mut req = Request::post("/__csp-report")
            .header("host", "app.test")
            .header("content-type", content_type);
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let resp = app
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        resp.status().as_u16()
    }

    #[tokio::test]
    async fn browser_report_types_are_accepted_without_a_token() {
        let legacy = r#"{"csp-report":{"document-uri":"http://app.test/","violated-directive":"script-src","blocked-uri":"inline"}}"#;
        let api = r#"[{"type":"csp-violation","body":{"documentURL":"http://app.test/","effectiveDirective":"script-src","blockedURL":"inline"}}]"#;
        let origin = Some("http://app.test");
        assert_eq!(
            post("application/csp-report", origin, legacy.into()).await,
            204
        );
        assert_eq!(
            post("application/reports+json", origin, api.into()).await,
            204
        );
    }

    #[tokio::test]
    async fn report_types_still_need_a_same_origin_and_a_small_body() {
        let legacy = r#"{"csp-report":{}}"#;
        let evil = Some("http://evil.example");
        assert_eq!(
            post("application/csp-report", evil, legacy.into()).await,
            403
        );
        let big = format!(r#"{{"csp-report":{{"x":"{}"}}}}"#, "a".repeat(100 * 1024));
        assert_eq!(post("application/csp-report", None, big).await, 413);
        assert_eq!(
            post("text/plain", None, legacy.into()).await,
            403,
            "other types need the token"
        );
    }

    /// Only the report route skips the token; `Json` also reads `+json` types.
    #[tokio::test]
    async fn report_types_need_the_token_on_other_routes() {
        let api = axum::Router::new()
            .route(
                "/api/items",
                axum::routing::post(|b: String| async move { b }),
            )
            .merge(super::csp_report_router("/__csp-report"))
            .layer(csrf::layer())
            .layer(csrf::layer());
        for ct in ["application/reports+json", "application/csp-report"] {
            let req = Request::post("/api/items")
                .header("host", "app.test")
                .header("origin", "http://app.test")
                .header("content-type", ct)
                .body(Body::from("[]"))
                .unwrap();
            let resp = api.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status().as_u16(), 403, "{ct}");
        }
    }

    /// A big batch logs a bounded number of lines, each on one line.
    #[cfg(feature = "runtime")]
    #[test]
    fn a_report_batch_logs_a_bounded_number_of_lines() {
        let buf = CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let one = r#"{"type":"csp-violation","body":{"documentURL":"a\nFAKE b"}}"#;
        let body = format!("[{}]", vec![one; 500].join(","));
        let rt = Builder::new_current_thread().build().unwrap();
        let status = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(super::handle_csp_report(Extensions::new(), body.into()))
        });
        assert_eq!(status, 204);
        let out = buf.contents();
        assert_eq!(out.lines().count(), 10 + 1, "{out}");
        assert!(!out.lines().any(|l| l.starts_with("FAKE")), "{out}");
        assert!(out.contains("skipped=490"), "{out}");
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn a_report_logs_urls_without_query_or_fragment() {
        let buf = CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let body = r#"{"csp-report":{"document-uri":"https://app.test/reset?token=SECRET1#x","violated-directive":"img-src","blocked-uri":"https://app.test/cb?code=SECRET2"}}"#;
        let rt = Builder::new_current_thread().build().unwrap();
        let status = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(super::handle_csp_report(Extensions::new(), body.into()))
        });
        assert_eq!(status, 204);
        let out = buf.contents();
        assert!(out.contains("https://app.test/reset"), "{out}");
        assert!(!out.contains("SECRET"), "{out}");
    }

    /// A page whose path holds a token is reported without it.
    #[cfg(feature = "runtime")]
    #[test]
    fn a_report_hides_the_paths_the_access_log_hides() {
        let buf = CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let rt = Builder::new_current_thread().build().unwrap();
        let body = r#"{"csp-report":{"document-uri":"https://app.test/reset/SECRET1","violated-directive":"img-src","blocked-uri":"https://app.test/reset/SECRET2"}}"#;
        let app = super::csp_report_router("/__csp-report")
            .access_log(AccessLogLayer::default().redact_path("/reset/{token}"));
        let status = tracing::subscriber::with_default(subscriber, || {
            let req = Request::post("/__csp-report")
                .body(Body::from(body))
                .unwrap();
            rt.block_on(app.oneshot(req)).unwrap().status()
        });
        assert_eq!(status, 204);
        let out = buf.contents();
        assert!(out.contains("https://app.test/reset/"), "{out}");
        assert!(!out.contains("SECRET"), "{out}");
    }

    /// Over HTTPS a report with no Origin is taken; a foreign one is not.
    #[tokio::test]
    async fn https_report_without_origin_is_accepted() {
        let send = |origin: Option<&'static str>| async move {
            let app = super::csp_report_router("/__csp-report").layer(csrf::layer());
            let mut req = Request::post("/__csp-report")
                .header("host", "app.test")
                .header("x-forwarded-proto", "https")
                .header("content-type", "application/csp-report");
            if let Some(o) = origin {
                req = req.header("origin", o);
            }
            let body = Body::from(r#"{"csp-report":{}}"#);
            app.oneshot(req.body(body).unwrap())
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        assert_eq!(send(None).await, 204);
        assert_eq!(send(Some("https://app.test")).await, 204);
        assert_eq!(send(Some("https://evil.example")).await, 403);
    }
}
