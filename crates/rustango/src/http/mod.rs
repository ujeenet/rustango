//! HTTP building blocks: error pages and API errors, cookies, URLs,
//! redirects, messages, SSE and websockets, webhooks, outbound calls,
//! static files and health checks.

/// HTML error pages: the [`error_pages::Message`] extension, and (with
/// `template_views`) the layer that dresses 4xx/5xx responses.
#[cfg(feature = "_axum")]
pub mod error_pages;

/// Standardized API error responses. See [`api_errors::ApiError`].
/// Needs only axum, so every HTTP surface can answer in this shape.
#[cfg(feature = "_axum")]
pub mod api_errors;

/// RFC 7807 "Problem Details for HTTP APIs" — standardized error
/// responses with `application/problem+json`. Sister to
/// [`api_errors`]. See [`problem_details::ProblemDetails`].
#[cfg(feature = "_axum")]
pub mod problem_details;

/// One body format for the errors the framework answers itself. See
/// [`error_format::ErrorFormat`].
#[cfg(feature = "_axum")]
pub mod error_format;

/// `Json`, `Form`, `Query` and `Path` extractors whose rejections use the
/// one error format. See [`extract`].
#[cfg(any(feature = "admin", feature = "template_views"))]
pub mod extract;
#[cfg(any(feature = "admin", feature = "template_views"))]
pub use extract::{Form, Json, Path, Query};

/// HTTP content negotiation — pick the best response format from the
/// client's `Accept` header. See [`content_negotiation::negotiate`].
pub mod content_negotiation;

/// `Set-Cookie` builder — `Cookie::new(name, value)
/// .path("/").max_age(secs).http_only().secure().same_site(...).build()`
/// returns an axum-ready `HeaderValue`. Use it instead of writing cookie
/// strings by hand.
pub mod cookies;

/// Per-route HTTP method allowlists as tower middleware — `require_GET`,
/// `require_POST`, `require_safe`. A method that is not allowed gets
/// `405 Method Not Allowed` with an `Allow:` header listing the rest.
#[cfg(feature = "_axum")]
pub mod methods;

/// HTTP `QUERY` method routing (RFC 10008) — `query(handler)` and
/// `.query()` chaining on axum's `MethodRouter`. See
/// [`query_string::QueryRouterExt`].
#[cfg(feature = "_http_layers")]
pub mod query_string;

/// Method-adaptive params extractor — [`params::Params`] reads the query
/// string on GET/HEAD and the body on QUERY, so one handler serves both.
#[cfg(feature = "admin")]
pub mod params;

/// Handler shortcuts — `get_object_or_404` / `get_list_or_404`
/// / `render` / `redirect`. See [`shortcuts`].
#[cfg(feature = "template_views")]
pub mod shortcuts;

/// Which paths are on this site, for `?next=` and tenant prefixes.
#[cfg(feature = "_axum")]
pub(crate) mod local_path;

/// Table-driven HTTP redirects. Build a
/// [`redirects::RedirectMap`] in code or from a CSV and mount
/// [`redirects::redirects_middleware`]. A matching request returns
/// 301/302 with the canonical URL in `Location`, query string kept.
#[cfg(feature = "_axum")]
pub mod redirects;

/// Named URL reversal — build a URL from a route name and its params,
/// instead of formatting paths by hand. Pair with [`register_url!`](crate::register_url).
pub mod urls;

/// URL / IRI / URI helpers — `url_encode`, `uri_to_iri`, `iri_to_uri`,
/// `escape_uri_path`, `filepath_to_uri`, `urlsafe_base64_encode` /
/// `_decode` and friends. Pure `std`, so it is always compiled.
pub mod url_codec;

/// axum response wrapper for CSV exports — sets Content-Type +
/// optional Content-Disposition so browsers prompt a "Save as…"
/// download. See [`csv_response::CsvResponse`].
#[cfg(feature = "admin")]
pub mod csv_response;

#[cfg(all(feature = "_signing", feature = "_axum"))]
pub mod messages;

/// Broadcast event bus — fan-out for SSE / WebSocket / signal-driven push.
/// See [`sse::EventBus`].
#[cfg(feature = "sse")]
pub mod sse;

/// WebSocket handler scaffold — fan-out via [`sse::EventBus`] with auto
/// JSON encode/decode + keep-alive ping. See [`ws::WsHub`] +
/// [`ws::ws_handler`].
#[cfg(feature = "websocket")]
pub mod ws;

/// Webhook signature verification (HMAC-SHA256). See [`webhook::verify_signature`].
#[cfg(feature = "webhook")]
pub mod webhook;

/// Opinionated HTTP client — `reqwest` wrapper with sane timeouts,
/// retry on idempotent verbs / transient failures, default User-Agent.
/// See [`http_client::HttpClient`].
#[cfg(feature = "http-client")]
pub mod http_client;

/// The reqwest hooks, exempt from semver. See [`reqwest::client_builder`].
#[cfg(feature = "_reqwest")]
pub mod reqwest;

/// Outbound HTTP that refuses private, loopback and cloud-metadata targets.
/// See [`outbound::Egress`] and [`outbound::resolve_public`].
#[cfg(any(
    feature = "webhook-delivery",
    feature = "oauth2",
    feature = "http-client"
))]
pub mod outbound;

/// Static file serving — read files from a directory with sensible
/// `Content-Type`, `Cache-Control`, `Last-Modified`, and 304 support.
/// See [`static_files::StaticFiles`] + [`static_files::static_router`].
#[cfg(feature = "_http_layers")]
pub mod static_files;

/// Health check endpoints — `/health` (liveness) + `/ready` (readiness).
/// See [`health::health_router`].
#[cfg(feature = "_http_layers")]
pub mod health;

#[cfg(feature = "_axum")]
pub(crate) mod body;
/// The `q=` weight of `Accept`-style headers.
pub(crate) mod qvalue;
/// `Vary` header merging for the response layers.
#[cfg(all(feature = "_axum", feature = "_tower"))]
pub(crate) mod vary;
