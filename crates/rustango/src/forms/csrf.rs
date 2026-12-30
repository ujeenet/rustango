//! CSRF middleware — double-submit-cookie strategy.
//!
//! On safe methods (`GET`, `HEAD`, `OPTIONS`, `TRACE`) the layer is
//! a pass-through that ensures a fresh CSRF token cookie is set on
//! the response. On unsafe methods (`POST`, `PUT`, `PATCH`,
//! `DELETE`) the layer enforces that the request carries an
//! `X-CSRF-Token` header or a `_csrf` form field whose value matches
//! the `rustango_csrf` cookie. An upload form (`multipart/form-data`)
//! needs the field within its first 64 KiB, so before the file.
//! Mismatch / missing → `403 Forbidden`.
//!
//! The cookie is `HttpOnly = false` (the SPA / form code MUST be
//! able to read it) and `SameSite = Lax`. `Secure` comes from
//! [`CsrfConfig::secure`] on the middleware and CBV paths (default `true`)
//! and from [`crate::auth::signed_cookie::secure_cookies`] in [`ensure_token`]; no
//! path inspects the request's URL scheme. Token is 32 bytes of
//! `OsRng` rendered as URL-safe base64 (no padding).
//!
//! Wire it as an axum layer:
//!
//! ```ignore
//! use rustango::forms::csrf;
//! let app = Router::new()
//!     .route("/items", post(create_item))
//!     .layer(csrf::layer());
//! ```
//!
//! The auto-admin auto-mounts this layer when the `admin` feature
//! is on; user route handlers that POST forms must apply it
//! themselves (or use a top-level `Router::layer(csrf::layer())`).
//!
//! Gated by the `csrf` feature (in `default` via `admin`). Drop the
//! `admin` feature to skip both the middleware code and the cookie
//! / rand / base64 deps.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, Response, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use tower::Service;

/// Default cookie name set by the CSRF middleware. Distinct from
/// the tenancy session cookies (`rustango_session` /
/// `rustango_tenant_session`) so the two flows don't collide.
/// Public so view code that wants to read or mint a token via
/// [`ensure_token`] can use the canonical name without re-typing
/// it.
pub const CSRF_COOKIE: &str = "rustango_csrf";

/// HTTP header the middleware looks for on unsafe requests. SPAs
/// echo the cookie value here (the standard double-submit pattern).
const CSRF_HEADER: &str = "X-CSRF-Token";

/// The 403 body when the submitted token does not match the cookie.
const TOKEN_REFUSED: &str = "CSRF token missing or mismatched";

/// Form-field name the middleware looks for in urlencoded and
/// multipart bodies. Templates render it as
/// a hidden input carrying the same token as the cookie.
pub const CSRF_FORM_FIELD: &str = "_csrf";

/// Create the CSRF middleware as a [`tower::Layer`].
///
/// Defaults are sensible: 32-byte tokens, Lax SameSite, HttpOnly
/// off (the SPA must read the cookie). Override via [`CsrfConfig`]
/// + [`with_config`].
///
/// Its cookie's `Secure` flag follows [`crate::auth::signed_cookie::secure_cookies`].
pub fn layer() -> CsrfLayer {
    layer_with_session_policy(CsrfConfig::default())
}

/// [`layer`] with a config; `cfg.secure` is ignored for the session policy.
pub(crate) fn layer_with_session_policy(cfg: CsrfConfig) -> CsrfLayer {
    CsrfLayer::new(cfg, SecureFrom::SessionPolicy)
}

/// Create the middleware with explicit config — used by integrators
/// who need a different cookie name (e.g. when stacking against a
/// different framework on the same host).
pub fn with_config(cfg: CsrfConfig) -> CsrfLayer {
    CsrfLayer::new(cfg, SecureFrom::Config)
}

/// Who sets the cookie's `Secure` flag: an explicit [`with_config`], or
/// the session policy under a default [`layer`].
#[derive(Debug, Clone, Copy)]
enum SecureFrom {
    Config,
    SessionPolicy,
}

/// Configuration for the CSRF layer. All fields have sensible
/// defaults; override only what diverges.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CsrfConfig {
    /// Cookie name. Default `"rustango_csrf"`.
    pub cookie_name: String,
    /// Header name the middleware accepts on unsafe methods. Default
    /// `"X-CSRF-Token"`.
    pub header_name: String,
    /// `Secure` cookie attribute.
    ///
    /// Defaults to `true` — the safe production default.
    /// Browsers will not send a `Secure` cookie over plain HTTP, so
    /// local development against `http://localhost:8080` needs an
    /// explicit opt-out:
    ///
    /// ```ignore
    /// rustango::forms::csrf::with_config(
    ///     CsrfConfig::default().allow_insecure_for_dev(),
    /// )
    /// ```
    ///
    /// `manage check --deploy` continues to warn when this is `false`
    /// on a prod tier.
    pub secure: bool,
    /// Extra origins that may submit cross-origin POSTs without being
    /// rejected by the Origin-header check. Each entry is a
    /// scheme+host (optionally with port), e.g.
    /// `"https://app.example.com"` or
    /// `"https://*.example.com"` for a wildcard subdomain.
    ///
    /// Default `[]` (empty). The Origin check still runs: the
    /// request's own `Host` is the implicit trusted origin, so a
    /// same-origin deployment needs no configuration. Add entries only
    /// for origins *other* than the app's own.
    ///
    /// An empty list does not skip the check: unsigned double-submit alone
    /// is forgeable by anyone able to write a cookie on the parent domain.
    pub trusted_origins: Vec<String>,
    /// URL path prefixes exempt from CSRF enforcement on unsafe
    /// methods. Default `[]`. Intended for `navigator.sendBeacon`
    /// collector endpoints (e.g. analytics), which cannot set an
    /// `X-CSRF-Token` header and — when the page is served from a CDN
    /// cache that strips `Set-Cookie` — may have no CSRF cookie at all.
    /// Each entry matches by path segment: `/beacon` covers `/beacon` and
    /// `/beacon/x`, not `/beacon-admin`. Keep prefixes narrow and
    /// only exempt append-only endpoints that read/write no auth state.
    pub exempt_prefixes: Vec<String>,
    /// Exact paths exempt from CSRF enforcement, nothing below them.
    /// Default `[]`. `Cli::with_csrf*()` adds the MCP endpoints here.
    pub exempt_paths: Vec<String>,
    /// Path prefixes of token-authenticated APIs, matched by segment. A call
    /// there needs no token while it carries no cookie but this layer's and
    /// has an `Authorization: Bearer` header or a JSON body: a browser sends
    /// either cross-site only after a CORS preflight. Default `[]`;
    /// `Cli::with_csrf*()` adds the `JwtAuth` default, `/api/auth`.
    pub token_api_prefixes: Vec<String>,
    /// Enforce CSRF on the HTTP `QUERY` method (RFC 10008). Default
    /// `false` — QUERY is a *safe* method, browsers can't form-submit it,
    /// and a cross-origin `fetch` with method `QUERY` is never a
    /// CORS-safelisted "simple request", so it always triggers a preflight
    /// and carries no ambient-credential CSRF vector. It is therefore
    /// exempt like GET/HEAD/OPTIONS/TRACE. Set `true` for pure
    /// defense-in-depth if you want a token required on QUERY anyway.
    ///
    /// The default exemption stays safe only while two things hold — both
    /// true out of the box:
    /// - **QUERY handlers are side-effect-free.** RFC 10008 defines QUERY
    ///   as safe + idempotent; mount only read-only handlers on it (a
    ///   mutation on QUERY would have no token check under the default).
    /// - **`QUERY` is never added to the method-override allow-list**
    ///   ([`crate::middleware::method_override`], default `[PUT, PATCH, DELETE]`).
    ///   Allowing a form POST to be rewritten to QUERY would manufacture
    ///   the ambient-credential request the exemption assumes can't exist.
    ///
    /// If you can't guarantee both, set this to `true`.
    pub require_csrf_on_query: bool,
    /// Exact paths of [`crate::middleware::security_headers::csp_report_router`]
    /// endpoints. There, and only there, a browser report body needs no
    /// token. Default `["/__csp-report"]`.
    pub report_paths: Vec<String>,
}

with_setters!(CsrfConfig {
    with_cookie_name => cookie_name: String,
    with_header_name => header_name: String,
    with_secure => secure: bool,
    with_exempt_prefixes => exempt_prefixes: Vec<String>,
    with_exempt_paths => exempt_paths: Vec<String>,
    with_token_api_prefixes => token_api_prefixes: Vec<String>,
    with_require_csrf_on_query => require_csrf_on_query: bool,
    with_report_paths => report_paths: Vec<String>,
});

impl Default for CsrfConfig {
    fn default() -> Self {
        Self {
            cookie_name: CSRF_COOKIE.to_owned(),
            header_name: CSRF_HEADER.to_owned(),
            secure: true,
            trusted_origins: Vec::new(),
            exempt_prefixes: Vec::new(),
            exempt_paths: Vec::new(),
            token_api_prefixes: Vec::new(),
            require_csrf_on_query: false,
            report_paths: vec!["/__csp-report".to_owned()],
        }
    }
}

impl CsrfConfig {
    /// Opt out of the `Secure` cookie attribute for local HTTP
    /// development. A default of `secure: false` would make dev easy but
    /// silently ship to production unless the operator remembered to flip it.
    #[must_use]
    pub fn allow_insecure_for_dev(mut self) -> Self {
        self.secure = false;
        self
    }

    /// Builder — append a trusted origin (scheme+host, optionally
    /// `*.` wildcard subdomain) to [`Self::trusted_origins`].
    #[must_use]
    pub fn trust_origin(mut self, origin: impl Into<String>) -> Self {
        self.trusted_origins.push(origin.into());
        self
    }

    /// Builder — replace the trusted-origins list wholesale.
    /// Convenient when wiring from settings:
    /// `CsrfConfig::default().with_trusted_origins(settings.security.csrf_trusted_origins.clone())`.
    #[must_use]
    pub fn with_trusted_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.trusted_origins = origins.into_iter().map(Into::into).collect();
        self
    }

    /// Builder — exempt a URL path prefix from CSRF enforcement on
    /// unsafe methods. For beacon/collector endpoints posted via
    /// `navigator.sendBeacon` (which cannot set a custom header) and
    /// reachable from CDN-cached pages that never received a CSRF
    /// cookie. Only exempt append-only endpoints that touch no auth
    /// state; keep the prefix narrow.
    #[must_use]
    pub fn exempt_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.exempt_prefixes.push(prefix.into());
        self
    }

    /// Builder — exempt one exact path, not the paths below it.
    #[must_use]
    pub fn exempt_path(mut self, path: impl Into<String>) -> Self {
        self.exempt_paths.push(path.into());
        self
    }

    /// Builder — add a token-authenticated API prefix; see
    /// [`Self::token_api_prefixes`].
    #[must_use]
    pub fn token_api_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.token_api_prefixes.push(prefix.into());
        self
    }

    /// Builder — add a CSP report endpoint path to [`Self::report_paths`].
    #[must_use]
    pub fn report_path(mut self, path: impl Into<String>) -> Self {
        self.report_paths.push(path.into());
        self
    }
}

/// Split an `Origin` header into `(scheme, host[:port])`.
///
/// `None` when it is not `scheme://host` — an empty header, the
/// opaque `null`, or a bare hostname. Those are never same-origin.
fn split_origin(origin: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = origin.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    Some((scheme, rest))
}

/// `true` when the request visibly arrived over TLS.
///
/// Best-effort and deliberately one-directional: it is used only to
/// *reject* a plain-http Origin, so a proxy that forwards neither
/// header leaves behaviour exactly as it was rather than locking
/// anyone out.
fn request_is_https(h: &axum::http::HeaderMap, uri_is_https: bool) -> bool {
    if uri_is_https {
        return true;
    }
    if h.get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("https")
        })
    {
        return true;
    }
    // RFC 7239 `Forwarded: proto=https;for=...`
    h.get("forwarded")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .flat_map(|p| p.split(','))
                .filter_map(|p| p.trim().split_once('='))
                .any(|(name, proto)| {
                    name.eq_ignore_ascii_case("proto")
                        && proto.trim_matches('"').eq_ignore_ascii_case("https")
                })
        })
}

/// Origin-header check — defense-in-depth over the double-submit
/// cookie. Returns `true` if the request's Origin header is allowed:
///
/// * No Origin header → allow over plain HTTP only (curl and other
///   servers don't send it).
/// * Origin's scheme **and** host match the request → allow
///   (same-origin POST is the common case). An Origin that is not
///   `scheme://host` — empty, the opaque `null`, a bare hostname —
///   never counts as same-origin, and a plain `http://` Origin does
///   not match a request that visibly arrived over TLS.
/// * Origin matches an entry in `trusted_origins` (exact or
///   `*.subdomain.example.com` wildcard) → allow.
/// * Anything else → reject.
///
/// An empty `trusted_origins` does not skip the check: the request's
/// own `Host` is the implicit trusted origin, so same-origin traffic
/// passes with no configuration and a foreign Origin is rejected by
/// default.
fn origin_allowed(req: &Request<Body>, trusted: &[String]) -> bool {
    origin_allowed_in(req.headers(), uri_is_https(req.uri()), trusted)
}

/// Whether the request target names `https` (HTTP/2, or an absolute URI).
fn uri_is_https(uri: &axum::http::Uri) -> bool {
    uri.scheme_str() == Some("https")
}

/// [`origin_allowed_in`] for a GET handshake (WebSocket): browsers always send
/// `Origin` there, so none means a non-browser client, which no cookie rides on.
#[cfg(feature = "websocket")]
pub(crate) fn handshake_origin_allowed(
    headers: &axum::http::HeaderMap,
    trusted: &[String],
) -> bool {
    !headers.contains_key(axum::http::header::ORIGIN) || origin_allowed_in(headers, false, trusted)
}

fn origin_allowed_in(
    headers: &axum::http::HeaderMap,
    uri_is_https: bool,
    trusted: &[String],
) -> bool {
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|h| h.to_str().ok())
    else {
        // No Origin header. Over TLS this is refused: unsigned
        // double-submit alone is forgeable by anyone who can write a
        // cookie on the parent domain — XSS on a sibling subdomain, a
        // dangling-CNAME takeover, or a network attacker on any
        // plaintext `http://*.example.com` (`Secure` stops the cookie
        // being *sent* over HTTP, not *written*). Origin is what
        // catches that, so it must not be skippable by omitting it.
        //
        // Plain HTTP keeps the old behaviour, so server-to-server and
        // curl callers on internal networks are not locked out by an
        // upgrade; they are still covered by the token check.
        return !request_is_https(headers, uri_is_https);
    };
    // Same-origin: Origin's scheme AND host must match the request.
    if let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
    {
        // An Origin that is not `scheme://host` is not same-origin.
        // Never compare the raw header against Host: `Origin: example.com`,
        // or the opaque `Origin: null` a sandboxed iframe sends, could match.
        if let Some((scheme, origin_host)) = split_origin(origin) {
            let host_matches = origin_host.trim_end_matches('/') == host;
            // Whenever the request visibly arrived over TLS, a plain
            // `http://` Origin is a different origin, not this one.
            // Accepting it let a network attacker who can serve the
            // http site forge a same-origin POST at the https one.
            let scheme_ok = !(scheme == "http" && request_is_https(headers, uri_is_https));
            if host_matches && scheme_ok {
                return true;
            }
        }
    }
    // Trusted-origin allowlist. Support `*.example.com` wildcard.
    for entry in trusted {
        let entry = entry.trim().trim_end_matches('/');
        if entry == origin {
            return true;
        }
        for scheme in ["https://", "http://"] {
            let Some(wild) = entry
                .strip_prefix(scheme)
                .and_then(|e| e.strip_prefix("*."))
            else {
                continue;
            };
            let Some(authority) = origin.strip_prefix(scheme) else {
                continue;
            };
            if wildcard_matches(authority, wild) {
                return true;
            }
        }
    }
    false
}

/// `true` when `authority` (`host` or `host:port`) is covered by a
/// `*.<wild>` entry — either `wild` itself or any subdomain of it.
///
/// The port is stripped first. Matching the raw authority meant
/// `https://sub.example.com:8443` missed a `https://*.example.com`
/// entry the operator believed covered it, and the symptom was a 403
/// that reads as flaky rather than as a config problem.
fn wildcard_matches(authority: &str, wild: &str) -> bool {
    let (Some((host, _)), Some((wild_host, _))) = (
        crate::http::urls::split_host_port(authority),
        crate::http::urls::split_host_port(wild),
    ) else {
        return false;
    };
    if host == wild_host {
        return true;
    }
    host.strip_suffix(wild_host)
        .is_some_and(|rest| rest.ends_with('.'))
}

/// The outermost CSRF layer on this request, in its extensions; `checked`
/// once it verified the token, so an inner layer need not.
#[derive(Clone)]
pub(crate) struct ActiveCsrf {
    cfg: Arc<CsrfConfig>,
    secure_from: SecureFrom,
    checked: bool,
}

/// Name and `Secure` flag of the CSRF cookie: every `Set-Cookie` this
/// module writes goes through here, so the two can't drift.
#[derive(Debug, Clone)]
pub(crate) struct CsrfCookieSpec {
    name: String,
    secure: bool,
}

impl CsrfCookieSpec {
    /// The cookie of the CSRF layer on this request; with no layer, the
    /// default name under the session `Secure` policy.
    #[cfg(any(feature = "template_views", feature = "admin"))]
    pub(crate) fn active(extensions: &axum::http::Extensions) -> Self {
        extensions.get::<ActiveCsrf>().map_or_else(
            || Self::session_policy(CSRF_COOKIE),
            |a| Self::of(&a.cfg, a.secure_from),
        )
    }

    /// The cookie of the CSRF layer this response passed through, if any.
    #[cfg(feature = "template_views")]
    pub(crate) fn on_response(extensions: &axum::http::Extensions) -> Option<Self> {
        extensions
            .get::<ActiveCsrf>()
            .map(|a| Self::of(&a.cfg, a.secure_from))
    }

    fn of(cfg: &CsrfConfig, secure_from: SecureFrom) -> Self {
        match secure_from {
            SecureFrom::Config => Self {
                name: cfg.cookie_name.clone(),
                secure: cfg.secure,
            },
            SecureFrom::SessionPolicy => Self::session_policy(&cfg.cookie_name),
        }
    }

    fn session_policy(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            secure: crate::auth::signed_cookie::secure_cookies(),
        }
    }

    fn set_cookie(&self, token: &str) -> String {
        let secure = if self.secure { "; Secure" } else { "" };
        format!("{}={token}; Path=/; SameSite=Lax{secure}", self.name)
    }
}

/// Why the layer refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CsrfFailure {
    /// The `Origin` is neither the request's host nor a trusted origin.
    Origin,
    /// The token is missing or does not match.
    Token,
}

impl CsrfFailure {
    /// The text the default plain-text refusal sends.
    #[must_use]
    pub fn detail(self) -> &'static str {
        match self {
            Self::Origin => {
                "CSRF: request Origin not in CSRF_TRUSTED_ORIGINS and does not match Host"
            }
            Self::Token => TOKEN_REFUSED,
        }
    }
}

type RejectFn = dyn Fn(CsrfFailure) -> Response<Body> + Send + Sync;

/// How a refusal is answered: `403` plain text unless the layer says otherwise.
#[derive(Clone, Default)]
enum Rejection {
    #[default]
    Text,
    Json,
    Custom(Arc<RejectFn>),
}

impl Rejection {
    fn respond(&self, failure: CsrfFailure) -> Response<Body> {
        match self {
            Self::Text => forbid_response(failure.detail()),
            Self::Json => {
                axum::response::IntoResponse::into_response(csrf_failed(failure.detail()))
            }
            Self::Custom(f) => f(failure),
        }
    }
}

/// What a submitted token is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenSource {
    /// The double-submit cookie.
    Cookie,
    /// The token in the request's session; only `SessionLayer::with_csrf` builds it.
    #[cfg(feature = "sessions")]
    Session,
}

/// The [`tower::Layer`] implementation. Wraps inner services with
/// [`CsrfService`].
#[derive(Clone)]
pub struct CsrfLayer {
    cfg: Arc<CsrfConfig>,
    secure_from: SecureFrom,
    source: TokenSource,
    reject: Rejection,
}

impl CsrfLayer {
    fn new(cfg: CsrfConfig, secure_from: SecureFrom) -> Self {
        Self {
            cfg: Arc::new(cfg),
            secure_from,
            source: TokenSource::Cookie,
            reject: Rejection::default(),
        }
    }

    /// Check tokens against the session's; [`crate::auth::session_store::SessionLayer`] wraps it.
    #[cfg(feature = "sessions")]
    pub(crate) fn session_bound(cfg: CsrfConfig) -> Self {
        Self {
            source: TokenSource::Session,
            ..Self::new(cfg, SecureFrom::Config)
        }
    }

    /// Refuse with the JSON error shape of [`crate::http::api_errors::ApiError`]
    /// (`403`, code `csrf_failed`), for API routes.
    #[must_use]
    pub fn json_rejection(mut self) -> Self {
        self.reject = Rejection::Json;
        self
    }

    /// Answer refusals with `f`.
    #[must_use]
    pub fn reject_with<F>(mut self, f: F) -> Self
    where
        F: Fn(CsrfFailure) -> Response<Body> + Send + Sync + 'static,
    {
        self.reject = Rejection::Custom(Arc::new(f));
        self
    }

    #[cfg(all(test, feature = "manage"))]
    pub(crate) fn follows_session_policy(&self) -> bool {
        matches!(self.secure_from, SecureFrom::SessionPolicy)
    }
}

impl<S> tower::Layer<S> for CsrfLayer {
    type Service = CsrfService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        CsrfService {
            inner,
            cfg: Arc::clone(&self.cfg),
            secure_from: self.secure_from,
            source: self.source,
            reject: self.reject.clone(),
        }
    }
}

/// The wrapped service. Validates unsafe-method requests, ensures
/// safe-method responses carry a CSRF cookie.
#[derive(Clone)]
pub struct CsrfService<S> {
    inner: S,
    cfg: Arc<CsrfConfig>,
    secure_from: SecureFrom,
    source: TokenSource,
    reject: Rejection,
}

impl<S> Service<Request<Body>> for CsrfService<S>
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
        let secure_from = self.secure_from;
        let reject = self.reject.clone();
        let mut inner = self.inner.clone();
        match self.source {
            TokenSource::Cookie => {}
            #[cfg(feature = "sessions")]
            TokenSource::Session => {
                return Box::pin(async move {
                    let req = if is_enforced(&req, &cfg) {
                        let report = is_browser_report(&req, &cfg.report_paths);
                        let expected = req
                            .extensions()
                            .get::<crate::auth::session_store::CurrentSession>()
                            .and_then(
                                crate::auth::session_store::CurrentSession::existing_csrf_token,
                            );
                        match check_request(req, &cfg, expected.as_deref(), report, &reject).await {
                            Ok(req) => req,
                            Err(refused) => return Ok(refused),
                        }
                    } else {
                        req
                    };
                    inner.call(req).await
                })
            }
        }
        Box::pin(async move {
            let mut req = req;
            // An outer layer's names win. If it verified the token,
            // defer; if it skipped an exempt path, check here without them.
            let active = req.extensions().get::<ActiveCsrf>().cloned();
            // The outer layer seeds the cookie; a second one here would not
            // match the token the page rendered.
            let nested = active.is_some();
            let (cfg, secure_from) = match active {
                Some(a) if a.checked => return inner.call(req).await,
                Some(a) => (
                    Arc::new(CsrfConfig {
                        exempt_prefixes: Vec::new(),
                        exempt_paths: Vec::new(),
                        token_api_prefixes: Vec::new(),
                        ..CsrfConfig::clone(&a.cfg)
                    }),
                    a.secure_from,
                ),
                None => {
                    req.extensions_mut().insert(ActiveCsrf {
                        cfg: Arc::clone(&cfg),
                        secure_from,
                        checked: false,
                    });
                    (cfg, secure_from)
                }
            };
            // On the response too, so a layer outside (error pages) stamps
            // under this cookie's name and flag.
            let tag = ActiveCsrf {
                cfg: Arc::clone(&cfg),
                secure_from,
                checked: false,
            };
            let result = async move {
                let cookie_value = read_csrf_cookie(&req, &cfg.cookie_name);
                let enforced = is_enforced(&req, &cfg);
                let report = is_browser_report(&req, &cfg.report_paths);
                let mut req = if enforced {
                    match check_request(req, &cfg, cookie_value.as_deref(), report, &reject).await {
                        Ok(req) => req,
                        Err(refused) => return Ok(refused),
                    }
                } else {
                    req
                };
                // A report was not token-checked, so an inner layer must not defer.
                if enforced && !report {
                    req.extensions_mut().insert(ActiveCsrf {
                        cfg: Arc::clone(&cfg),
                        secure_from,
                        checked: true,
                    });
                }

                // Pass to inner. After the response comes back, ensure
                // the CSRF cookie is set so the next safe-method GET
                // doesn't have to seed it.
                let mut response = inner.call(req).await?;
                // Seed the cookie only if the request had none *and* the
                // handler didn't already set one.
                //
                // `stamp_into_context` (and `ensure_token` generally) mints a
                // token, renders it into the form, and appends its own
                // `Set-Cookie`. Minting a second one here appended a
                // *different* value, and a browser keeps the last — so on a
                // visitor's first-ever view of any form the rendered `_csrf`
                // and the stored cookie disagreed, and their first submit was
                // a 403. Reloading masked it, which is why it survived: only
                // brand-new visitors ever saw it.
                // An empty cookie never matches, so it is replaced too.
                if cookie_value.as_deref().is_none_or(str::is_empty)
                    && !nested
                    && !sets_cookie(&response, &cfg.cookie_name)
                    && !is_publicly_cacheable(response.headers())
                {
                    let cookie_str =
                        CsrfCookieSpec::of(&cfg, secure_from).set_cookie(&mint_token());
                    if let Ok(hv) = HeaderValue::from_str(&cookie_str) {
                        response
                            .headers_mut()
                            .append(axum::http::header::SET_COOKIE, hv);
                    }
                }
                Ok(response)
            }
            .await;
            result.map(|mut response: Response<Body>| {
                if response.extensions().get::<ActiveCsrf>().is_none() {
                    response.extensions_mut().insert(tag);
                }
                response
            })
        })
    }
}

/// Whether `req` must carry a token: an unsafe method on a path not exempt.
fn is_enforced(req: &Request<Body>, cfg: &CsrfConfig) -> bool {
    !method_is_csrf_exempt(req.method(), cfg)
        && !path_is_exempt(req.uri().path(), &cfg.exempt_prefixes)
        && !cfg.exempt_paths.iter().any(|p| p == req.uri().path())
        && !is_token_api_call(req, cfg)
}

/// A call to a [`CsrfConfig::token_api_prefixes`] path that no page on
/// another site can forge: no cookie to ride on, and a Bearer header or
/// JSON body, which a cross-site browser request sends only after a preflight.
fn is_token_api_call(req: &Request<Body>, cfg: &CsrfConfig) -> bool {
    path_is_exempt(req.uri().path(), &cfg.token_api_prefixes)
        && !has_cookie_besides(req.headers(), &cfg.cookie_name)
        && (crate::auth::bearer::token(req.headers()).is_some()
            || media_type(req).is_some_and(|m| m == "application/json" || m.ends_with("+json")))
}

/// Whether any cookie other than `name` rides on the request; an
/// unreadable `Cookie` header counts as one.
fn has_cookie_besides(headers: &axum::http::HeaderMap, name: &str) -> bool {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .any(|h| match h.to_str() {
            Ok(raw) => raw.split(';').any(|pair| {
                let key = pair.split_once('=').map_or(pair, |(k, _)| k).trim();
                !key.is_empty() && key != name
            }),
            Err(_) => true,
        })
}

/// The one token check: the Origin, then the header or the `_csrf` form
/// field against `expected`. The request comes back with its body intact.
async fn check_request(
    req: Request<Body>,
    cfg: &CsrfConfig,
    expected: Option<&str>,
    report: bool,
    reject: &Rejection,
) -> Result<Request<Body>, Response<Body>> {
    // Origin-header defense-in-depth. Always runs; an empty
    // `trusted_origins` means same-host only. A report
    // only logs, so one sent without an Origin is taken.
    let no_origin = !req.headers().contains_key(axum::http::header::ORIGIN);
    if !((report && no_origin) || origin_allowed(&req, &cfg.trusted_origins)) {
        return Err(reject.respond(CsrfFailure::Origin));
    }
    if report {
        // Reports carry no token.
        return Ok(req);
    }
    let header_value = req
        .headers()
        .get(&cfg.header_name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Some(h) = header_value {
        // Header path — short-circuit, no body buffering.
        if !tokens_match(expected, Some(&h)) {
            return Err(reject.respond(CsrfFailure::Token));
        }
        return Ok(req);
    }
    if let Some(boundary) = multipart_boundary(&req) {
        let (form_token, req) = read_multipart_token(req, boundary).await?;
        if !tokens_match(expected, form_token.as_deref()) {
            return Err(reject.respond(CsrfFailure::Token));
        }
        return Ok(req);
    }
    if !is_form_encoded(&req) {
        // Neither header nor form body — reject.
        return Err(reject.respond(CsrfFailure::Token));
    }
    // Form-encoded POST without the header — read `_csrf` from the body.
    // Body is consumed once, so we buffer + replace so the inner handler
    // can still parse it. `Bytes` stops at the limit the handler's
    // `Form` gets, so the read never goes past what it accepts.
    let (parts, body) = req.into_parts();
    let mut limited = Request::new(body);
    *limited.extensions_mut() = parts.extensions.clone();
    cap_an_unbounded_read(&mut limited);
    let bytes = axum::RequestExt::extract::<axum::body::Bytes, _>(limited)
        .await
        .map_err(|r| crate::http::api_errors::ApiError::refused_body(r.status(), &r.body_text()))?;
    let form_token = read_form_field(&bytes, CSRF_FORM_FIELD);
    if !tokens_match(expected, form_token.as_deref()) {
        return Err(reject.respond(CsrfFailure::Token));
    }
    Ok(Request::from_parts(parts, Body::from(bytes)))
}

/// How much of an upload is read to find `_csrf`.
const MULTIPART_TOKEN_CAP: usize = 64 * 1024;

/// The boundary of a `multipart/form-data` request.
fn multipart_boundary(req: &Request<Body>) -> Option<String> {
    let ct = req.headers().get(axum::http::header::CONTENT_TYPE)?;
    multer::parse_boundary(ct.to_str().ok()?).ok()
}

/// `_csrf` from the first [`MULTIPART_TOKEN_CAP`] bytes of an upload, and
/// the request with its body whole. What was not read yet still streams, so
/// the handler's own limit counts it all. A failed read is the error, such
/// as the 413 of an outer body limit.
async fn read_multipart_token(
    req: Request<Body>,
    boundary: String,
) -> Result<(Option<String>, Request<Body>), Response<Body>> {
    use axum::response::IntoResponse as _;
    use http_body::Body as _;
    let (parts, mut rest) = req.into_parts();
    let (mut seen, mut read, mut failed) = (Vec::<axum::body::Bytes>::new(), 0, None);
    let head = futures_util::stream::poll_fn(|cx| loop {
        if read >= MULTIPART_TOKEN_CAP || failed.is_some() {
            return Poll::Ready(None);
        }
        match std::task::ready!(Pin::new(&mut rest).poll_frame(cx)) {
            Some(Ok(frame)) => {
                let Ok(chunk) = frame.into_data() else {
                    continue;
                };
                let head = chunk.slice(..chunk.len().min(MULTIPART_TOKEN_CAP - read));
                read += chunk.len();
                seen.push(chunk);
                return Poll::Ready(Some(Ok::<_, Infallible>(head)));
            }
            Some(Err(e)) => failed = Some(e),
            None => return Poll::Ready(None),
        }
    });
    let mut form = multer::Multipart::new(head, boundary);
    let mut token = None;
    while let Ok(Some(field)) = form.next_field().await {
        if field.name() == Some(CSRF_FORM_FIELD) {
            if field.file_name().is_none() {
                token = field.text().await.ok();
            }
            break;
        }
    }
    drop(form);
    if let Some(e) = failed {
        return Err(if crate::http::body::over_cap(&e) {
            crate::http::api_errors::ApiError::refused_body(StatusCode::PAYLOAD_TOO_LARGE, "")
        } else {
            StatusCode::BAD_REQUEST.into_response()
        });
    }
    // One chunk goes on as is; copying it would double a big one.
    let head = match seen.len() {
        0 | 1 => seen.pop(),
        _ => Some(seen.concat().into()),
    };
    let body = Body::new(crate::http::body::Prefixed { head, rest });
    Ok((token, Request::from_parts(parts, body)))
}

/// The form read's cap when nothing outside bounds it.
const UNBOUNDED_FORM_CAP: usize = 2 * 1024 * 1024;

/// An outer `DefaultBodyLimit::disable()` with no `BodyLimitLayer` leaves
/// the read unbounded, before any auth: cap it at [`UNBOUNDED_FORM_CAP`].
fn cap_an_unbounded_read(req: &mut Request) {
    use axum::RequestExt as _;
    #[cfg(feature = "_http_layers")]
    if crate::middleware::body_limit::stream_capped(req.extensions()) {
        return;
    }
    // axum keeps the limit private: read it as the bound it puts on an unsized body.
    let empty = futures_util::stream::empty::<Result<axum::body::Bytes, Infallible>>();
    let mut probe = Request::new(Body::from_stream(empty));
    *probe.extensions_mut() = req.extensions().clone();
    let probe = probe.with_limited_body();
    if axum::body::HttpBody::size_hint(probe.body())
        .upper()
        .is_none()
    {
        axum::extract::DefaultBodyLimit::max(UNBOUNDED_FORM_CAP).apply(req);
    }
}

/// `true` when `path` is under any configured exempt prefix, by whole
/// segment, so `/beacon` does not exempt `/beacon-admin`.
fn path_is_exempt(path: &str, prefixes: &[String]) -> bool {
    prefixes
        .iter()
        .any(|p| crate::http::urls::path_under_prefix(path, p))
}

/// Whether `m` is exempt from CSRF token enforcement: a safe method. The
/// RFC 10008 `QUERY` method has no browser CSRF vector, but
/// [`CsrfConfig::require_csrf_on_query`] opts it back in.
fn method_is_csrf_exempt(m: &Method, cfg: &CsrfConfig) -> bool {
    match m.as_str() {
        "QUERY" => !cfg.require_csrf_on_query,
        name => crate::http::urls::is_safe_method(name),
    }
}

/// Does this response already issue `name` as a cookie?
///
/// Checked before the layer seeds its own, so a handler that stamped a
/// token into its template keeps the value it rendered.
/// `true` when a shared cache may store the response (`Cache-Control:
/// public`). A `Set-Cookie` on it would hand one token to every visitor.
pub(crate) fn is_publicly_cacheable(headers: &axum::http::HeaderMap) -> bool {
    crate::http::vary::has_directive(headers, "public")
}

fn sets_cookie<B>(response: &Response<B>, name: &str) -> bool {
    response
        .headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(';')
                .next()
                .and_then(|pair| pair.split_once('='))
                .is_some_and(|(k, _)| k.trim() == name)
        })
}

fn read_csrf_cookie(req: &Request<Body>, name: &str) -> Option<String> {
    read_csrf_cookie_from_headers(req.headers(), name)
}

fn read_csrf_cookie_from_headers(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    crate::http::cookies::cookie_from_headers(headers, name).map(str::to_owned)
}

/// `true` when the request body is `application/x-www-form-urlencoded`.
fn is_form_encoded(req: &Request<Body>) -> bool {
    media_type(req).as_deref() == Some("application/x-www-form-urlencoded")
}

/// A browser violation report to a report endpoint. No form or no-cors
/// fetch can send these types; `Json` reads `+json`, so other paths still check.
fn is_browser_report(req: &Request<Body>, report_paths: &[String]) -> bool {
    report_paths.iter().any(|p| p == req.uri().path())
        && matches!(
            media_type(req).as_deref(),
            Some("application/csp-report" | "application/reports+json")
        )
}

/// The lowercased `Content-Type` without its parameters.
fn media_type(req: &Request<Body>) -> Option<String> {
    let ct = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)?
        .to_str()
        .ok()?;
    Some(crate::http::content_negotiation::media_type(ct))
}

/// Tiny form-encoded parser scoped to extracting one named field.
/// Accepts `key=value&key2=value2` shape, percent-decoded, with
/// `+` treated as space (the form-encoded convention). Returns
/// the FIRST matching field's value — duplicates are rare in
/// well-formed forms.
fn read_form_field(body: &[u8], name: &str) -> Option<String> {
    let s = std::str::from_utf8(body).ok()?;
    for pair in s.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        // Strict: a malformed field is refused, not truncated.
        let key = url_decode_strict(k)?;
        if key == name {
            return url_decode_strict(v);
        }
    }
    None
}

use crate::http::url_codec::url_decode_strict;

/// Generate a fresh 32-byte token, base64url-encoded (no padding).
pub(crate) fn mint_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `true` for the shape [`mint_token`] produces: 43 base64url chars.
fn is_minted_token(t: &str) -> bool {
    t.len() == 43
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Read the existing CSRF cookie from request headers, or mint a
/// fresh token. Returns `(token, Some(set_cookie_header_value))`
/// when the cookie was missing — caller is responsible for adding
/// the `Set-Cookie` header to the response so the template's
/// `<input value="{{ csrf_token }}">` matches what the browser
/// sends back on POST. Returns `(token, None)` when the cookie was
/// already present (no `Set-Cookie` needed).
///
/// Usage from a Tera-rendering view (template_views, custom HTML
/// handlers):
///
/// ```ignore
/// let (token, set_cookie) = rustango::forms::csrf::ensure_token(
///     req_headers,
///     rustango::forms::csrf::CSRF_COOKIE,
/// );
/// ctx.insert("csrf_token", &token);
/// let mut resp = render_template(...);
/// if let Some(c) = set_cookie {
///     resp.headers_mut().append(
///         axum::http::header::SET_COOKIE,
///         axum::http::HeaderValue::from_str(&c).unwrap(),
///     );
/// }
/// ```
///
/// Without this helper, the first-ever GET to a form view would
/// render with an empty `csrf_token`, the user's POST would fail
/// CSRF validation, and only the second attempt would succeed.
/// `ensure_token` makes the first GET idempotent.
#[must_use]
pub fn ensure_token(
    headers: &axum::http::HeaderMap,
    cookie_name: &str,
) -> (String, Option<String>) {
    // No layer config here, so `Secure` follows the session cookie policy:
    // the boot override, else the prod tier.
    ensure_token_for(headers, &CsrfCookieSpec::session_policy(cookie_name))
}

/// [`ensure_token`] for the cookie, name and `Secure`, of the CSRF layer
/// on this request.
#[cfg(feature = "admin")]
pub(crate) fn ensure_token_under_layer(
    headers: &axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
) -> (String, Option<String>) {
    ensure_token_for(headers, &CsrfCookieSpec::active(extensions))
}

fn ensure_token_for(
    headers: &axum::http::HeaderMap,
    spec: &CsrfCookieSpec,
) -> (String, Option<String>) {
    // Reuse only a token this module could have minted. A sibling
    // subdomain can plant any cookie value, and the token is rendered
    // into pages.
    if let Some(existing) = read_csrf_cookie_from_headers(headers, &spec.name) {
        if is_minted_token(&existing) {
            return (existing, None);
        }
    }
    let token = mint_token();
    let cookie = spec.set_cookie(&token);
    (token, Some(cookie))
}

/// Validate a server-rendered form POST. Returns `true` iff the Origin
/// is the request's own Host (no trusted list) and
/// [`CSRF_COOKIE`] matches `submitted` (the `_csrf` field) in constant time.
/// The request's scheme is unknown here, so a POST without an Origin is
/// refused, as the layer refuses one over TLS.
///
/// For handlers that render their own form and seed the token via
/// [`ensure_token`] + [`csrf_input_html`] (so the GET response sets the
/// cookie and the form carries the matching token), rather than relying
/// on the [`CsrfLayer`] middleware. Using the layer *and* seeding the
/// token in the handler would set two conflicting cookies.
#[must_use]
pub fn verify_form_token(headers: &axum::http::HeaderMap, submitted: Option<&str>) -> bool {
    verify_form_token_named((None, headers), (CSRF_COOKIE, &[]), submitted)
}

/// [`verify_form_token`] as the CSRF layer on this request checks it: its
/// cookie, which [`ensure_token_under_layer`] set, and its trusted origins.
/// An Origin-less POST is refused over TLS only.
#[cfg(feature = "admin")]
pub(crate) fn verify_form_token_under_layer(
    (uri, headers): (&axum::http::Uri, &axum::http::HeaderMap),
    extensions: &axum::http::Extensions,
    submitted: Option<&str>,
) -> bool {
    let name = CsrfCookieSpec::active(extensions).name;
    let trusted = extensions
        .get::<ActiveCsrf>()
        .map_or(&[][..], |a| &a.cfg.trusted_origins);
    verify_form_token_named((Some(uri), headers), (&name, trusted), submitted)
}

/// `uri` is `None` when the scheme is unknown: then an Origin is required.
fn verify_form_token_named(
    (uri, headers): (Option<&axum::http::Uri>, &axum::http::HeaderMap),
    (cookie_name, trusted): (&str, &[String]),
    submitted: Option<&str>,
) -> bool {
    let origin_ok = match uri {
        Some(uri) => origin_allowed_in(headers, uri_is_https(uri), trusted),
        None => {
            headers.contains_key(axum::http::header::ORIGIN)
                && origin_allowed_in(headers, false, trusted)
        }
    };
    if !origin_ok {
        return false;
    }
    tokens_match(
        read_csrf_cookie_from_headers(headers, cookie_name).as_deref(),
        submitted,
    )
}

/// The one double-submit check: both tokens present, non-empty and
/// equal in constant time.
fn tokens_match(cookie: Option<&str>, submitted: Option<&str>) -> bool {
    match (cookie, submitted) {
        (Some(c), Some(s)) if !c.is_empty() => {
            crate::crypto::internal::constant_time_compare(c.as_bytes(), s.as_bytes())
        }
        _ => false,
    }
}

fn csrf_failed(detail: &'static str) -> crate::http::api_errors::ApiError {
    use crate::http::api_errors::{ApiError, ErrorCode};
    ApiError::from_code(ErrorCode::CsrfFailed, detail)
}

/// Plain text, tagged so the error renderer answers it in the app's format.
fn forbid_response(detail: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(detail));
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
        .headers_mut()
        .insert("Content-Type", HeaderValue::from_static("text/plain"));
    crate::http::error_format::tagged(response, csrf_failed(detail))
}

// ============================================================== template helpers

/// Render the hidden `<input>` HTML that posts the token back to the
/// middleware. Use this when you already have the token string and
/// just need the form field. Pair with [`stamp_into_context`] for the
/// full handler-side flow.
///
/// ```ignore
/// let html = csrf_input_html("abc123");
/// assert_eq!(html, r#"<input type="hidden" name="_csrf" value="abc123">"#);
/// ```
#[must_use]
pub fn csrf_input_html(token: &str) -> String {
    let escaped = html_escape_attr(token);
    format!(r#"<input type="hidden" name="{CSRF_FORM_FIELD}" value="{escaped}">"#)
}

use crate::text::html_escape as html_escape_attr;

/// Read or mint a CSRF token and stamp it into the Tera context with
/// two keys callers can pick from: `csrf_token` (raw string, for SPA
/// meta tags or custom HTML) and `csrf_input` (pre-rendered hidden
/// input, ready for `{{ csrf_input | safe }}`). Returns the
/// optional `Set-Cookie` header value the caller should attach to
/// the response when a fresh token was minted (so the first GET
/// doesn't render an empty token).
///
/// Public counterpart of the private helper used by [`crate::templates::views`]
/// — promoted so users with hand-rolled handlers don't re-implement
/// the cookie-mint dance. Uses [`CSRF_COOKIE`]; with a custom
/// [`CsrfConfig::cookie_name`] call [`stamp_named_into_context`].
///
/// ```ignore
/// async fn contact_form(headers: HeaderMap) -> Response {
///     let mut ctx = tera::Context::new();
///     let set_cookie = rustango::forms::csrf::stamp_into_context(&headers, &mut ctx);
///     let mut res = render(&tera, "contact.html", &ctx);
///     if let Some(c) = set_cookie {
///         if let Ok(h) = axum::http::HeaderValue::from_str(&c) {
///             res.headers_mut().append(axum::http::header::SET_COOKIE, h);
///         }
///     }
///     res
/// }
/// ```
///
/// Template usage:
///
/// ```jinja
/// <form method="POST">
///   {{ csrf_input | safe }}
///   …
/// </form>
///
/// <!-- SPA meta-tag variant: -->
/// <meta name="csrf-token" content="{{ csrf_token }}">
/// ```
#[cfg(feature = "template_views")]
#[must_use]
pub fn stamp_into_context(
    headers: &axum::http::HeaderMap,
    ctx: &mut tera::Context,
) -> Option<String> {
    stamp_named_into_context(headers, CSRF_COOKIE, ctx)
}

/// [`stamp_into_context`] for the cookie `cookie_name`, e.g. the
/// [`CsrfConfig::cookie_name`] of your CSRF layer.
#[cfg(feature = "template_views")]
#[must_use]
pub fn stamp_named_into_context(
    headers: &axum::http::HeaderMap,
    cookie_name: &str,
    ctx: &mut tera::Context,
) -> Option<String> {
    stamp_cookie_into_context(headers, &CsrfCookieSpec::session_policy(cookie_name), ctx)
}

/// Stamp a page made from an already-built response: a token the response
/// already sets for `spec` is reused, so no second, conflicting cookie.
#[cfg(feature = "template_views")]
pub(crate) fn stamp_onto_response(
    request: &axum::http::HeaderMap,
    response: &axum::http::HeaderMap,
    spec: &CsrfCookieSpec,
    ctx: &mut tera::Context,
) -> Option<String> {
    let set = response
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next()?.split_once('='))
        .find(|(k, _)| k.trim() == spec.name)
        .map(|(_, v)| v.trim().to_owned());
    match set {
        Some(token) => {
            if is_minted_token(&token) {
                ctx.insert("csrf_token", &token);
                ctx.insert("csrf_input", &csrf_input_html(&token));
            }
            None
        }
        None => stamp_cookie_into_context(request, spec, ctx),
    }
}

/// [`stamp_named_into_context`] for a known cookie spec, e.g. the active layer's.
#[cfg(feature = "template_views")]
pub(crate) fn stamp_cookie_into_context(
    headers: &axum::http::HeaderMap,
    spec: &CsrfCookieSpec,
    ctx: &mut tera::Context,
) -> Option<String> {
    let (token, set_cookie) = ensure_token_for(headers, spec);
    let html = csrf_input_html(&token);
    ctx.insert("csrf_token", &token);
    ctx.insert("csrf_input", &html);
    set_cookie
}

/// Register a `csrf_input` Tera filter that converts a token string
/// to the hidden-input HTML. Useful when a template has the raw
/// `csrf_token` in context (the existing `template_views` shape) but
/// wants the `<input>` shape without hand-writing it:
///
/// ```jinja
/// {{ csrf_token | csrf_input | safe }}
/// ```
///
/// Call at app setup, alongside any other Tera registration. Pair
/// with [`stamp_into_context`] for handlers that don't go through
/// the built-in `template_views` CBVs.
///
/// Non-string filter input passes through unchanged so the chain
/// doesn't blow up on accidental wiring.
#[cfg(feature = "template_views")]
pub fn register_csrf_filter(tera: &mut tera::Tera) {
    tera.register_filter(
        "csrf_input",
        crate::templates::extensions::adapt_filter(csrf_input_filter),
    );
}

#[cfg(feature = "template_views")]
fn csrf_input_filter(
    value: &serde_json::Value,
    _: &std::collections::HashMap<String, serde_json::Value>,
) -> crate::templates::extensions::Result<serde_json::Value> {
    if let Some(s) = value.as_str() {
        Ok(serde_json::Value::String(csrf_input_html(s)))
    } else {
        Ok(value.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a POST with the given Origin/Host, optionally over TLS.
    fn post(origin: Option<&str>, host: &str, https: bool) -> Request<Body> {
        let mut b = Request::builder().method(Method::POST).uri("/forms/submit");
        if let Some(o) = origin {
            b = b.header(axum::http::header::ORIGIN, o);
        }
        if https {
            b = b.header("x-forwarded-proto", "https");
        }
        b.header(axum::http::header::HOST, host)
            .body(Body::empty())
            .unwrap()
    }

    /// The default config must reject a cross-origin POST.
    ///
    /// An attacker who can write a cookie on the parent domain (XSS on a
    /// sibling subdomain, a dangling-CNAME takeover, a network attacker on
    /// any plaintext `http://*.example.com`) forges a matching
    /// double-submit pair. Origin is what catches that, so it must be on
    /// without a configured list.
    #[test]
    fn a_foreign_origin_is_rejected_with_the_default_config() {
        let cfg = CsrfConfig::default();
        assert!(cfg.trusted_origins.is_empty(), "the default is still []");

        assert!(
            !origin_allowed(
                &post(Some("https://evil.example"), "app.example.com", true),
                &cfg.trusted_origins
            ),
            "a foreign Origin must be refused out of the box"
        );
        // Same-origin still passes with no configuration at all.
        assert!(origin_allowed(
            &post(Some("https://app.example.com"), "app.example.com", true),
            &cfg.trusted_origins
        ));
    }

    /// A missing Origin must not be a way around the check on HTTPS —
    /// otherwise anything able to omit the header skips it.
    #[test]
    fn a_missing_origin_is_refused_over_tls_only() {
        let empty: Vec<String> = Vec::new();
        assert!(
            !origin_allowed(&post(None, "app.example.com", true), &empty),
            "no Origin over TLS must be refused"
        );
        // Plain HTTP keeps the old behaviour so server-to-server and
        // curl callers are not locked out by an upgrade.
        assert!(
            origin_allowed(&post(None, "app.example.com", false), &empty),
            "no Origin over plain http stays allowed"
        );
    }

    /// RFC 7239 parameter names have no case.
    #[test]
    fn forwarded_proto_says_https_in_any_case() {
        for (value, https) in [
            ("proto=https;for=192.0.2.1", true),
            ("For=192.0.2.1;Proto=\"HTTPS\"", true),
            ("for=192.0.2.1;proto=http", false),
            ("for=https", false),
        ] {
            let mut h = axum::http::HeaderMap::new();
            h.insert("forwarded", value.parse().unwrap());
            assert_eq!(request_is_https(&h, false), https, "{value}");
        }
    }

    /// A wildcard entry covers a non-default port. Matching the raw
    /// authority made this a silent false negative that reads as a
    /// flaky 403.
    #[test]
    fn a_wildcard_entry_matches_a_non_default_port() {
        let trusted = vec!["https://*.example.com".to_owned()];
        for origin in [
            "https://sub.example.com:8443",
            "https://sub.example.com",
            "https://deep.sub.example.com:443",
        ] {
            assert!(
                origin_allowed(&post(Some(origin), "app.other", true), &trusted),
                "`{origin}` should match the wildcard"
            );
        }
        // Still not a free pass for a lookalike domain.
        for origin in [
            "https://sub.example.com.evil.test",
            "https://notexample.com:8443",
        ] {
            assert!(
                !origin_allowed(&post(Some(origin), "app.other", true), &trusted),
                "`{origin}` must not match the wildcard"
            );
        }
    }

    #[test]
    fn safe_method_predicate() {
        let cfg = CsrfConfig::default();
        for m in [Method::GET, Method::HEAD, Method::OPTIONS, Method::TRACE] {
            assert!(method_is_csrf_exempt(&m, &cfg), "{m}");
        }
        for m in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            assert!(!method_is_csrf_exempt(&m, &cfg), "{m}");
        }
    }

    #[test]
    fn query_method_is_csrf_exempt_by_default() {
        let query = Method::from_bytes(b"QUERY").unwrap();
        let cfg = CsrfConfig::default();
        // QUERY exempt by default (safe method, no browser CSRF vector)…
        assert!(method_is_csrf_exempt(&query, &cfg));
        // …but still not a mutating method like POST.
        assert!(!method_is_csrf_exempt(&Method::POST, &cfg));
    }

    #[test]
    fn require_csrf_on_query_opts_query_back_in() {
        let query = Method::from_bytes(b"QUERY").unwrap();
        let cfg = CsrfConfig {
            require_csrf_on_query: true,
            ..CsrfConfig::default()
        };
        assert!(!method_is_csrf_exempt(&query, &cfg));
        // Classic safe methods are unaffected by the knob.
        assert!(method_is_csrf_exempt(&Method::GET, &cfg));
    }

    #[test]
    fn exempt_prefix_matches_only_configured_paths() {
        let prefixes = vec!["/__cms__/collect".to_owned()];
        // Exact + sub-path match (prefix semantics).
        assert!(path_is_exempt("/__cms__/collect", &prefixes));
        assert!(path_is_exempt("/__cms__/collect/extra", &prefixes));
        // Unrelated paths still enforced.
        assert!(!path_is_exempt("/__cms__/other", &prefixes));
        assert!(!path_is_exempt("/forms/submit/1", &prefixes));
        assert!(!path_is_exempt("/", &prefixes));
        // Empty config exempts nothing (back-compat default).
        assert!(!path_is_exempt("/__cms__/collect", &[]));
    }

    /// A prefix matches whole path segments only.
    #[test]
    fn exempt_prefix_matches_by_segment() {
        let prefixes = vec!["/beacon".to_owned(), "/hook/".to_owned()];
        assert!(path_is_exempt("/beacon", &prefixes));
        assert!(path_is_exempt("/beacon/x", &prefixes));
        assert!(!path_is_exempt("/beacon-admin/delete", &prefixes));
        assert!(!path_is_exempt("/beaconx", &prefixes));
        assert!(path_is_exempt("/hook/a", &prefixes));
        assert!(!path_is_exempt("/hook", &prefixes));
    }

    #[test]
    fn exempt_prefix_builder_appends() {
        let cfg = CsrfConfig::default().exempt_prefix("/__cms__/collect");
        assert_eq!(cfg.exempt_prefixes, vec!["/__cms__/collect".to_owned()]);
    }

    #[test]
    fn ct_eq_matches_eq() {
        assert!(crate::crypto::internal::constant_time_compare(
            b"abc", b"abc"
        ));
        assert!(!crate::crypto::internal::constant_time_compare(
            b"abc", b"abd"
        ));
        assert!(!crate::crypto::internal::constant_time_compare(
            b"abc", b"abcd"
        ));
        assert!(crate::crypto::internal::constant_time_compare(b"", b""));
    }

    #[test]
    fn mint_token_is_base64url_no_pad() {
        let t = mint_token();
        // 32 bytes → 43 base64 chars (no padding).
        assert_eq!(t.len(), 43);
        assert!(!t.contains('='));
        assert!(URL_SAFE_NO_PAD.decode(t.as_bytes()).is_ok());
    }

    #[test]
    fn read_csrf_cookie_finds_named_pair() {
        use axum::http::Request;
        let req = Request::builder()
            .header("cookie", "session=abc; rustango_csrf=hello; theme=dark")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            read_csrf_cookie(&req, "rustango_csrf").as_deref(),
            Some("hello")
        );
        assert_eq!(read_csrf_cookie(&req, "missing").as_deref(), None);
    }

    #[test]
    fn read_csrf_cookie_returns_none_when_no_header() {
        use axum::http::Request;
        let req = Request::builder().body(Body::empty()).unwrap();
        assert_eq!(read_csrf_cookie(&req, "anything"), None);
    }

    /// The minted cookie carries `Secure` when the policy asks for it.
    /// It never did, in any tier, which put the token on the wire in
    /// plaintext.
    #[test]
    fn ensure_token_marks_the_cookie_secure_under_a_secure_policy() {
        // `SECURE_COOKIES_OVERRIDE` is a `OnceLock`, and nextest runs
        // each test in its own process, so this is ours to set. If
        // something did get there first, only assert when the policy it
        // chose is the one this test is about.
        let ours = crate::auth::signed_cookie::set_secure_cookies(true);
        if !ours && !crate::auth::signed_cookie::secure_cookies() {
            return;
        }
        let headers = axum::http::HeaderMap::new();
        let (_token, set_cookie) = ensure_token(&headers, CSRF_COOKIE);
        let cookie = set_cookie.expect("no cookie in the request, so one is minted");
        assert!(
            cookie.contains("; Secure"),
            "policy is secure, so the cookie must say so: {cookie}"
        );
    }

    /// A planted cookie that is not a minted token is replaced, not
    /// reused — it is rendered into pages, `<script>` included.
    #[test]
    fn ensure_token_replaces_a_planted_cookie() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            "rustango_csrf=</script><svg/onload=alert(1)>"
                .parse()
                .unwrap(),
        );
        let (token, set_cookie) = ensure_token(&headers, CSRF_COOKIE);
        assert!(is_minted_token(&token), "{token}");
        assert!(set_cookie.is_some(), "the planted cookie is overwritten");

        let good = mint_token();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("rustango_csrf={good}").parse().unwrap(),
        );
        assert_eq!(ensure_token(&headers, CSRF_COOKIE), (good, None));
    }

    /// `is_form_encoded` recognizes the canonical content type +
    /// the `; charset=utf-8` variant browsers sometimes append.
    /// Other types (multipart, JSON) return false.
    #[test]
    fn is_form_encoded_recognizes_canonical_and_charset_variants() {
        use axum::http::Request;
        let req = Request::builder()
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::empty())
            .unwrap();
        assert!(is_form_encoded(&req));

        let req = Request::builder()
            .header(
                "content-type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .body(Body::empty())
            .unwrap();
        assert!(is_form_encoded(&req));

        let req = Request::builder()
            .header("content-type", "multipart/form-data; boundary=---")
            .body(Body::empty())
            .unwrap();
        assert!(!is_form_encoded(&req));

        let req = Request::builder()
            .header("content-type", "application/json")
            .body(Body::empty())
            .unwrap();
        assert!(!is_form_encoded(&req));

        // No content-type header: false.
        let req = Request::builder().body(Body::empty()).unwrap();
        assert!(!is_form_encoded(&req));
    }

    /// `read_form_field` extracts the named field, percent-decoded,
    /// `+` → space.
    #[test]
    fn read_form_field_extracts_named_value() {
        let body = b"foo=bar&_csrf=tok123&other=baz";
        assert_eq!(read_form_field(body, "_csrf").as_deref(), Some("tok123"));
        assert_eq!(read_form_field(body, "foo").as_deref(), Some("bar"));
        assert_eq!(read_form_field(body, "missing"), None);
    }

    #[test]
    fn read_form_field_percent_decodes_value() {
        let body = b"_csrf=abc%2Fxyz";
        assert_eq!(read_form_field(body, "_csrf").as_deref(), Some("abc/xyz"));
    }

    /// The field parser refuses a malformed token rather than passing
    /// through a lenient decode of it.
    #[test]
    fn read_form_field_refuses_a_malformed_token() {
        assert_eq!(read_form_field(b"_csrf=ab%ZZ", "_csrf"), None);
        assert_eq!(read_form_field(b"_csrf=ab%2", "_csrf"), None);
    }

    #[test]
    fn read_form_field_treats_plus_as_space() {
        let body = b"q=hello+world";
        assert_eq!(read_form_field(body, "q").as_deref(), Some("hello world"));
    }

    #[test]
    fn read_form_field_returns_none_for_malformed_pairs() {
        // Pair without `=` sign — skipped.
        let body = b"foo&_csrf=tok";
        assert_eq!(read_form_field(body, "_csrf").as_deref(), Some("tok"));
        assert_eq!(read_form_field(body, "foo"), None);
    }

    #[test]
    fn percent_decode_rejects_malformed() {
        assert!(url_decode_strict("%2").is_none()); // truncated
        assert!(url_decode_strict("%ZZ").is_none()); // non-hex
        assert!(url_decode_strict("%+5").is_none()); // sign is not hex
        assert!(url_decode_strict("%FF").is_none()); // not UTF-8
        assert_eq!(url_decode_strict("plain").as_deref(), Some("plain"));
        assert_eq!(url_decode_strict("a%20b+c").as_deref(), Some("a b c"));
    }

    // ---- template helpers ----

    #[test]
    fn csrf_input_html_uses_form_field_constant() {
        let html = csrf_input_html("abc123");
        assert_eq!(html, r#"<input type="hidden" name="_csrf" value="abc123">"#);
        // The `name` attribute matches the middleware-expected constant.
        assert!(html.contains(&format!(r#"name="{CSRF_FORM_FIELD}""#)));
    }

    #[test]
    fn verify_form_token_matches_cookie_constant_time() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("{CSRF_COOKIE}=tok-abc123; other=x")
                .parse()
                .unwrap(),
        );
        same_origin(&mut headers);
        // Cookie present + form token equal → ok.
        assert!(verify_form_token(&headers, Some("tok-abc123")));
        // Mismatch → reject.
        assert!(!verify_form_token(&headers, Some("tok-different")));
        // Missing form token → reject.
        assert!(!verify_form_token(&headers, None));
        // Missing cookie entirely → reject.
        let mut empty = axum::http::HeaderMap::new();
        same_origin(&mut empty);
        assert!(!verify_form_token(&empty, Some("tok-abc123")));
    }

    fn same_origin(h: &mut axum::http::HeaderMap) {
        h.insert(axum::http::header::HOST, "app.example.com".parse().unwrap());
        h.insert(
            axum::http::header::ORIGIN,
            "http://app.example.com".parse().unwrap(),
        );
    }

    /// An empty cookie with an empty token is refused on
    /// every entry point: the form helper, the header and the form body.
    #[tokio::test]
    async fn an_empty_cookie_and_empty_token_are_refused() {
        use tower::ServiceExt as _;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("{CSRF_COOKIE}=").parse().unwrap(),
        );
        same_origin(&mut headers);
        let mut passed = Vec::new();
        if verify_form_token(&headers, Some("")) {
            passed.push("verify_form_token");
        }

        let app = axum::Router::new()
            .route("/save", axum::routing::post(|| async { "saved" }))
            .layer(layer());
        let send = |req: Request<Body>| app.clone().oneshot(req);
        let base = || {
            Request::builder()
                .method("POST")
                .uri("/save")
                .header("cookie", "rustango_csrf=")
        };
        let by_header = base().header("x-csrf-token", "").body(Body::empty());
        let by_form = base()
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("_csrf="));
        for (name, req) in [("header", by_header.unwrap()), ("form", by_form.unwrap())] {
            if send(req).await.unwrap().status() != StatusCode::FORBIDDEN {
                passed.push(name);
            }
        }
        assert!(passed.is_empty(), "empty tokens passed via {passed:?}");
    }

    /// API routes can refuse in JSON or their own shape; the default stays text.
    #[tokio::test]
    async fn refusals_follow_the_layer_rejection() {
        use tower::ServiceExt as _;
        let send = |layer: CsrfLayer| async move {
            let app = axum::Router::new()
                .route("/save", axum::routing::post(|| async { "saved" }))
                .layer(layer);
            let req = Request::builder().method("POST").uri("/save");
            let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            let status = res.status();
            let ct = res.headers()["content-type"].to_str().unwrap().to_owned();
            let body = axum::body::to_bytes(res.into_body(), 1 << 16)
                .await
                .unwrap();
            (status, ct, String::from_utf8(body.to_vec()).unwrap())
        };
        let (status, ct, body) = send(layer()).await;
        assert_eq!(
            (status, ct.as_str(), body.as_str()),
            (StatusCode::FORBIDDEN, "text/plain", TOKEN_REFUSED)
        );
        let (status, ct, body) = send(layer().json_rejection()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(ct.starts_with("application/json"), "{ct}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["error"], "csrf_failed");
        let custom = layer().reject_with(|f| {
            let mut r = Response::new(Body::from(format!("{f:?}")));
            *r.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
            r.headers_mut()
                .insert("content-type", HeaderValue::from_static("text/x-csrf"));
            r
        });
        assert_eq!(send(custom).await.2, "Token");
    }

    /// A matching pair from a foreign Origin is refused.
    #[test]
    fn verify_form_token_checks_origin() {
        let with = |origin: Option<&str>, proto: Option<&str>| {
            let mut h = axum::http::HeaderMap::new();
            h.insert(
                axum::http::header::COOKIE,
                format!("{CSRF_COOKIE}=tok").parse().unwrap(),
            );
            h.insert(axum::http::header::HOST, "t01.example.com".parse().unwrap());
            if let Some(o) = origin {
                h.insert(axum::http::header::ORIGIN, o.parse().unwrap());
            }
            if let Some(p) = proto {
                h.insert("x-forwarded-proto", p.parse().unwrap());
            }
            verify_form_token(&h, Some("tok"))
        };
        assert!(!with(Some("http://t02.example.com"), None));
        assert!(!with(Some("null"), None));
        assert!(with(Some("http://t01.example.com"), None));
        assert!(!with(None, None), "scheme unknown: Origin is required");
        assert!(!with(None, Some("https")), "over TLS, Origin is required");
    }

    #[test]
    fn csrf_input_html_escapes_attribute_specials() {
        // Defensive escape — base64url tokens never contain these,
        // but a user could pass in something else by accident.
        let html = csrf_input_html(r#"x"<&>'"#);
        assert!(
            !html.contains(r#"x"<&>'"#),
            "raw specials must NOT survive: {html}"
        );
        assert!(html.contains("&quot;"), "{html}");
        assert!(html.contains("&lt;"), "{html}");
        assert!(html.contains("&amp;"), "{html}");
        assert!(html.contains("&gt;"), "{html}");
        assert!(html.contains("&#x27;"), "{html}");
    }

    #[cfg(feature = "template_views")]
    #[test]
    fn stamp_into_context_stamps_both_keys_and_returns_set_cookie_on_fresh() {
        let headers = axum::http::HeaderMap::new(); // no cookie → fresh mint
        let mut ctx = tera::Context::new();
        let set_cookie = stamp_into_context(&headers, &mut ctx);

        assert!(set_cookie.is_some(), "fresh GET should return Set-Cookie");
        let token = ctx
            .get("csrf_token")
            .and_then(|v| v.as_str())
            .expect("csrf_token stamped");
        let input_html = ctx
            .get("csrf_input")
            .and_then(|v| v.as_str())
            .expect("csrf_input stamped");
        assert!(!token.is_empty(), "minted token shouldn't be empty");
        assert!(
            input_html.contains(token),
            "csrf_input should embed the token: {input_html}"
        );
    }

    #[cfg(feature = "template_views")]
    #[test]
    fn stamp_into_context_reuses_existing_cookie_no_set_cookie() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_static(
                "rustango_csrf=fixed_value-fixed_value-fixed_value-fixed_v",
            ),
        );
        let mut ctx = tera::Context::new();
        let set_cookie = stamp_into_context(&headers, &mut ctx);

        assert!(set_cookie.is_none(), "existing cookie should not re-mint");
        assert_eq!(
            ctx.get("csrf_token").and_then(|v| v.as_str()),
            Some("fixed_value-fixed_value-fixed_value-fixed_v")
        );
    }

    #[cfg(feature = "template_views")]
    #[test]
    fn csrf_input_filter_converts_token_to_html() {
        let mut tera = tera::Tera::default();
        register_csrf_filter(&mut tera);
        tera.add_raw_template("_", "{{ csrf_token | csrf_input | safe }}")
            .unwrap();

        let mut ctx = tera::Context::new();
        ctx.insert("csrf_token", "tok-abc");
        let out = tera.render("_", &ctx).unwrap();
        assert_eq!(out, r#"<input type="hidden" name="_csrf" value="tok-abc">"#);
    }

    #[cfg(feature = "template_views")]
    #[test]
    fn csrf_input_filter_passes_through_non_string_values() {
        let mut tera = tera::Tera::default();
        register_csrf_filter(&mut tera);
        // Number → filter passes through, Tera renders as the number.
        tera.add_raw_template("_", "{{ n | csrf_input }}").unwrap();
        let mut ctx = tera::Context::new();
        ctx.insert("n", &42_i64);
        assert_eq!(tera.render("_", &ctx).unwrap(), "42");
    }

    #[test]
    fn sets_cookie_spots_the_handlers_own_token() {
        let resp = axum::http::Response::builder()
            .header(axum::http::header::SET_COOKIE, "rustango_csrf=abc; Path=/")
            .body(())
            .unwrap();
        assert!(sets_cookie(&resp, "rustango_csrf"));
        assert!(!sets_cookie(&resp, "other_cookie"));
    }

    /// No CSRF cookie rides on a publicly cacheable response.
    #[tokio::test]
    async fn no_cookie_is_seeded_on_a_public_cacheable_response() {
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route(
                "/asset",
                axum::routing::get(|| async { ([("cache-control", "public, max-age=300")], "x") }),
            )
            .route("/page", axum::routing::get(|| async { "x" }))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()));
        let get = |uri: &'static str| {
            app.clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };
        assert!(get("/asset")
            .await
            .unwrap()
            .headers()
            .get("set-cookie")
            .is_none());
        assert!(get("/page")
            .await
            .unwrap()
            .headers()
            .get("set-cookie")
            .is_some());
    }

    /// A large form (a long text field) is not refused for its
    /// size when it carries a valid token.
    #[tokio::test]
    async fn a_large_form_with_a_valid_token_passes() {
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route("/save", axum::routing::post(|| async { "saved" }))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()));
        let body = format!("_csrf=tok&text={}", "a".repeat(200 * 1024));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/save")
                    .header("cookie", "rustango_csrf=tok")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A body limit raised above 2 MiB raises the form buffer too.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn a_form_over_2_mib_passes_under_a_raised_body_limit() {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route("/save", axum::routing::post(form_handler))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
            .body_limit(BodyLimitLayer::new(8 * 1024 * 1024));
        let body = format!("_csrf=tok&text={}", "a".repeat(3 * 1024 * 1024));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/save")
                    .header("cookie", "rustango_csrf=tok")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[cfg(feature = "_http_layers")]
    async fn form_handler(
        axum::Form(f): axum::Form<std::collections::HashMap<String, String>>,
    ) -> String {
        f.get("text").map_or(0, String::len).to_string()
    }

    /// A streamed form body (no `Content-Length`) that counts the bytes read from it.
    #[cfg(feature = "_http_layers")]
    struct Counted {
        data: axum::body::Bytes,
        frame: usize,
        read: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(feature = "_http_layers")]
    impl http_body::Body for Counted {
        type Data = axum::body::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            if self.data.is_empty() {
                return std::task::Poll::Ready(None);
            }
            let n = self.frame.min(self.data.len());
            let chunk = self.data.split_to(n);
            self.read.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
            std::task::Poll::Ready(Some(Ok(http_body::Frame::data(chunk))))
        }
    }

    /// A tokened form POST of `len` bytes sent in `frame`-byte chunks.
    #[cfg(feature = "_http_layers")]
    fn counted_form(
        len: usize,
        frame: usize,
    ) -> (Request<Body>, Arc<std::sync::atomic::AtomicUsize>) {
        let head = "_csrf=tok&text=";
        let body = format!("{head}{}", "a".repeat(len - head.len()));
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let body = Body::new(Counted {
            data: body.into(),
            frame,
            read: Arc::clone(&read),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/save")
            .header("cookie", "rustango_csrf=tok")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .unwrap();
        (req, read)
    }

    /// A stricter `DefaultBodyLimit` outside a raised body limit wins, and
    /// CSRF reads no more of the form than it.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn a_stricter_outer_default_limit_caps_the_csrf_read() {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route("/save", axum::routing::post(form_handler))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
            .body_limit(BodyLimitLayer::new(8 << 20))
            .layer(axum::extract::DefaultBodyLimit::max(1 << 20));
        let (req, read) = counted_form(3 << 20, 64 << 10);
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let read = read.load(std::sync::atomic::Ordering::SeqCst);
        assert!(read <= (1 << 20) + (64 << 10), "CSRF read {read} bytes");
    }

    /// With every limit disabled outside, CSRF still stops at 2 MiB.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn a_disabled_outer_limit_keeps_the_2_mib_csrf_cap() {
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route("/save", axum::routing::post(form_handler))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
            .layer(axum::extract::DefaultBodyLimit::disable());
        let (req, read) = counted_form(3 << 20, 64 << 10);
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let read = read.load(std::sync::atomic::Ordering::SeqCst);
        assert!(read <= (2 << 20) + (64 << 10), "CSRF read {read} bytes");
    }

    /// Nested body limits keep the smaller cap: the form gets 413, not a CSRF 403.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn nested_body_limits_keep_the_smaller_cap() {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route("/save", axum::routing::post(form_handler))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
            .body_limit(BodyLimitLayer::new(8 << 10))
            .body_limit(BodyLimitLayer::new(1 << 10));
        let (req, read) = counted_form(4 << 10, 256);
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let read = read.load(std::sync::atomic::Ordering::SeqCst);
        assert!(read <= (1 << 10) + 256, "CSRF read {read} bytes");
        // Under both caps the form reaches the handler.
        let (req, _) = counted_form(1 << 10, 256);
        let app = axum::Router::new()
            .route("/save", axum::routing::post(form_handler))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
            .body_limit(BodyLimitLayer::new(8 << 10))
            .body_limit(BodyLimitLayer::new(1 << 10));
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    }

    /// A browser upload form: `parts` in order, then a file of `file` bytes.
    fn upload(parts: &[(&str, &str)], file: usize) -> String {
        let mut body = String::new();
        for (name, value) in parts {
            body += &format!(
                "--XX\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            );
        }
        body + "--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.csv\"\r\n\r\n"
            + &"a".repeat(file)
            + "\r\n--XX--\r\n"
    }

    /// Post `body` as multipart; the handler echoes the body it got.
    async fn post_upload(body: impl Into<Body>) -> (StatusCode, axum::body::Bytes) {
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route(
                "/save",
                axum::routing::post(|b: axum::body::Bytes| async move { b }),
            )
            .layer(axum::extract::DefaultBodyLimit::max(8 << 20))
            .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()));
        let req = Request::builder()
            .method("POST")
            .uri("/save")
            .header("cookie", "rustango_csrf=tok")
            .header("content-type", "multipart/form-data; boundary=XX")
            .body(body.into())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, body)
    }

    /// An upload form needs no JavaScript, and the handler gets every byte.
    #[tokio::test]
    async fn an_upload_form_passes_with_its_csrf_field() {
        let form = upload(&[("title", "x"), ("_csrf", "tok")], 3 << 20);
        let (status, got) = post_upload(form.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(got == form, "the handler got another body");
        // In small pieces, as a socket delivers it.
        let pieces: Vec<Result<Vec<u8>, Infallible>> = form
            .as_bytes()
            .chunks(1000)
            .map(|c| Ok(c.to_vec()))
            .collect();
        let body = Body::from_stream(futures_util::stream::iter(pieces));
        let (status, got) = post_upload(body).await;
        assert_eq!(status, StatusCode::OK);
        assert!(got == form, "the handler got another body");
    }

    #[tokio::test]
    async fn an_upload_form_without_the_right_token_is_refused() {
        for form in [
            upload(&[], 10),
            upload(&[("_csrf", "")], 10),
            upload(&[("_csrf", "bad")], 10),
            upload(&[("_csrf", "bad"), ("_csrf", "tok")], 10),
            // A file, or text inside one, is no token.
            upload(&[("_csrf\"; filename=\"t", "tok")], 10),
            upload(&[], 10).replace("aaaa", "_csrf=tok"),
            // Cut off inside the token.
            upload(&[("_csrf", "tok")], 10)[..60].to_owned(),
            // Past what the layer reads.
            upload(&[("pad", &"a".repeat(65 << 10)), ("_csrf", "tok")], 10),
        ] {
            let (status, _) = post_upload(form.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{:.200}", form);
        }
    }

    /// The token check reads the start of an upload, never the whole file.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn an_upload_is_not_buffered_by_the_token_check() {
        use tower::ServiceExt as _;
        for (token, want) in [("tok", StatusCode::OK), ("bad", StatusCode::FORBIDDEN)] {
            let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let body = Body::new(Counted {
                data: upload(&[("_csrf", token)], 3 << 20).into(),
                frame: 8 << 10,
                read: Arc::clone(&read),
            });
            let app = axum::Router::new()
                .route("/save", axum::routing::post(|| async { "unread" }))
                .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
                .layer(axum::extract::DefaultBodyLimit::disable());
            let req = Request::builder()
                .method("POST")
                .uri("/save")
                .header("cookie", "rustango_csrf=tok")
                .header("content-type", "multipart/form-data; boundary=XX")
                .body(body)
                .unwrap();
            assert_eq!(app.oneshot(req).await.unwrap().status(), want);
            let read = read.load(std::sync::atomic::Ordering::SeqCst);
            assert!(read <= 72 << 10, "CSRF read {read} bytes");
        }
    }

    /// An upload over the body limit gets 413, not a CSRF 403, whether the
    /// token check or the handler reads past it.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn an_upload_over_the_body_limit_is_a_413() {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
        use tower::ServiceExt as _;
        for cap in [1 << 10, 100 << 10] {
            let app = axum::Router::new()
                .route(
                    "/save",
                    axum::routing::post(|_: axum::body::Bytes| async { "saved" }),
                )
                .layer(with_config(CsrfConfig::default().allow_insecure_for_dev()))
                .body_limit(BodyLimitLayer::new(cap));
            let body = Body::new(Counted {
                data: upload(&[("_csrf", "tok")], 300 << 10).into(),
                frame: 256,
                read: Arc::default(),
            });
            let req = Request::builder()
                .method("POST")
                .uri("/save")
                .header("cookie", "rustango_csrf=tok")
                .header("content-type", "multipart/form-data; boundary=XX")
                .body(body)
                .unwrap();
            let status = app.oneshot(req).await.unwrap().status();
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "cap {cap}");
        }
    }

    #[test]
    fn sets_cookie_is_false_when_the_response_sets_none() {
        let resp = axum::http::Response::builder().body(()).unwrap();
        assert!(!sets_cookie(&resp, "rustango_csrf"));
    }

    #[test]
    fn sets_cookie_ignores_a_different_cookie_with_a_similar_prefix() {
        // `rustango_csrf_other=` must not count as `rustango_csrf`.
        let resp = axum::http::Response::builder()
            .header(axum::http::header::SET_COOKIE, "rustango_csrf_other=abc")
            .header(axum::http::header::SET_COOKIE, "session=xyz; HttpOnly")
            .body(())
            .unwrap();
        assert!(!sets_cookie(&resp, "rustango_csrf"));
    }

    /// IPv6 authorities compare whole addresses, not `[`.
    #[test]
    fn wildcard_compares_ipv6_addresses() {
        assert!(!wildcard_matches("[::1]:8443", "[::2]"));
        assert!(wildcard_matches("[::1]:8443", "[::1]"));
    }

    /// A page behind the CSRF layer accepts the origins the layer trusts.
    #[cfg(feature = "admin")]
    #[test]
    fn a_form_token_under_the_layer_honours_trusted_origins() {
        use axum::http::header::COOKIE;
        let mut req = post(Some("https://front.example"), "app.example.com", true);
        req.headers_mut()
            .insert(COOKIE, "rustango_csrf=t".parse().unwrap());
        let (parts, ()) = req.map(|_| ()).into_parts();
        let ok = |trusted: &[&str]| {
            let mut ext = axum::http::Extensions::new();
            ext.insert(ActiveCsrf {
                cfg: Arc::new(CsrfConfig {
                    trusted_origins: trusted.iter().map(|o| (*o).to_owned()).collect(),
                    ..CsrfConfig::default()
                }),
                secure_from: SecureFrom::Config,
                checked: true,
            });
            verify_form_token_under_layer((&parts.uri, &parts.headers), &ext, Some("t"))
        };
        assert!(ok(&["https://front.example"]));
        assert!(!ok(&["https://other.example"]));
    }
}
