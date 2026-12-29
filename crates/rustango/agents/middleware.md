# Middleware

Middleware is code around every request: security headers, CSRF, CORS, rate limits, compression, static files. Cargo features: `security-headers`, `csrf`, `csp-nonce`, `compression`, `static-files`; the rest comes with `manage` or `admin`; other names: layers, tower, filters, request pipeline.

## When to use

- Use a ready layer before you write one: the guide lists more than thirty.
- For one route use an extractor or a check in the handler.

## Cargo feature

`csp-nonce`, `compression` (in `batteries`), `csrf` (comes with `admin`). `security-headers` and `static-files` are for apps without `manage` and `admin`: those two already include them.

## Example

```rust
use std::time::Duration;

use rustango::middleware::cors::{CorsLayer, CorsRouterExt};
use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};
use rustango::middleware::real_ip::{HeaderStrategy, RealIpLayer, RealIpRouterExt};
use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt};
use rustango::testkit::client::TestClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The last line runs first.
    let app = axum::Router::new()
        .route("/", axum::routing::get(|| async { "hi" }))
        .layer(rustango::forms::csrf::layer())
        .security_headers(SecurityHeadersLayer::strict())
        .cors(CorsLayer::new().allow_origins(vec!["https://app.example.com"]))
        .rate_limit(RateLimitLayer::per_ip(1, Duration::from_secs(60)))
        // Your proxy, or every visitor has the same address.
        .real_ip(RealIpLayer::new(HeaderStrategy::XForwardedFor).trust_proxies(["10.0.0.0/8"])?);

    let client = TestClient::new(app);
    assert_eq!(client.get("/").send().await.status, 200);
    assert_eq!(client.get("/").send().await.status, 429);
    Ok(())
}
```

## Options

- Also: `.request_timeout(..)`, `.body_limit(..)`, `.maintenance(..)`, `.idempotency(..)`, `.compression(..)`, `.etag(..)`, `.allowed_hosts(..)`, `.ip_filter(..)`, `.csp_nonce(..)`.
- Limits by user, key or tenant: `RateLimitLayer::per_user(..)`, `KeyBy::custom(..)`. Several servers: `CacheRateLimitLayer`.
- Compression: `[server] compression_level = 4` (1–9), or `CompressionLayer::new()` in code. Level 1 uses less CPU but sends bigger answers. Send `Cache-Control: no-transform` on pages that mix a secret, such as a CSRF token, with a visitor's text.
- Files: `StaticFiles::new("static")` with `static_router`; `AssetManifest` adds hashed names; `embed_static!` puts them in the binary.
- `Cli::with_csrf()`, `Cli::with_static("/static", "static")`.
- Your own: `axum::middleware::from_fn(..)`.

## Errors

- 403 CSRF, 413 body too large, 429 with `Retry-After`, 503 maintenance, all in the app's [error format](errors.md).

## Traps

- Order matters: `real_ip` comes after `rate_limit` in the code, so it runs before it.
- Each layer needs its `...RouterExt` trait in scope.
- CSRF is for cookie logins. Leave it off for an API with bearer tokens.
- `CsrfLayer` in a form needs `{{ csrf_input | safe }}`; in an upload form it comes before the file input.

## Full guide

[Middleware](https://github.com/ujeenet/rustango/blob/main/docs/middleware.md) · [Security](https://github.com/ujeenet/rustango/blob/main/docs/security.md)
