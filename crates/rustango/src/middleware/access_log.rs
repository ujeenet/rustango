//! HTTP access log middleware — emit one tracing event per request.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt};
//!
//! let app = Router::new()
//!     .route("/api/posts", get(list_posts))
//!     .access_log(AccessLogLayer::default());
//! ```
//!
//! Emits one `tracing::info!` event per completed request:
//!
//! ```text
//! INFO http.request.method=GET url.path=/api/posts url.query=page=2
//!      http.response.status_code=200 duration_ms=12 client.address=192.0.2.1 tenant=acme
//! ```
//!
//! Field names follow the OpenTelemetry HTTP semantic conventions, the
//! same ones [`crate::middleware::tracing_layer`] uses, so an app running both
//! layers logs one request under one schema. `url.path` holds the path
//! alone and `url.query` the query, kept apart so a collector grouping
//! by `url.path` does not see one bucket per query string.
//!
//! Query values are redacted before they are logged. Never add a
//! credential-bearing parameter to a log line by hand.
//!
//! Filter via tracing-subscriber's env-filter (e.g. `RUST_LOG=rustango::access_log=info`).
//!
//! `tenant` is the tenant the request resolved to, or `-` when none
//! did: an apex or operator-console request, or a single-tenant app.
//! [`TenantField`] switches it to the org id, or off. See
//! [`crate::middleware::tenant_log`] for how the identity leaves the handler.
//!
//! [`TenantField`]: crate::middleware::access_log::TenantField

use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::Response;
use axum::Router;

/// Configuration for the access log middleware. Build it with
/// [`AccessLogLayer::new`] and the setters.
#[derive(Clone)]
#[non_exhaustive]
pub struct AccessLogLayer {
    /// Log every request (default). When `false`, only 4xx and 5xx are
    /// logged, which keeps production volume down.
    pub log_success: bool,
    /// Include the client IP. Needs
    /// `into_make_service_with_connect_info::<SocketAddr>()`.
    pub include_ip: bool,
    /// Requests at or above this many ms are logged at WARN instead of
    /// INFO. Default 1000. Use `u64::MAX` to turn it off.
    pub slow_threshold_ms: u64,
    /// Query parameters whose values are replaced with `[redacted]`.
    /// The default list covers the usual credential names such as
    /// `password`, `token`, `secret`, `api_key` and `access_token`.
    /// A name matches as a run of words, so `client_secret` also hides
    /// `x-client-secret`.
    pub redact_query_params: Vec<String>,
    /// Log the `TrustedRealIp` that `RealIpLayer::trust_proxies`
    /// resolved, over the TCP peer. Raw forwarding headers are never
    /// read. Default `false`.
    pub use_real_ip: bool,
    /// Which tenant identifier goes on the line. Default
    /// [`TenantField::Slug`], and `-` when no tenant resolved.
    pub tenant_field: TenantField,
    /// Path prefixes never logged, matched by whole segment. Empty by
    /// default; see [`AccessLogLayer::skip_paths`].
    pub skip_paths: Vec<String>,
    /// Path templates such as `/t/{token}`: each `{…}` segment of a
    /// matching path is logged as `[redacted]`. Empty by default; see
    /// [`AccessLogLayer::redact_path`].
    pub redact_paths: Vec<String>,
}

/// How the access log names the request's tenant.
///
/// The slug is readable, but an operator picks it, so it is often the
/// customer's own name. [`TenantField::Id`] keeps tenant attribution
/// without shipping that name to an aggregator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TenantField {
    /// `tenant=acme`, the `Org.slug`. The default.
    #[default]
    Slug,
    /// `tenant=42`, the `Org.id`.
    Id,
    /// `tenant=acme#42`, both, to follow a renamed slug.
    Both,
    /// Never look one up; the field is always `-`.
    Off,
}

impl Default for AccessLogLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl AccessLogLayer {
    /// Default layer: log every request, include the IP, flag requests
    /// over 1000ms as slow, redact the usual credential parameters.
    #[must_use]
    pub fn new() -> Self {
        Self {
            log_success: true,
            include_ip: true,
            slow_threshold_ms: 1000,
            redact_query_params: default_redact_params(),
            use_real_ip: false,
            tenant_field: TenantField::default(),
            skip_paths: Vec::new(),
            redact_paths: Vec::new(),
        }
    }

    /// Add path prefixes that are never logged, such as health and
    /// readiness probes. `/health` skips `/health/live`, not `/healthz`.
    #[must_use]
    pub fn skip_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skip_paths.extend(paths.into_iter().map(Into::into));
        self
    }

    /// `true` when `path` is a skipped prefix or under one, segment by
    /// segment.
    #[must_use]
    pub fn is_skipped(&self, path: &str) -> bool {
        self.skip_paths
            .iter()
            .any(|p| crate::http::urls::path_under_prefix(path, p))
    }

    /// Pick the tenant identifier for the line, or [`TenantField::Off`]
    /// to leave it out. Default [`TenantField::Slug`].
    #[must_use]
    pub fn tenant_field(mut self, field: TenantField) -> Self {
        self.tenant_field = field;
        self
    }

    /// Log the `TrustedRealIp` from `RealIpLayer` instead of the TCP
    /// peer. Off by default. Raw forwarding headers are never read.
    /// `RealIpLayer` must wrap this layer; see `server::Builder::real_ip`.
    #[must_use]
    pub fn use_real_ip(mut self, on: bool) -> Self {
        self.use_real_ip = on;
        self
    }

    /// Replace the redaction list with `params`. An empty list turns
    /// redaction off, which will log credentials in plain text; the
    /// framework's own `token`, `signature` and `code` stay redacted.
    #[must_use]
    pub fn redact(mut self, params: Vec<String>) -> Self {
        self.redact_query_params = params;
        self
    }

    /// Add one more parameter name to redact, keeping the defaults.
    #[must_use]
    pub fn redact_additional(mut self, name: impl Into<String>) -> Self {
        self.redact_query_params.push(name.into());
        self
    }

    /// Hide the `{…}` segments of paths that match `template`, e.g.
    /// `/t/{token}` logs `/t/abc` as `/t/[redacted]`. `{*rest}` hides
    /// all that is left of the path.
    #[must_use]
    pub fn redact_path(mut self, template: impl Into<String>) -> Self {
        self.redact_paths.push(template.into());
        self
    }

    /// Skip 2xx/3xx responses; only log 4xx/5xx.
    #[must_use]
    pub fn errors_only(mut self) -> Self {
        self.log_success = false;
        self
    }

    /// Leave the client IP out of events.
    #[must_use]
    pub fn without_ip(mut self) -> Self {
        self.include_ip = false;
        self
    }

    /// Set the slow-request threshold in ms; slower requests log at
    /// WARN.
    #[must_use]
    pub fn slow_threshold_ms(mut self, ms: u64) -> Self {
        self.slow_threshold_ms = ms;
        self
    }

    /// Apply a loaded [`crate::config::AuditSettings`] section. It
    /// reads `redact_query_params` and `redact_paths` and appends them
    /// to the layer's lists, so project settings extend the defaults
    /// instead of replacing them.
    ///
    /// Use [`AccessLogLayer::redact`] to replace the list instead.
    ///
    /// ```no_run
    /// # use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt};
    /// # fn wire(app: axum::Router) -> Result<axum::Router, Box<dyn std::error::Error>> {
    /// let cfg = rustango::config::Settings::load_from_env()?;
    /// let app = app.access_log(AccessLogLayer::default().with_audit_settings(&cfg.audit));
    /// # Ok(app) }
    /// ```
    #[cfg(feature = "config")]
    #[must_use]
    pub fn with_audit_settings(mut self, s: &crate::config::AuditSettings) -> Self {
        for name in &s.redact_query_params {
            self.redact_query_params.push(name.clone());
        }
        self.redact_paths.extend(s.redact_paths.iter().cloned());
        self
    }
}

/// Mount request observability on `router`: the span, the request id,
/// and the access log when one is configured.
///
/// One definition on purpose. Two serving paths mount these three
/// layers (`Cli::assemble_app` and `server::Builder`), and when each
/// had its own copy the two drifted into opposite layer order. Both
/// sites call this instead.
///
/// Order is the whole design. `.layer()` wraps, so the LAST call is
/// outermost and runs FIRST on the way in:
///
/// ```text
///   TracingLayer   outermost — opens the span
///     access_log   inside it, so its line inherits the span
///       request_id innermost — runs with the span current, so
///                  `record` lands on it
///       handler
/// ```
///
/// `catch_panics` is not mounted here: it goes inside CORS and the
/// security headers, so each caller mounts it under those (#1541).
///
/// `access_log: None` means `[logging] access_log = false`: the log
/// line goes away, but **the span and request id stay**. That setting
/// names the log only, and a service logging at the edge still wants
/// trace context and `X-Request-Id`.
///
/// The span redacts with the access log's *configured* key list, not
/// the defaults. Otherwise a project's own secret key would be hidden
/// in the event and printed in clear text by the span on the same
/// line.
///
/// `server::Builder` mounts it; `Cli` stacks [`observability`] with its
/// other outer layers instead.
#[cfg(any(feature = "tenancy", all(test, feature = "manage")))]
#[must_use]
pub(crate) fn mount_observability(
    router: Router,
    access_log: Option<AccessLogLayer>,
    redact: SpanRedact,
    request_id: Option<crate::middleware::request_id::RequestIdLayer>,
) -> Router {
    router.layer(observability(access_log, redact, request_id))
}

/// The three layers of [`mount_observability`], outermost first, to stack
/// with others under one `Router::layer`.
#[cfg(any(feature = "manage", feature = "tenancy"))]
pub(crate) type Observability = tower::layer::util::Stack<
    crate::middleware::request_id::IdLayer,
    tower::layer::util::Stack<
        tower::util::Either<AccessLog, tower::layer::util::Identity>,
        tower::layer::util::Stack<
            crate::middleware::tracing_layer::TracingLayer,
            tower::layer::util::Identity,
        >,
    >,
>;

#[cfg(any(feature = "manage", feature = "tenancy"))]
pub(crate) fn observability(
    access_log: Option<AccessLogLayer>,
    redact: SpanRedact,
    request_id: Option<crate::middleware::request_id::RequestIdLayer>,
) -> Observability {
    use crate::middleware::request_id::IdLayer;
    // One arm, not two. The span used to fall back to the default
    // list whenever the access log was off, so `[logging]
    // access_log = false` silently narrowed an `[audit]` setting
    // and a configured param was logged in clear text (#1610).
    let span = crate::middleware::tracing_layer::TracingLayer::new()
        .redact(redact.query)
        .redact_paths(redact.paths);
    // One `Router::layer`: axum boxes and clones each one per request.
    // Outermost first: span, access log, then the request id.
    let stack = tower::ServiceBuilder::new()
        .layer(span)
        .option_layer(access_log.map(AccessLog::from))
        // `None` = the default layer; built here so no caller hand-rolls one.
        .layer(IdLayer::from(request_id.unwrap_or_default()));
    stack.into_inner()
}

/// What the request span hides, as the access log does: both lists by name,
/// so neither can be passed in the other's place.
#[cfg(any(feature = "manage", feature = "tenancy"))]
#[derive(Clone, Debug, Default)]
pub(crate) struct SpanRedact {
    /// Query keys, as [`AccessLogLayer::redact_query_params`].
    pub(crate) query: Vec<String>,
    /// Path templates, as [`AccessLogLayer::redact_paths`].
    pub(crate) paths: Vec<String>,
}

#[cfg(all(test, any(feature = "manage", feature = "tenancy")))]
impl SpanRedact {
    pub(crate) fn query_only(query: Vec<String>) -> Self {
        Self {
            query,
            paths: Vec::new(),
        }
    }
}

/// Adds `.access_log(layer)` to a Router.
pub trait AccessLogRouterExt {
    #[must_use]
    fn access_log(self, layer: AccessLogLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> AccessLogRouterExt for Router<S> {
    fn access_log(self, layer: AccessLogLayer) -> Self {
        self.layer(AccessLog::from(layer))
    }
}

/// The tower layer behind [`AccessLogRouterExt::access_log`].
#[derive(Clone)]
pub(crate) struct AccessLog {
    cfg: Arc<AccessLogLayer>,
    names: Arc<crate::secret_keys::SecretNames>,
    paths: Arc<RedactPaths>,
}

impl From<AccessLogLayer> for AccessLog {
    fn from(layer: AccessLogLayer) -> Self {
        Self {
            names: Arc::new(query_names(&layer.redact_query_params)),
            paths: Arc::new(RedactPaths::new(&layer.redact_paths)),
            cfg: Arc::new(layer),
        }
    }
}

impl<S> tower::Layer<S> for AccessLog {
    type Service = AccessLogService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        AccessLogService {
            inner,
            log: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct AccessLogService<S> {
    inner: S,
    log: AccessLog,
}

type Slot = Arc<std::sync::OnceLock<crate::middleware::tenant_log::TenantLabel>>;

/// The request side of one line, held until the response.
pub(crate) struct Pending {
    log: AccessLog,
    started: Instant,
    method: axum::http::Method,
    uri: axum::http::Uri,
    ip: Option<std::net::IpAddr>,
    slot: Slot,
}

impl<S> tower::Service<Request<Body>> for AccessLogService<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = futures_util::future::Either<
        S::Future,
        crate::middleware::after::After<
            tokio::task::futures::TaskLocalFuture<Slot, S::Future>,
            Pending,
            Response<Body>,
        >,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        use futures_util::future::Either;
        self.log.paths.share(req.extensions_mut());
        let cfg = &self.log.cfg;
        // Skipped paths still run the handler, with no line and no tenant scope.
        if cfg.is_skipped(req.uri().path()) {
            return Either::Left(self.inner.call(req));
        }
        let ip = if cfg.include_ip {
            resolve_client_ip(&req, cfg.use_real_ip)
        } else {
            None
        };
        // The handler below resolves the tenant into this slot; an outer
        // scope's slot is reused, so nested layers read one tenant.
        let slot = crate::middleware::tenant_log::slot();
        let pending = Pending {
            log: self.log.clone(),
            started: Instant::now(),
            method: req.method().clone(),
            uri: req.uri().clone(),
            ip,
            slot: Arc::clone(&slot),
        };
        let fut = crate::middleware::tenant_log::TENANT
            .sync_scope(Arc::clone(&slot), || self.inner.call(req));
        let fut = crate::middleware::tenant_log::TENANT.scope(slot, fut);
        Either::Right(crate::middleware::after::After::new(fut, pending, emit))
    }
}

/// Emit the line for `p` once the response is known.
fn emit(p: Pending, response: &mut Response<Body>) {
    let Pending {
        log,
        started,
        method,
        uri,
        ip,
        slot,
    } = p;
    let cfg = &log.cfg;
    let status = response.status().as_u16();
    let elapsed = started.elapsed();
    // `f64` with microsecond precision, matching `tracing_layer`'s
    // field of the same name. One type per field name, or a collector
    // like Elasticsearch rejects the document. It also keeps
    // sub-millisecond requests from all reporting `0`.
    let duration_ms = (elapsed.as_micros() as f64) / 1000.0;
    // The threshold stays whole milliseconds: it is a setting, not a
    // measurement.
    let is_slow = elapsed.as_millis() as u64 >= cfg.slow_threshold_ms;

    let is_error = status >= 400;
    if !cfg.log_success && !is_error {
        return;
    }

    // The handler has run, so the slot holds the tenant it resolved.
    let tenant = tenant_label(cfg.tenant_field, slot.get());

    // Path and query stay separate fields: OpenTelemetry defines
    // `url.path` as the path alone. Joining them would make a
    // collector treat every query string as its own path.
    let path = log.paths.apply(uri.path());
    let query = uri
        .query()
        .map(|q| redact_query(q, &log.names))
        .unwrap_or_default();

    // Field names are the OpenTelemetry HTTP conventions, same as
    // `tracing_layer`. These lines go straight to a collector, so
    // renaming at the edge would be work every deployment repeats.
    let client_address: &dyn std::fmt::Display = match &ip {
        Some(ip) => ip,
        None => &"-",
    };

    // `url.query` goes out only when the request had one. OTel says
    // to omit it otherwise, `tracing_layer` does the same, and a
    // collector may reject an empty keyword field. A `None` field is
    // not recorded, so one field list covers both shapes (#1493).
    let url_query = (!query.is_empty()).then(|| tracing::field::display(&query));
    // The level is part of the static callsite, hence the macro.
    macro_rules! emit {
        ($level:ident $(, $msg:literal)?) => {
            // An explicit target keeps the filter name stable across module moves.
            tracing::event!(
                target: "rustango::access_log",
                tracing::Level::$level,
                "http.request.method" = %method,
                "url.path" = %path,
                "url.query" = url_query,
                "http.response.status_code" = status,
                duration_ms,
                "client.address" = %client_address,
                tenant = %tenant,
                $($msg,)?
            )
        };
    }

    if is_slow {
        emit!(WARN, "slow request");
    } else if is_error {
        emit!(WARN);
    } else {
        emit!(INFO);
    }
}

/// Render the request's tenant for the log line, or `-` when none
/// resolved. Never blank, so "no tenant" does not look like a field
/// that went missing.
fn tenant_label(
    field: TenantField,
    tenant: Option<&crate::middleware::tenant_log::TenantLabel>,
) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    const NONE: Cow<'static, str> = Cow::Borrowed("-");
    let Some(t) = tenant else {
        return NONE;
    };
    match field {
        TenantField::Off => NONE,
        TenantField::Slug => Cow::Borrowed(&t.slug),
        TenantField::Id => t.id.map_or(NONE, |id| Cow::Owned(id.to_string())),
        TenantField::Both => match t.id {
            Some(id) => Cow::Owned(format!("{}#{id}", t.slug)),
            None => Cow::Borrowed(&t.slug),
        },
    }
}

/// The client IP for the line. With `use_real_ip` on it is
/// [`crate::middleware::rate_limit::client_ip`] (a `TrustedRealIp`, else the
/// socket); off, the socket. Never a raw forwarding header (#1745).
fn resolve_client_ip(req: &Request, use_real_ip: bool) -> Option<std::net::IpAddr> {
    if use_real_ip {
        crate::middleware::real_ip::client_ip(req.extensions(), req.headers())
    } else {
        req.extensions()
            .get::<ConnectInfo<std::net::SocketAddr>>()
            .map(|ci| ci.ip())
    }
}

/// Query parameters whose values are redacted by default: the shared
/// secret words plus the OAuth / OIDC callback names they miss.
pub(crate) fn default_redact_params() -> Vec<String> {
    crate::secret_keys::secret_words()
        .chain(["code", "state", "assertion"])
        .map(str::to_owned)
        .collect()
}

/// Params a custom `redact` list cannot drop: the credential words, plus the
/// signed-URL and SSO callback params the framework itself sends.
const ALWAYS_REDACTED: &[&str] = &["signature", "code"];

/// The same for a name too short to match as a word of a longer one: `t`
/// carries the central sign-in's sealed hand-off.
const ALWAYS_REDACTED_EXACT: &[&str] = &["t"];

/// The configured list plus the credential words and [`ALWAYS_REDACTED`], split once per layer.
pub(crate) fn query_names(redact_keys: &[String]) -> crate::secret_keys::SecretNames {
    crate::secret_keys::SecretNames::new(
        crate::secret_keys::CREDENTIAL_WORDS
            .iter()
            .chain(ALWAYS_REDACTED)
            .copied()
            .chain(redact_keys.iter().map(String::as_str)),
    )
    .with_exact(ALWAYS_REDACTED_EXACT)
}

/// Replace the values of redacted params with `[redacted]` in a raw
/// query string. A key matches by word, so `X-Api-Key` and
/// `reset_token` count.
///
/// `pub(crate)` so [`crate::middleware::tracing_layer`] can redact the span's
/// `url.query` the same way. The span renders next to the event
/// fields, so a raw span value would put the secrets back on the line
/// this function just cleaned.
///
/// Borrows when nothing needs hiding: it runs twice on every request.
pub(crate) fn redact_query<'a>(
    raw: &'a str,
    names: &crate::secret_keys::SecretNames,
) -> std::borrow::Cow<'a, str> {
    // Decode the key: `pass%77ord=` is `password=` to the handler (#1957).
    let hidden = |pair: &str| {
        pair.split_once('=').is_some_and(|(k, _)| {
            if k.contains(['%', '+']) {
                names.matches(&crate::http::url_codec::url_decode(k))
            } else {
                names.matches(k)
            }
        })
    };
    // Each key is checked once: everything before the first hidden
    // pair is copied as is.
    let mut offset = 0;
    let first = raw.split('&').find(|pair| {
        let found = hidden(pair);
        if !found {
            offset += pair.len() + 1;
        }
        found
    });
    if first.is_none() {
        return std::borrow::Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    out.push_str(&raw[..offset]);
    for (i, pair) in raw[offset..].split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((k, _)) if i == 0 || hidden(pair) => {
                out.push_str(k);
                out.push_str("=[redacted]");
            }
            _ => out.push_str(pair),
        }
    }
    out.into()
}

/// Path templates whose `{…}` segments are logged as `[redacted]`, split
/// once per layer. The span, the access log and the panic line all redact
/// through it.
#[derive(Debug, Default)]
pub(crate) struct RedactPaths(Vec<Vec<PathSeg>>);

#[derive(Debug)]
enum PathSeg {
    Literal(String),
    /// `{name}`: one segment, hidden.
    Hide,
    /// `{*name}`: the rest of the path, hidden.
    HideRest,
}

impl RedactPaths {
    pub(crate) fn new(templates: &[String]) -> Self {
        // A part like `v{token}` hides whole: too much hidden beats a leak.
        let seg = |s: &str| match s {
            s if s.starts_with("{*") => PathSeg::HideRest,
            s if s.contains('{') => PathSeg::Hide,
            s => PathSeg::Literal(s.to_owned()),
        };
        let split = |t: &String| {
            t.strip_prefix('/')
                .unwrap_or(t)
                .trim_end_matches('/')
                .split('/')
                .map(seg)
                .collect()
        };
        Self(templates.iter().map(split).collect())
    }

    /// Leave the list on the request for the panic guard inside, also one the
    /// app mounts itself. No cost when the list is empty.
    pub(crate) fn share(self: &Arc<Self>, extensions: &mut axum::http::Extensions) {
        if !self.0.is_empty() && extensions.get::<Arc<Self>>().is_none() {
            extensions.insert(Arc::clone(self));
        }
    }

    /// The list [`Self::share`] left, if any.
    #[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
    pub(crate) fn shared(extensions: &axum::http::Extensions) -> Option<Arc<Self>> {
        extensions.get::<Arc<Self>>().cloned()
    }

    /// `path` with the hidden segments of the first matching template
    /// replaced. Borrows when none matches: it runs twice per request.
    pub(crate) fn apply<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        use std::borrow::Cow;
        let Some(rest) = path.strip_prefix('/') else {
            return Cow::Borrowed(path);
        };
        // `/t/abc/` is a 404 to the router, but its link still works.
        let (rest, slash) = match rest.strip_suffix('/') {
            Some(rest) => (rest, "/"),
            None => (rest, ""),
        };
        let Some(template) = self.0.iter().find(|t| Self::matches(t, rest)) else {
            return Cow::Borrowed(path);
        };
        let mut out = String::with_capacity(path.len());
        let mut segs = rest.split('/');
        for part in template {
            out.push('/');
            match part {
                PathSeg::Literal(l) => {
                    segs.next();
                    out.push_str(l);
                }
                PathSeg::Hide => {
                    segs.next();
                    out.push_str("[redacted]");
                }
                PathSeg::HideRest => {
                    out.push_str("[redacted]");
                    break;
                }
            }
        }
        out.push_str(slash);
        Cow::Owned(out)
    }

    fn matches(template: &[PathSeg], rest: &str) -> bool {
        let mut segs = rest.split('/');
        for part in template {
            match (part, segs.next()) {
                (_, None) => return false,
                (PathSeg::HideRest, Some(_)) => return true,
                (PathSeg::Literal(l), Some(s)) if l != s => return false,
                _ => {}
            }
        }
        segs.next().is_none()
    }
}

/// [`redact_query`] over a plain list, for tests.
#[cfg(test)]
pub(crate) fn redact_query_list<'a>(raw: &'a str, keys: &[String]) -> std::borrow::Cow<'a, str> {
    redact_query(raw, &query_names(keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_log_everything() {
        let l = AccessLogLayer::default();
        assert!(l.log_success);
        assert!(l.include_ip);
        assert_eq!(l.slow_threshold_ms, 1000);
    }

    #[test]
    fn skip_paths_match_whole_segments() {
        let l = AccessLogLayer::new().skip_paths(["/health", "/ready"]);
        assert!(l.is_skipped("/health") && l.is_skipped("/ready/db"));
        assert!(!l.is_skipped("/healthz") && !l.is_skipped("/"));
        assert!(!AccessLogLayer::default().is_skipped("/health"));
    }

    #[test]
    fn errors_only_disables_success_logs() {
        let l = AccessLogLayer::new().errors_only();
        assert!(!l.log_success);
    }

    #[test]
    fn without_ip_skips_ip_capture() {
        let l = AccessLogLayer::new().without_ip();
        assert!(!l.include_ip);
    }

    /// The setter flips the flag, and the default is off so no
    /// project trusts forgeable headers by accident.
    #[test]
    fn use_real_ip_defaults_off_and_setter_flips() {
        let l = AccessLogLayer::default();
        assert!(!l.use_real_ip, "default is off (spoof-safe)");
        let l = AccessLogLayer::new().use_real_ip(true);
        assert!(l.use_real_ip);
    }

    /// A forged `X-Forwarded-For` / `X-Real-IP` never names the client,
    /// trust on or off: only `TrustedRealIp` or the socket do (#1745).
    #[test]
    fn resolve_client_ip_ignores_raw_forwarding_headers() {
        use axum::body::Body;
        use std::net::SocketAddr;
        let mut req = Request::builder()
            .uri("/")
            .header("x-forwarded-for", "203.0.113.7, 198.51.100.1")
            .header("x-real-ip", "192.0.2.99")
            .body(Body::empty())
            .unwrap();
        assert_eq!(resolve_client_ip(&req, true), None);
        req.extensions_mut()
            .insert(ConnectInfo("10.0.0.5:4000".parse::<SocketAddr>().unwrap()));
        assert_eq!(
            resolve_client_ip(&req, false)
                .map(|ip| ip.to_string())
                .as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            resolve_client_ip(&req, true)
                .map(|ip| ip.to_string())
                .as_deref(),
            Some("10.0.0.5")
        );
        req.extensions_mut()
            .insert(crate::middleware::real_ip::TrustedRealIp(
                "198.51.100.1".parse().unwrap(),
            ));
        assert_eq!(
            resolve_client_ip(&req, true)
                .map(|ip| ip.to_string())
                .as_deref(),
            Some("198.51.100.1")
        );
        assert_eq!(
            resolve_client_ip(&req, false)
                .map(|ip| ip.to_string())
                .as_deref(),
            Some("10.0.0.5")
        );
    }

    /// With no proxy headers, the ConnectInfo extension wins. This is
    /// the usual single-host case.
    #[test]
    fn resolve_client_ip_falls_back_to_connect_info() {
        use axum::body::Body;
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 54321);
        let mut req = Request::builder().uri("/").body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        assert_eq!(
            resolve_client_ip(&req, false)
                .map(|ip| ip.to_string())
                .as_deref(),
            Some("127.0.0.1")
        );
    }

    #[test]
    fn slow_threshold_override() {
        let l = AccessLogLayer::new().slow_threshold_ms(500);
        assert_eq!(l.slow_threshold_ms, 500);
    }

    #[test]
    fn defaults_include_common_credential_params() {
        let l = AccessLogLayer::default();
        for required in &["password", "token", "secret", "api_key", "access_token"] {
            let q = format!("{required}=x");
            assert_eq!(
                redact_query_list(&q, &l.redact_query_params),
                format!("{required}=[redacted]")
            );
        }
    }

    #[test]
    fn redact_query_replaces_password() {
        let r = redact_query_list("user=alice&password=hunter2", &["password".to_owned()]);
        assert_eq!(r, "user=alice&password=[redacted]");
    }

    #[test]
    fn redact_query_handles_multiple_redacted_keys() {
        let r = redact_query_list(
            "u=a&token=xxx&password=yyy&q=z",
            &["password".into(), "token".into()],
        );
        assert!(r.contains("u=a"));
        assert!(r.contains("q=z"));
        assert!(r.contains("token=[redacted]"));
        assert!(r.contains("password=[redacted]"));
    }

    #[test]
    fn redact_query_is_case_insensitive_on_keys() {
        let r = redact_query_list("PASSWORD=x", &["password".to_owned()]);
        assert_eq!(r, "PASSWORD=[redacted]");
    }

    #[test]
    fn redact_query_matches_percent_encoded_keys() {
        let r = redact_query_list("pass%77ord=hunter2&x=1", &["password".to_owned()]);
        assert_eq!(r, "pass%77ord=[redacted]&x=1");
    }

    #[test]
    fn redact_query_passes_through_when_no_match() {
        let r = redact_query_list("a=1&b=2", &["password".to_owned()]);
        assert_eq!(r, "a=1&b=2");
    }

    /// Runs twice per request, so a clean query is not copied (#1493).
    #[test]
    fn redact_query_borrows_a_clean_query() {
        let r = redact_query_list("page=2&sort=name&q=a%20b", &default_redact_params());
        assert!(matches!(r, std::borrow::Cow::Borrowed(_)), "{r:?}");
    }

    /// #1818 — a custom list without `token` still hides the handoff token.
    #[test]
    fn a_custom_list_still_redacts_the_framework_token() {
        let r = redact_query_list(
            "token=t&signature=s&code=c&page=2",
            &["only_this".to_owned()],
        );
        assert_eq!(
            r,
            "token=[redacted]&signature=[redacted]&code=[redacted]&page=2"
        );
    }

    /// The sign-in hand-off's `t` is hidden with any list; a name that only
    /// has the letter in it is not.
    #[test]
    fn only_a_param_named_t_is_the_hand_off() {
        let r = redact_query_list(
            "t=v&%74=v&t_id=1&t1=2&at=3&is-t=4&isT=5&T=6",
            &["only_this".to_owned()],
        );
        assert_eq!(
            r,
            "t=[redacted]&%74=[redacted]&t_id=1&t1=2&at=3&is-t=4&isT=5&T=6"
        );
    }

    /// A secret word anywhere in a key is hidden, in any case style.
    #[test]
    fn the_defaults_hide_secret_words_in_any_key_style() {
        let leaks = [
            "auth_token",
            "reset_token",
            "jwt",
            "key",
            "api-key",
            "access-token",
            "sessionid",
            "sig",
            "otp",
            "X-Api-Key",
            "oauth_client_secret",
            "apiKey",
            "newPassword",
        ];
        let raw: Vec<String> = leaks
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{k}=zzleak{i:02}"))
            .chain(["page=2".to_owned(), "keyboard=qwerty".to_owned()])
            .collect();
        let raw = raw.join("&");
        let out = redact_query_list(&raw, &default_redact_params());
        assert!(!out.contains("zzleak"), "{out}");
        assert!(out.ends_with("page=2&keyboard=qwerty"), "{out}");
    }

    /// A configured key matches as a word run, so prefixed and kebab names count.
    #[test]
    fn a_configured_key_matches_prefixed_and_kebab_names() {
        let r = redact_query_list(
            "x-client-secret=s&my_client_secret=t&client=c&clientele=d",
            &["client_secret".to_owned()],
        );
        assert_eq!(
            r,
            "x-client-secret=[redacted]&my_client_secret=[redacted]&client=c&clientele=d"
        );
    }

    /// An empty list still hides the credential words.
    #[test]
    fn redact_query_handles_empty_list() {
        let r = redact_query_list("password=x&page=2", &[]);
        assert_eq!(r, "password=[redacted]&page=2");
    }

    #[test]
    fn redact_additional_extends_defaults() {
        let l = AccessLogLayer::new().redact_additional("session_id");
        assert!(l.redact_query_params.iter().any(|k| k == "session_id"));
        // Defaults still present
        assert!(l.redact_query_params.iter().any(|k| k == "password"));
    }

    #[test]
    fn redact_replaces_default_list() {
        let l = AccessLogLayer::new().redact(vec!["only_this".into()]);
        assert_eq!(l.redact_query_params, vec!["only_this".to_owned()]);
    }

    /// `with_audit_settings` extends the redaction list and never
    /// replaces it: TOML names pile on top of the defaults.
    #[cfg(feature = "config")]
    #[test]
    fn with_audit_settings_extends_redact_list() {
        let mut s = crate::config::AuditSettings::default();
        s.redact_query_params = vec!["session_id".into(), "csrf_token".into()];
        let l = AccessLogLayer::new().with_audit_settings(&s);
        // Project additions present
        assert!(l.redact_query_params.iter().any(|k| k == "session_id"));
        assert!(l.redact_query_params.iter().any(|k| k == "csrf_token"));
        // Framework defaults preserved
        assert!(l.redact_query_params.iter().any(|k| k == "password"));
        assert!(l.redact_query_params.iter().any(|k| k == "token"));
    }

    /// An empty TOML list changes nothing.
    #[cfg(feature = "config")]
    #[test]
    fn with_audit_settings_empty_list_is_noop() {
        let s = crate::config::AuditSettings::default();
        let before = AccessLogLayer::new();
        let after = AccessLogLayer::new().with_audit_settings(&s);
        assert_eq!(before.redact_query_params, after.redact_query_params);
    }

    #[test]
    fn redact_paths_hide_template_segments() {
        let p = RedactPaths::new(&[
            "/t/{token}".to_owned(),
            "files/{id}/{signature}".to_owned(),
            "/dl/{*path}".to_owned(),
            "/v/id-{token}/".to_owned(),
        ]);
        assert_eq!(p.apply("/t/abc123secret"), "/t/[redacted]");
        assert_eq!(p.apply("/files/7/s1g"), "/files/[redacted]/[redacted]");
        assert_eq!(p.apply("/dl/a/b/c"), "/dl/[redacted]");
        assert_eq!(p.apply("/t/abc123secret/"), "/t/[redacted]/");
        assert_eq!(p.apply("/v/id-s3cret"), "/v/[redacted]");
        for kept in ["/", "/t", "/t/", "/t/a/b", "/x/abc", "/dl", "/T/abc"] {
            assert!(
                matches!(p.apply(kept), std::borrow::Cow::Borrowed(k) if k == kept),
                "{kept}"
            );
        }
    }

    #[cfg(feature = "config")]
    #[test]
    fn with_audit_settings_appends_redact_paths() {
        let s =
            crate::config::AuditSettings::default().with_redact_paths(vec!["/t/{token}".into()]);
        let l = AccessLogLayer::new()
            .redact_path("/s/{token}")
            .with_audit_settings(&s);
        assert_eq!(l.redact_paths, ["/s/{token}", "/t/{token}"]);
    }
}

// `runtime` is needed too: these tests read rendered output through
// `tracing_subscriber`, which only `runtime` pulls in. A build with
// the layers but no subscriber would fail to compile.
#[cfg(all(
    test,
    feature = "runtime",
    any(feature = "manage", feature = "tenancy")
))]
mod observability_mount_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt as _;

    /// Tracing's callsite cache is process-global, so two tests
    /// installing subscribers at once would flake.
    fn lock() -> &'static std::sync::Mutex<()> {
        static M: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        M.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// A secret path segment is hidden on the log line and on the span.
    #[tokio::test]
    async fn redact_paths_hide_the_segment_in_the_line_and_the_span() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let templates = vec!["/t/{token}".to_owned()];
        let app = mount_observability(
            Router::new().route(
                "/t/{token}",
                get(|| async {
                    tracing::info!(target: "rustango::access_log::observability_mount_tests", "in handler");
                    "ok"
                }),
            ),
            Some(AccessLogLayer::default().redact_path("/t/{token}")),
            SpanRedact {
                query: default_redact_params(),
                paths: templates,
            },
            None,
        );
        let req = Request::builder()
            .uri("/t/abc123secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.expect("router answers");
        assert_eq!(resp.status(), StatusCode::OK);
        let out = buf.contents();
        assert!(out.contains("in handler"), "{out}");
        assert!(
            out.contains("rustango::access_log:"),
            "no access-log line:\n{out}"
        );
        assert!(out.contains("/t/[redacted]"), "{out}");
        assert!(
            !out.contains("abc123secret"),
            "the path segment leaked:\n{out}"
        );
    }

    /// Drive one request through `mount_observability` and return what
    /// a handler's own `tracing::info!` rendered.
    async fn captured_handler_line(access_log: Option<AccessLogLayer>) -> (StatusCode, String) {
        captured_handler_line_redacting(access_log, default_redact_params()).await
    }

    /// As above, with an explicit span redact list — the thing that
    /// used to be unreachable when the access log was off (#1610).
    async fn captured_handler_line_redacting(
        access_log: Option<AccessLogLayer>,
        redact: Vec<String>,
    ) -> (StatusCode, String) {
        captured_handler_line_for("/", access_log, redact).await
    }

    /// As above for a specific URI, so a test can put a secret in the
    /// query string and assert it does not reach the span.
    async fn captured_handler_line_for(
        uri: &str,
        access_log: Option<AccessLogLayer>,
        redact: Vec<String>,
    ) -> (StatusCode, String) {
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);

        let app = mount_observability(
            Router::new().route(
                "/",
                get(|| async {
                    tracing::info!(target: "rustango::access_log::observability_mount_tests", "in handler");
                    "ok"
                }),
            ),
            access_log,
            SpanRedact::query_only(redact),
            None,
        );
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .expect("router answers");
        let status = resp.status();
        (status, buf.contents())
    }

    /// Turning the access log off must not narrow the span's redact
    /// list to the defaults (#1610).
    ///
    /// The two settings live in different config sections, so
    /// `[logging] access_log = false` silently disarmed an `[audit]
    /// redact_query_params` entry — a control that reads as on in the
    /// configuration and is off in the process.
    ///
    /// Asserts on the rendered span, not on the list: the list being
    /// right and the span not using it is the failure this exists for.
    #[tokio::test]
    async fn the_span_honours_configured_redaction_with_the_log_off() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let (status, out) = captured_handler_line_for(
            "/?invite_token=s3cr3t-invite",
            // access log OFF — the path that used to fall back.
            None,
            vec!["invite_token".to_owned()],
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            out.contains("in handler"),
            "the handler's own event never rendered, so this proves nothing:\n{out}"
        );
        assert!(
            out.contains("invite_token"),
            "the span did not record the query at all, so the redaction \
             assertion below would pass for the wrong reason:\n{out}"
        );
        assert!(
            !out.contains("s3cr3t-invite"),
            "a configured redact param leaked in clear text on the span:\n{out}"
        );
    }

    /// `[logging] access_log = false` must not take the **span** with
    /// it. The span is the thing to assert here: a source scan or an
    /// `X-Request-Id` check both pass while the span is missing.
    #[tokio::test]
    async fn turning_off_the_access_log_keeps_the_request_span() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let (status, out) = captured_handler_line(None).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            out.contains("in handler"),
            "the handler's own event never rendered, so this proves nothing:\n{out}"
        );
        assert!(
            out.contains("http.request"),
            "`access_log = false` stripped the request span: a handler event rendered \
             with no span context, so it carries no method, path, tenant or request \
             id. That setting names the log, not the trace context.\n{out}"
        );
    }

    /// A panicking handler answers an opaque 500 carrying the request
    /// id, and the panic is logged with that id (#1541).
    #[tokio::test]
    async fn a_panicking_handler_is_a_logged_500() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let app = mount_observability(
            crate::panic_guard::catch_panics(Router::new().route(
                "/",
                get(|| async {
                    if std::hint::black_box(true) {
                        panic!("boom-1541");
                    }
                    "unreachable"
                }),
            )),
            Some(AccessLogLayer::default()),
            SpanRedact::query_only(default_redact_params()),
            None,
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("x-request-id", "rid-1541")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("router answers");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let rid = resp.headers()["x-request-id"].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(
            &body[..],
            crate::error::body::OPAQUE_SERVER_ERROR.as_bytes()
        );
        let out = buf.contents();
        assert!(
            out.contains("handler panicked") && out.contains("boom-1541") && out.contains(&rid),
            "the panic was not logged with its request id:\n{out}"
        );
    }

    /// The access-log field names of one request, read from a JSON line.
    async fn access_log_field_names(uri: &str) -> std::collections::BTreeSet<String> {
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(buf.clone())
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let app = mount_observability(
            Router::new().route("/", get(|| async { "ok" })),
            Some(AccessLogLayer::default()),
            SpanRedact::query_only(default_redact_params()),
            None,
        );
        app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .expect("router answers");
        let out = buf.contents();
        let line = out
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json line"))
            .find(|v| v["target"] == "rustango::access_log")
            .unwrap_or_else(|| panic!("no access-log line:\n{out}"));
        line["fields"]
            .as_object()
            .expect("fields object")
            .keys()
            .cloned()
            .collect()
    }

    /// Every access-log line of `uris`, one canonical string each: level,
    /// fields but the duration, and the span names it sits in.
    async fn access_lines(layer: AccessLogLayer, uris: &[&str]) -> Vec<String> {
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(buf.clone())
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let app = mount_observability(
            Router::new().route("/", get(|| async { "ok" })).route(
                "/t",
                get(|| async {
                    crate::middleware::tenant_log::record("acme", Some(7));
                    "ok"
                }),
            ),
            Some(layer),
            SpanRedact::query_only(default_redact_params()),
            None,
        );
        for uri in uris {
            let mut req = Request::builder().uri(*uri).body(Body::empty()).unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(std::net::SocketAddr::from(([192, 0, 2, 1], 9))));
            app.clone().oneshot(req).await.expect("router answers");
        }
        buf.contents()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json line"))
            .filter(|v| v["target"] == "rustango::access_log")
            .map(|v| {
                let mut fields = v["fields"].as_object().expect("fields").clone();
                assert!(
                    fields.remove("duration_ms").is_some_and(|d| d.is_f64()),
                    "{v}"
                );
                let spans: Vec<_> = v["spans"]
                    .as_array()
                    .map(|a| a.iter().map(|s| s["name"].to_string()).collect())
                    .unwrap_or_default();
                format!(
                    "{} {} spans={spans:?}",
                    v["level"],
                    serde_json::Value::Object(fields)
                )
            })
            .collect()
    }

    /// The access-log lines, byte for byte but the duration: levels,
    /// fields, redaction, tenant, IP, skips and the slow marker.
    #[tokio::test]
    async fn access_log_lines_are_unchanged() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let uris = ["/", "/t?password=hunter2&page=2", "/missing", "/health"];
        let line = |level: &str, slow: bool, path: &str, status: u16, ip: &str, tenant: &str| {
            let mut fields = serde_json::json!({
                "http.request.method": "GET",
                "url.path": path,
                "http.response.status_code": status,
                "client.address": ip,
                "tenant": tenant,
            });
            if path == "/t" {
                fields["url.query"] = "password=[redacted]&page=2".into();
            }
            if slow {
                fields["message"] = "slow request".into();
            }
            format!(r#""{level}" {fields} spans=["\"http.request\""]"#)
        };
        let ip = "192.0.2.1";
        let default = access_lines(AccessLogLayer::default().skip_paths(["/health"]), &uris).await;
        assert_eq!(
            default,
            [
                line("INFO", false, "/", 200, ip, "-"),
                line("INFO", false, "/t", 200, ip, "acme"),
                line("WARN", false, "/missing", 404, ip, "-"),
            ],
        );
        let tuned = access_lines(
            AccessLogLayer::default()
                .tenant_field(TenantField::Both)
                .slow_threshold_ms(0)
                .without_ip(),
            &uris[1..3],
        )
        .await;
        assert_eq!(
            tuned,
            [
                line("WARN", true, "/t", 200, "-", "acme#7"),
                line("WARN", true, "/missing", 404, "-", "-"),
            ],
        );
        let errors = access_lines(AccessLogLayer::default().errors_only(), &uris[..3]).await;
        assert_eq!(errors, [line("WARN", false, "/missing", 404, ip, "-")]);
    }

    /// A query string adds `url.query` and changes nothing else (#1493).
    #[tokio::test]
    async fn a_query_adds_url_query_and_nothing_else() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let bare = access_log_field_names("/").await;
        let mut with_query = access_log_field_names("/?page=2").await;
        assert!(!bare.contains("url.query"), "{bare:?}");
        assert!(with_query.remove("url.query"), "{with_query:?}");
        assert_eq!(bare, with_query, "the two access-log shapes drifted apart");
    }

    /// Backs `docs/logging.md`: plain `fmt` never prints the span's
    /// response fields; only a span-close reader sees them (#1493).
    #[tokio::test]
    async fn fmt_shows_span_response_fields_only_on_close() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let span_status_rendered = |close: bool| async move {
            use tracing_subscriber::fmt::format::FmtSpan;
            let buf = crate::testkit::CaptureWriter::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(buf.clone())
                .with_ansi(false)
                .with_span_events(if close { FmtSpan::CLOSE } else { FmtSpan::NONE })
                .finish();
            let _g = tracing::subscriber::set_default(subscriber);
            let app = mount_observability(
                Router::new().route("/", get(|| async { "ok" })),
                Some(AccessLogLayer::default()),
                SpanRedact::query_only(default_redact_params()),
                None,
            );
            app.oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
                .await
                .expect("router answers");
            let out = buf.contents();
            assert!(out.contains("http.request{"), "no span context:\n{out}");
            out.split("http.request{")
                .skip(1)
                .any(|s| s.split('}').next().unwrap_or("").contains("status_code"))
        };
        assert!(!span_status_rendered(false).await);
        assert!(span_status_rendered(true).await, "the control saw nothing");
    }

    /// The control: with a log configured, the span is there too.
    #[tokio::test]
    async fn the_normal_path_mounts_the_span_as_well() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let (status, out) = captured_handler_line(Some(AccessLogLayer::default())).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            out.contains("http.request"),
            "no span context on the normal path either:\n{out}"
        );
    }

    /// Probe paths are not logged; a sibling like `/healthz` still is.
    #[tokio::test]
    async fn skip_paths_drops_probe_lines_by_segment() {
        let _l = lock().lock().unwrap_or_else(|e| e.into_inner());
        let buf = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let app = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/health/live", get(|| async { "ok" }))
            .route("/healthz", get(|| async { "ok" }))
            .access_log(AccessLogLayer::new().skip_paths(["/health"]));
        for uri in ["/health", "/health/live", "/healthz"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .expect("router answers");
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let out = buf.contents();
        assert!(
            out.contains("url.path=/healthz "),
            "sibling not logged:\n{out}"
        );
        assert!(!out.contains("url.path=/health "), "probe logged:\n{out}");
        assert!(
            !out.contains("url.path=/health/live"),
            "subpath logged:\n{out}"
        );
    }

    /// The framework-mounted request id honours the layer the app passes:
    /// `always_generate` drops an id a trusted proxy sent.
    #[tokio::test]
    async fn the_mounted_request_id_layer_is_configurable() {
        use crate::middleware::request_id::RequestIdLayer;
        let served = |layer: RequestIdLayer| async move {
            let app = mount_observability(
                Router::new().route("/", get(|| async { "ok" })),
                None,
                SpanRedact::query_only(default_redact_params()),
                Some(layer),
            );
            let mut req = Request::builder()
                .uri("/")
                .header("x-request-id", "edge-7")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(crate::middleware::real_ip::TrustedPeer);
            let resp = app.oneshot(req).await.unwrap();
            resp.headers()["x-request-id"].to_str().unwrap().to_owned()
        };
        assert_eq!(served(RequestIdLayer::default()).await, "edge-7");
        assert_ne!(served(RequestIdLayer::always_generate()).await, "edge-7");
    }
}
