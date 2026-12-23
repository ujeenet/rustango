# Logging and metrics

Logging writes what your app did, with named fields; metrics are numbers that Prometheus collects to draw graphs. Cargo features: `runtime` (it comes with `manage`) for logging, `admin` for the `/metrics` page; other names: tracing, observability, access log, OpenTelemetry, counters, gauges.

## When to use

- Use `tracing` macros for single events, metrics for "how many" and "how long".
- Don't use `println!` in a server: it has no level, no time and no tenant.

## Cargo feature

`runtime`, `admin` (both on by default).

## Example

```rust
use rustango::auth::access::RouteAccess;
use rustango::metrics::{metrics_router, MetricsRegistry};
use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt};
use rustango::testkit::client::TestClient;

#[tokio::main]
async fn main() {
    // `Cli::with_settings_from_env()` or `Cli::with_logging()` starts the log output.
    tracing::info!(order_id = 42, "order paid");

    let numbers = MetricsRegistry::new();
    numbers.counter("orders_total", &[("shop", "berlin")]).inc();
    numbers.gauge("queue_depth", &[]).set(3.0);
    numbers.histogram("import_seconds", &[]).observe(0.4);

    // Say who may read it. An open page belongs on a private port.
    let app = axum::Router::new()
        .merge(metrics_router(numbers, RouteAccess::allow_anonymous()))
        .access_log(AccessLogLayer::default());
    let page = TestClient::new(app).get("/metrics").send().await.text();
    assert!(page.contains("queue_depth 3"));
}
```

## Options

- `RUST_LOG=info,rustango::sql=debug` picks what you see.
- `[logging]` in the settings: level, format (text or JSON), file, rotation.
- `RouteAccess::superuser()` (`tenancy`) for `/metrics`.
- `AccessLogLayer::default().redact_additional("session_id")`; `RequestIdLayer` gives each request an id.
- `[audit] redact_paths = ["/t/{token}"]` or `.redact_path("/t/{token}")` logs `/t/abc` as `/t/[redacted]`, on the line and the span.

## Errors

None. No output? The guide has a list of reasons, "Nothing is coming out".

## Traps

- The access log hides `token`, `password` and similar words in URLs, not in bodies or in your own `tracing` calls.
- Each process has its own numbers. Add them up in Prometheus.
- Don't use a user id as a label: every new value makes a new line forever.
- A gauge that goes up must go down on every way out, also after an error.

## Full guide

[Logging](https://github.com/ujeenet/rustango/blob/main/docs/logging.md)
