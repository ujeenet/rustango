//! HTTP middleware: tower layers for CORS, rate limits, request ids,
//! security headers, logging, timeouts and dev tools.

/// The named response future the hot layers share.
#[cfg(feature = "_axum")]
pub(crate) mod after;

/// The request-side check layer the guard layers share.
#[cfg(feature = "_http_layers")]
pub(crate) mod gate;

/// CORS middleware — [`cors::CorsLayer`] for axum routers.
#[cfg(feature = "_http_layers")]
pub mod cors;

/// Token-bucket rate limiting middleware — [`rate_limit::RateLimitLayer`].
/// Per-IP, per-header, or global. Returns 429 with `Retry-After` when exhausted.
#[cfg(feature = "_http_layers")]
pub mod rate_limit;

/// Cache-backed rate limiting middleware — a fixed-window counter over the
/// [`cache::Cache`](crate::cache::Cache) trait. Pair it with `RedisCache` to enforce one limit
/// across several processes. See [`rate_limit_cache::CacheRateLimitLayer`].
#[cfg(all(feature = "admin", feature = "cache"))]
pub mod rate_limit_cache;

/// Request ID middleware — assign per-request correlation IDs,
/// honor a trusted proxy's `X-Request-Id` for end-to-end propagation. See
/// [`request_id::RequestIdLayer`].
#[cfg(feature = "_http_layers")]
pub mod request_id;

/// IP allowlist / blocklist middleware. See [`ip_filter::IpFilterLayer`].
#[cfg(feature = "_http_layers")]
pub mod ip_filter;

/// Host-header allowlist middleware — refuses a request whose `Host` is
/// not on the list. See [`host_validation::AllowedHostsLayer`].
#[cfg(feature = "_http_layers")]
pub mod host_validation;

/// HTTP → HTTPS redirect middleware, with exempt path prefixes and a
/// trusted proxy header. See [`ssl_redirect::SslRedirectLayer`].
#[cfg(feature = "_http_layers")]
pub mod ssl_redirect;

/// Request body size limit middleware — fast `Content-Length` rejection
/// returning structured `413 Payload Too Large` JSON. Replaces axum's
/// per-extractor `DefaultBodyLimit`. See [`body_limit::BodyLimitLayer`].
#[cfg(feature = "_http_layers")]
pub mod body_limit;

/// Per-request handler timeout — stops a handler that runs too long and
/// returns `504 Gateway Timeout`, so a stuck query or external call cannot
/// pile up. `Cli::with_settings_from_env()` wires it from
/// `Settings.server.request_timeout_secs`. See
/// [`request_timeout::RequestTimeoutLayer`].
#[cfg(feature = "_http_layers")]
pub mod request_timeout;

#[cfg(feature = "_axum")]
pub mod atomic_request;

#[cfg(feature = "_axum")]
pub(crate) mod logged_path;

/// Real-IP extraction for apps behind a trusted reverse proxy. Reads
/// `X-Forwarded-For`, `X-Real-IP`, `CF-Connecting-IP` or RFC 7239
/// `Forwarded` and puts the client IP in the request extensions. See
/// [`real_ip::RealIpLayer`].
#[cfg(feature = "_http_layers")]
pub mod real_ip;

/// Idempotency-key middleware (Stripe-shape) — replays a stored
/// successful response when a write request arrives with the same
/// `Idempotency-Key`. Backed by any [`cache::Cache`](crate::cache::Cache). See
/// [`idempotency::IdempotencyLayer`].
#[cfg(all(feature = "admin", feature = "cache"))]
pub mod idempotency;

/// Maintenance-mode middleware — flip a shared flag and new requests get
/// 503 with `Retry-After`, while requests already running finish. Use it
/// to drain traffic before a deploy or migration. See
/// [`maintenance::MaintenanceFlag`] + [`maintenance::MaintenanceLayer`].
#[cfg(feature = "admin")]
pub mod maintenance;

/// Trailing-slash redirect middleware — canonicalize URL paths so
/// `/posts` and `/posts/` do not split your traffic.
/// See [`trailing_slash::TrailingSlashLayer`].
#[cfg(feature = "admin")]
pub mod trailing_slash;

/// HTTP method override — rewrite POST to PUT/PATCH/DELETE from the
/// `X-HTTP-Method-Override` header or a `_method` form field, so HTML forms
/// can drive REST routes. See [`method_override::MethodOverrideLayer`].
#[cfg(feature = "admin")]
pub mod method_override;

/// Security headers middleware — HSTS / X-Frame-Options / nosniff /
/// Referrer-Policy / Permissions-Policy / CSP. See [`security_headers::SecurityHeadersLayer`].
#[cfg(feature = "_http_layers")]
pub mod security_headers;

/// Per-request CSP nonce middleware — makes a fresh random nonce per
/// request, exposes it as `Extension<Nonce>`, and replaces
/// `'nonce-__RUSTANGO_NONCE__'` in the CSP header, so inline
/// `<script nonce="...">` tags pass a strict CSP. See
/// [`csp_nonce::CspNonceLayer`]. Built with `admin` too: `[security]`
/// mounts it so the bundled admin pages pass a strict CSP.
#[cfg(any(feature = "admin", feature = "csp-nonce"))]
pub mod csp_nonce;

/// Response compression middleware — gzip and deflate. Honors
/// `Accept-Encoding` and skips bodies that are already compressed. See
/// [`compression::CompressionLayer`].
#[cfg(feature = "compression")]
pub mod compression;

/// ETag middleware — hashes 2xx response bodies, returns 304 when
/// `If-None-Match` matches. See [`etag::EtagLayer`].
#[cfg(feature = "_http_layers")]
pub mod etag;

/// HTTP access log middleware — one tracing event per request with
/// method / path / status / duration / IP. See [`access_log::AccessLogLayer`].
#[cfg(feature = "_http_layers")]
pub mod access_log;

/// Ambient tenant identity for log lines — the per-request slot the
/// resolver fills and the access log reads back. Without a resolver the
/// slot stays empty and no tenant is logged. See [`tenant_log::record`] /
/// [`tenant_log::current`].
#[cfg(feature = "_http_layers")]
pub mod tenant_log;

/// Per-request `tracing` span with OpenTelemetry field names and
/// the ids of an incoming `traceparent` header. The add-on crate
/// `rustango-telemetry` sends traces to a collector. See
/// [`tracing_layer::TracingLayer`].
#[cfg(feature = "_http_layers")]
pub mod tracing_layer;

/// `Server-Timing` header middleware — surface per-request stage
/// durations to the browser DevTools "Network" panel. See
/// [`server_timing::ServerTimingLayer`] + [`server_timing::Timings`].
#[cfg(feature = "admin")]
pub mod server_timing;

/// Debug profiling panel at `/__debug__/` — Telescope/Debug-Toolbar-shape.
/// **DEV ONLY** — captures per-request telemetry. See [`debug_panel`].
#[cfg(all(feature = "admin", feature = "tenancy"))]
pub mod debug_panel;

/// Browser auto-reload — refreshes pages when the server restarts.
/// **DEV ONLY** — pairs with `cargo watch -x run`. See [`livereload`].
#[cfg(all(feature = "admin", feature = "tenancy"))]
pub mod livereload;
