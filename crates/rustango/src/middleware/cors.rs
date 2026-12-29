//! CORS middleware — Cross-Origin Resource Sharing for axum routers.
//!
//! Adds the standard CORS response headers and handles `OPTIONS` preflight
//! requests automatically.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::cors::CorsLayer;
//! use axum::Router;
//!
//! let app = Router::new()
//!     .route("/api/posts", axum::routing::get(list_posts))
//!     .layer(CorsLayer::permissive()); // allow any origin (dev only)
//! ```
//!
//! ## Production config
//!
//! ```ignore
//! use rustango::middleware::cors::CorsLayer;
//! use std::time::Duration;
//!
//! let cors = CorsLayer::new()
//!     .allow_origins(vec!["https://app.example.com", "https://admin.example.com"])
//!     .allow_methods(vec!["GET", "POST", "PUT", "PATCH", "DELETE", "QUERY"])
//!     .allow_headers(vec!["content-type", "authorization"])
//!     .allow_credentials(true)
//!     .max_age(Duration::from_secs(3600));
//!
//! let app = Router::new()
//!     .route("/api/posts", axum::routing::post(create_post))
//!     .layer(cors);
//! ```

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{
    HeaderValue, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
    ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS, ORIGIN,
};
use axum::http::{Method, Request, Response, StatusCode};
use axum::Router;

use crate::middleware::after::After;
use crate::middleware::gate::GateFuture;

/// Request headers the framework reads: bodies, auth, HMAC, idempotency, preconditions.
#[cfg(feature = "config")]
const FRAMEWORK_REQUEST_HEADERS: [&str; 6] = [
    "Content-Type",
    "Authorization",
    "X-Date",
    "Idempotency-Key",
    "If-Match",
    "If-None-Match",
];

/// Response headers the framework sets that a browser client needs to read.
const FRAMEWORK_RESPONSE_HEADERS: [&str; 5] = [
    "Retry-After",
    "Idempotent-Replayed",
    "ETag",
    "Location",
    "Link",
];

/// Origin matching policy.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum AllowOrigin {
    /// Accept any origin. Sends `Access-Control-Allow-Origin: *`.
    Any,
    /// Allow only origins in this list (case-insensitive exact match).
    List(Arc<Vec<String>>),
}

/// Builder for the CORS axum layer.
#[derive(Clone)]
pub struct CorsLayer {
    allow_origin: AllowOrigin,
    allow_methods: Vec<String>,
    allow_headers: Vec<String>,
    expose_headers: Vec<String>,
    allow_credentials: bool,
    max_age: Option<Duration>,
}

impl Default for CorsLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl CorsLayer {
    /// Empty layer: no origin is allowed. Add some with
    /// `allow_origins` or `allow_any_origin`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            allow_origin: AllowOrigin::List(Arc::new(Vec::new())),
            allow_methods: Vec::new(),
            allow_headers: Vec::new(),
            expose_headers: Vec::new(),
            allow_credentials: false,
            max_age: None,
        }
    }

    /// Development config: any origin, plus the common methods and
    /// headers. **Do not use it in production.**
    #[must_use]
    pub fn permissive() -> Self {
        Self {
            allow_origin: AllowOrigin::Any,
            allow_methods: vec![
                "GET".into(),
                "POST".into(),
                "PUT".into(),
                "PATCH".into(),
                "DELETE".into(),
                "HEAD".into(),
                "OPTIONS".into(),
                // QUERY is never CORS-safelisted, so it always needs a
                // preflight and must be listed here.
                "QUERY".into(),
            ],
            allow_headers: vec!["*".into()],
            expose_headers: FRAMEWORK_RESPONSE_HEADERS.map(Into::into).to_vec(),
            allow_credentials: false,
            max_age: Some(Duration::from_secs(3600)),
        }
    }

    /// Allow these origins (case-insensitive exact match).
    #[must_use]
    pub fn allow_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allow_origin =
            AllowOrigin::List(Arc::new(origins.into_iter().map(Into::into).collect()));
        self
    }

    /// Allow any origin.
    ///
    /// This logs an error if credentials are already on. Browsers reject `*`
    /// together with credentials. For credentialed CORS, list the
    /// origins with `.allow_origins([...])` instead.
    #[must_use]
    pub fn allow_any_origin(mut self) -> Self {
        self.allow_origin = AllowOrigin::Any;
        if self.allow_credentials {
            log_credentials_with_any_origin();
        }
        self
    }

    /// Build the layer from a [`crate::config::SecuritySettings`]
    /// section:
    ///
    /// - `cors_allowed_origins` empty gives `None`. CORS is opt-in,
    ///   so an empty list means "do not mount the layer", which is
    ///   not the same as "allow no origin".
    /// - A list holding `"*"` gives [`Self::permissive`].
    /// - Named origins give an allowlist plus the methods and
    ///   headers most APIs need. For tighter control, build the
    ///   layer yourself.
    /// - `cors_allowed_headers` / `cors_expose_headers` add to the
    ///   framework's lists; `cors_allow_credentials` sets credentials.
    ///
    /// ```no_run
    /// # use rustango::middleware::cors::{CorsLayer, CorsRouterExt};
    /// # fn wire(mut app: axum::Router) -> Result<axum::Router, Box<dyn std::error::Error>> {
    /// let cfg = rustango::config::Settings::load_from_env()?;
    /// if let Some(layer) = CorsLayer::from_settings(&cfg.security) {
    ///     app = app.cors(layer);
    /// }
    /// # Ok(app) }
    /// ```
    #[cfg(feature = "config")]
    #[must_use]
    pub fn from_settings(s: &crate::config::SecuritySettings) -> Option<Self> {
        if s.cors_allowed_origins.is_empty() {
            return None;
        }
        let any_origin = s.cors_allowed_origins.iter().any(|o| o == "*");
        let mut credentials = s.cors_allow_credentials.unwrap_or(false);
        if credentials && any_origin {
            // Browsers refuse `*` with credentials, so they could never work.
            log_credentials_with_any_origin();
            credentials = false;
        }
        let layer = if any_origin {
            Self::permissive()
        } else {
            Self::new()
                .allow_origins(s.cors_allowed_origins.iter().cloned())
                .allow_methods([
                    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "QUERY",
                ])
                .allow_headers(FRAMEWORK_REQUEST_HEADERS)
                .expose_headers(FRAMEWORK_RESPONSE_HEADERS)
                .max_age(Duration::from_secs(3600))
        };
        let merge = |base: Vec<String>, extra: &[String]| -> Vec<String> {
            let mut out = base;
            for h in extra {
                // With credentials a browser reads `*` as a header named `*`.
                if credentials && h == "*" {
                    tracing::warn!(
                        target: "rustango::cors",
                        "`*` in cors_allowed_headers / cors_expose_headers is not a wildcard \
                         with cors_allow_credentials; it is ignored, so list the headers"
                    );
                    continue;
                }
                if !out.iter().any(|b| b == "*" || b.eq_ignore_ascii_case(h)) {
                    out.push(h.clone());
                }
            }
            out
        };
        let allow = merge(layer.allow_headers.clone(), &s.cors_allowed_headers);
        let expose = merge(layer.expose_headers.clone(), &s.cors_expose_headers);
        Some(
            layer
                .allow_headers(allow)
                .expose_headers(expose)
                .allow_credentials(credentials),
        )
    }

    /// Allowed methods sent in preflight responses.
    #[must_use]
    pub fn allow_methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allow_methods = methods.into_iter().map(Into::into).collect();
        self
    }

    /// Allowed request headers sent in preflight responses.
    #[must_use]
    pub fn allow_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allow_headers = headers.into_iter().map(Into::into).collect();
        self
    }

    /// Response headers exposed to the browser.
    #[must_use]
    pub fn expose_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.expose_headers = headers.into_iter().map(Into::into).collect();
        self
    }

    /// Set `Access-Control-Allow-Credentials: true`.
    ///
    /// **Do not combine this with `allow_any_origin()`.** Browsers
    /// reject `*` together with credentials, so those requests fail.
    /// List your origins instead. This method logs an error if the
    /// layer already allows any origin, so the mistake shows up in the
    /// logs and not only as a failed request.
    #[must_use]
    pub fn allow_credentials(mut self, yes: bool) -> Self {
        self.allow_credentials = yes;
        if yes && matches!(self.allow_origin, AllowOrigin::Any) {
            log_credentials_with_any_origin();
        }
        self
    }

    /// Browser preflight cache duration.
    #[must_use]
    pub fn max_age(mut self, dur: Duration) -> Self {
        self.max_age = Some(dur);
        self
    }

    /// Resolve the `Access-Control-Allow-Origin` value for a given request `Origin`.
    /// Returns `None` when the origin should be rejected.
    fn resolve_origin<'a>(&self, request_origin: Option<&'a str>) -> Option<&'a str> {
        match (&self.allow_origin, request_origin) {
            // Never echo a concrete origin while credentials are on.
            //
            // A browser refuses `Access-Control-Allow-Origin: *` with
            // credentials, but it accepts an echoed concrete origin.
            // So echoing here would turn "any origin" into "every
            // origin, with cookies", readable by any site the victim
            // visits. Answer `*` and let the browser block it.
            (AllowOrigin::Any, _) if self.allow_credentials => Some("*"),
            (AllowOrigin::Any, Some(o)) => Some(o),
            (AllowOrigin::Any, None) => Some("*"),
            (AllowOrigin::List(list), Some(o)) => {
                list.iter().any(|a| a.eq_ignore_ascii_case(o)).then_some(o)
            }
            (AllowOrigin::List(_), None) => None,
        }
    }
}

/// Any origin with credentials answers `*`, which browsers refuse.
fn log_credentials_with_any_origin() {
    tracing::error!(
        target: "rustango::cors",
        "CORS allows any origin with credentials: the layer answers `*`, which browsers \
         refuse for credentialed requests, so they all fail; list the origins instead"
    );
}

/// Extension trait that adds `.layer(CorsLayer)` ergonomics to `Router`.
pub trait CorsRouterExt {
    /// Apply this CORS configuration to all routes in this router.
    #[must_use]
    fn cors(self, layer: CorsLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> CorsRouterExt for Router<S> {
    fn cors(self, layer: CorsLayer) -> Self {
        self.layer(AnswerCors::from(layer))
    }
}

/// The tower layer behind [`CorsRouterExt::cors`].
#[derive(Clone)]
pub(crate) struct AnswerCors(Arc<Answer>);

impl From<CorsLayer> for AnswerCors {
    fn from(cfg: CorsLayer) -> Self {
        Self(Arc::new(Answer::new(cfg)))
    }
}

impl<S> tower::Layer<S> for AnswerCors {
    type Service = CorsService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        CorsService {
            inner,
            answer: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CorsService<S> {
    inner: S,
    answer: Arc<Answer>,
}

/// What the response side needs: the layer and the request's `Origin`.
type Seen = (Arc<Answer>, Option<HeaderValue>);

impl<S> tower::Service<Request<Body>> for CorsService<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = GateFuture<After<S::Future, Seen, Response<Body>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let origin = req.headers().get(ORIGIN);
        // Preflight: answered here, the handler never sees it.
        if req.method() == Method::OPTIONS && origin.is_some() {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            let asked = req.headers().get(ACCESS_CONTROL_REQUEST_HEADERS);
            self.answer.attach(origin, asked, &mut response);
            return GateFuture::Answered {
                answer: Some(response),
            };
        }
        let seen = (self.answer.clone(), origin.cloned());
        GateFuture::Passed {
            fut: After::new(self.inner.call(req), seen, |(answer, origin), response| {
                answer.attach(origin.as_ref(), None, response);
            }),
        }
    }
}

/// A [`CorsLayer`] with its header values built once, not per response.
pub(crate) struct Answer {
    cfg: CorsLayer,
    methods: Option<HeaderValue>,
    headers: Option<HeaderValue>,
    expose: Option<HeaderValue>,
    max_age: Option<HeaderValue>,
}

impl Answer {
    fn new(cfg: CorsLayer) -> Self {
        let joined = |list: &[String]| {
            (!list.is_empty())
                .then(|| HeaderValue::from_str(&list.join(", ")).ok())
                .flatten()
        };
        Self {
            methods: joined(&cfg.allow_methods),
            headers: joined(&cfg.allow_headers),
            expose: joined(&cfg.expose_headers),
            max_age: cfg.max_age.map(|age| HeaderValue::from(age.as_secs())),
            cfg,
        }
    }

    fn attach(
        &self,
        request_origin: Option<&HeaderValue>,
        request_headers: Option<&HeaderValue>,
        response: &mut Response<Body>,
    ) {
        let cfg = &self.cfg;
        let headers = response.headers_mut();
        // One table growth for all of them.
        headers.reserve(8);
        // The answer depends on Origin unless it is always `*`, refusals
        // included, so a shared cache must key on it.
        let always_wildcard = matches!(cfg.allow_origin, AllowOrigin::Any) && cfg.allow_credentials;
        if !always_wildcard {
            crate::http::vary::add_vary(headers, "Origin");
        }
        let origin = request_origin.and_then(|v| Some((v, v.to_str().ok()?)));
        let Some(allowed) = cfg.resolve_origin(origin.map(|(_, o)| o)) else {
            return;
        };
        let value = match origin {
            Some((v, o)) if o == allowed => v.clone(),
            _ => HeaderValue::from_static("*"),
        };
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);

        let mut set = |name, value: &Option<HeaderValue>| {
            if let Some(v) = value {
                headers.insert(name, v.clone());
            }
        };
        set(ACCESS_CONTROL_ALLOW_METHODS, &self.methods);
        set(ACCESS_CONTROL_ALLOW_HEADERS, &self.headers);
        set(ACCESS_CONTROL_EXPOSE_HEADERS, &self.expose);
        set(ACCESS_CONTROL_MAX_AGE, &self.max_age);

        // No list: echo what the preflight asked for. That answer depends on
        // the request, so a cache must key on it.
        if let Some(asked) = request_headers.filter(|v| v.to_str().is_ok()) {
            if cfg.allow_headers.is_empty() {
                crate::http::vary::add_vary(headers, "Access-Control-Request-Headers");
                crate::http::vary::add_vary(headers, "Access-Control-Request-Method");
                headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, asked.clone());
            }
        }

        // Never send credentials next to a wildcard: no browser honours
        // that pair. The build-time warning tells the operator instead.
        if cfg.allow_credentials && allowed != "*" {
            headers.insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attach_cors_headers(
        cfg: &CorsLayer,
        origin: Option<&str>,
        asked: Option<&str>,
        res: &mut Response<Body>,
    ) {
        let value = |v: &str| HeaderValue::from_str(v).unwrap();
        let (origin, asked) = (origin.map(value), asked.map(value));
        Answer::new(cfg.clone()).attach(origin.as_ref(), asked.as_ref(), res);
    }

    #[test]
    fn resolve_any_with_origin() {
        let l = CorsLayer::new().allow_any_origin();
        assert_eq!(
            l.resolve_origin(Some("https://x.com")),
            Some("https://x.com")
        );
    }

    #[test]
    fn resolve_any_without_origin_returns_wildcard() {
        let l = CorsLayer::new().allow_any_origin();
        assert_eq!(l.resolve_origin(None), Some("*"));
    }

    /// The credentialed wildcard hole. Echoing the request origin is
    /// safe without credentials, and lets any site read any response
    /// with them, because browsers reject `*` plus credentials but
    /// accept an echoed concrete origin. Both halves are pinned here.
    #[test]
    fn any_origin_never_echoes_while_credentials_are_on() {
        let evil = "https://evil.example";

        let safe = CorsLayer::new().allow_any_origin();
        assert_eq!(
            safe.resolve_origin(Some(evil)),
            Some(evil),
            "without credentials, echoing is fine and stays"
        );

        let holed = CorsLayer::new().allow_any_origin().allow_credentials(true);
        assert_eq!(
            holed.resolve_origin(Some(evil)),
            Some("*"),
            "with credentials the origin must NOT be echoed — a reflected \
             concrete origin is what browsers accept, and is the hole"
        );
    }

    /// The other half: `*` and `Access-Control-Allow-Credentials: true` must
    /// never ship together, whatever the origin resolved to.
    #[test]
    fn wildcard_response_carries_no_credentials_header() {
        let cfg = CorsLayer::new().allow_any_origin().allow_credentials(true);
        let mut res = Response::new(Body::empty());
        attach_cors_headers(&cfg, Some("https://evil.example"), None, &mut res);

        let h = res.headers();
        assert_eq!(
            h.get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .map(|v| v.to_str().unwrap()),
            Some("*")
        );
        assert!(
            h.get(ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(),
            "a wildcard response must not claim credentials: got {:?}",
            h.get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );
    }

    /// A refused origin and an echoed Any-mode origin both vary by
    /// `Origin`; only the always-`*` policy does not.
    #[test]
    fn vary_origin_is_sent_unless_the_answer_is_always_star() {
        let vary = |cfg: &CorsLayer, origin: Option<&str>| {
            let mut res = Response::new(Body::empty());
            attach_cors_headers(cfg, origin, None, &mut res);
            res.headers()
                .get(axum::http::header::VARY)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        let list = CorsLayer::new().allow_origins(vec!["https://app.example.com"]);
        assert_eq!(
            vary(&list, Some("https://evil.example")).as_deref(),
            Some("Origin")
        );
        assert_eq!(vary(&list, None).as_deref(), Some("Origin"));
        let any = CorsLayer::new().allow_any_origin();
        assert_eq!(
            vary(&any, Some("https://x.example")).as_deref(),
            Some("Origin")
        );
        assert_eq!(vary(&any, None).as_deref(), Some("Origin"));
        let star = CorsLayer::new().allow_any_origin().allow_credentials(true);
        assert_eq!(vary(&star, Some("https://x.example")), None);

        // A preflight that echoes the requested headers varies on them too.
        let mut res = Response::new(Body::empty());
        attach_cors_headers(
            &list,
            Some("https://app.example.com"),
            Some("X-Custom"),
            &mut res,
        );
        assert_eq!(res.headers()[ACCESS_CONTROL_ALLOW_HEADERS], "X-Custom");
        assert_eq!(
            res.headers()[axum::http::header::VARY],
            "Origin, Access-Control-Request-Headers, Access-Control-Request-Method"
        );
    }

    /// An allowlist is the supported way to do credentialed CORS, so
    /// it must keep working.
    #[test]
    fn allowlisted_origin_still_gets_credentials() {
        let cfg = CorsLayer::new()
            .allow_origins(vec!["https://app.example.com"])
            .allow_credentials(true);
        let mut res = Response::new(Body::empty());
        attach_cors_headers(&cfg, Some("https://app.example.com"), None, &mut res);

        let h = res.headers();
        assert_eq!(
            h.get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .map(|v| v.to_str().unwrap()),
            Some("https://app.example.com")
        );
        assert_eq!(
            h.get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .map(|v| v.to_str().unwrap()),
            Some("true")
        );
    }

    #[test]
    fn resolve_list_match() {
        let l = CorsLayer::new().allow_origins(vec!["https://app.example.com"]);
        assert_eq!(
            l.resolve_origin(Some("https://app.example.com")),
            Some("https://app.example.com")
        );
    }

    #[test]
    fn resolve_list_case_insensitive() {
        let l = CorsLayer::new().allow_origins(vec!["https://APP.example.com"]);
        assert_eq!(
            l.resolve_origin(Some("https://app.example.com")),
            Some("https://app.example.com")
        );
    }

    #[test]
    fn resolve_list_miss_returns_none() {
        let l = CorsLayer::new().allow_origins(vec!["https://other.com"]);
        assert_eq!(l.resolve_origin(Some("https://x.com")), None);
    }

    #[test]
    fn resolve_empty_list_rejects_all() {
        let l = CorsLayer::new();
        assert_eq!(l.resolve_origin(Some("https://x.com")), None);
    }

    #[test]
    fn permissive_allows_any() {
        let l = CorsLayer::permissive();
        assert!(l.resolve_origin(Some("https://anywhere.test")).is_some());
    }

    #[test]
    fn permissive_advertises_query_method() {
        // QUERY always needs a preflight, so it must appear in
        // Access-Control-Allow-Methods.
        let l = CorsLayer::permissive();
        assert!(
            l.allow_methods.iter().any(|m| m == "QUERY"),
            "permissive CORS must allow QUERY: {:?}",
            l.allow_methods
        );
    }

    // ---- from_settings ----

    /// An empty `cors_allowed_origins` gives `None`, so the layer is
    /// not mounted. That differs from "allow no origin", which would
    /// reject every preflight.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_empty_returns_none() {
        let s = crate::config::SecuritySettings::default();
        assert!(CorsLayer::from_settings(&s).is_none());
    }

    /// Wildcard `"*"` maps to the permissive preset.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_wildcard_returns_permissive() {
        let mut s = crate::config::SecuritySettings::default();
        s.cors_allowed_origins = vec!["*".into()];
        let layer = CorsLayer::from_settings(&s).expect("Some");
        assert!(layer.resolve_origin(Some("https://random.test")).is_some());
    }

    /// Named origins build an allowlist and anything else is
    /// rejected. Methods, headers and max-age get useful defaults.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_specific_origins_build_allowlist() {
        let mut s = crate::config::SecuritySettings::default();
        s.cors_allowed_origins = vec!["https://app.example.com".into()];
        let layer = CorsLayer::from_settings(&s).expect("Some");
        assert!(layer
            .resolve_origin(Some("https://app.example.com"))
            .is_some());
        assert!(layer
            .resolve_origin(Some("https://other.example.com"))
            .is_none());
    }

    /// `[security]` CORS headers and credentials add to the framework's lists.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_merges_configured_headers_and_credentials() {
        let mut s = crate::config::SecuritySettings::default();
        s.cors_allowed_origins = vec!["https://app.example.com".into()];
        s.cors_allowed_headers = vec!["X-Tenant".into(), "authorization".into()];
        s.cors_expose_headers = vec!["X-Total-Count".into()];
        s.cors_allow_credentials = Some(true);
        let layer = CorsLayer::from_settings(&s).expect("Some");
        let mut resp = Response::new(Body::empty());
        attach_cors_headers(&layer, Some("https://app.example.com"), None, &mut resp);
        let header = |name| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        let allowed = header(ACCESS_CONTROL_ALLOW_HEADERS);
        assert!(
            allowed.contains("x-tenant") && allowed.contains("idempotency-key"),
            "{allowed}"
        );
        assert_eq!(allowed.matches("authorization").count(), 1, "{allowed}");
        let exposed = header(ACCESS_CONTROL_EXPOSE_HEADERS);
        assert!(
            exposed.contains("x-total-count") && exposed.contains("etag"),
            "{exposed}"
        );
        assert_eq!(header(ACCESS_CONTROL_ALLOW_CREDENTIALS), "true");
    }

    /// `*` origins never turn credentials on: browsers refuse that pair.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_refuses_credentials_with_any_origin() {
        let mut s = crate::config::SecuritySettings::default();
        s.cors_allowed_origins = vec!["*".into()];
        s.cors_allow_credentials = Some(true);
        let layer = CorsLayer::from_settings(&s).expect("Some");
        assert!(!layer.allow_credentials);
    }

    /// With credentials a configured `*` header is dropped, not sent as a
    /// header named `*`, and the headers after it still count.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_drops_a_star_header_with_credentials() {
        let mut s = crate::config::SecuritySettings::default();
        s.cors_allowed_origins = vec!["https://app.example.com".into()];
        s.cors_allowed_headers = vec!["*".into(), "X-Tenant".into()];
        s.cors_expose_headers = vec!["*".into(), "X-Total-Count".into()];
        s.cors_allow_credentials = Some(true);
        let layer = CorsLayer::from_settings(&s).expect("Some");
        for list in [&layer.allow_headers, &layer.expose_headers] {
            assert!(!list.iter().any(|h| h == "*"), "{list:?}");
        }
        assert!(layer.allow_headers.iter().any(|h| h == "X-Tenant"));
        assert!(layer.expose_headers.iter().any(|h| h == "X-Total-Count"));
    }

    /// A browser client can send the idempotency and HMAC headers, and
    /// read the headers the framework answers with.
    #[cfg(feature = "config")]
    #[test]
    fn from_settings_covers_the_framework_headers() {
        for origin in ["https://app.example.com", "*"] {
            let mut s = crate::config::SecuritySettings::default();
            s.cors_allowed_origins = vec![origin.into()];
            let layer = CorsLayer::from_settings(&s).expect("Some");
            let mut resp = Response::new(Body::empty());
            attach_cors_headers(&layer, Some("https://app.example.com"), None, &mut resp);
            let header = |name| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase()
            };
            let exposed = header(ACCESS_CONTROL_EXPOSE_HEADERS);
            for h in ["retry-after", "idempotent-replayed", "etag", "location"] {
                assert!(exposed.contains(h), "{origin}: {h} not exposed: {exposed}");
            }
            if origin != "*" {
                let allowed = header(ACCESS_CONTROL_ALLOW_HEADERS);
                for h in ["idempotency-key", "if-match", "x-date", "authorization"] {
                    assert!(allowed.contains(h), "{h} not allowed: {allowed}");
                }
            }
        }
    }
}
