# Telemetry

This sends a record of each request (a trace) and request numbers (metrics) to a collector, so you can see where time goes. No Cargo feature of rustango: it is the extra crate `rustango-telemetry`; other names: OpenTelemetry, OTLP, distributed tracing, APM, observability, spans.

## When to use
- To find the slow step of a request, or to follow a request through several services.
- For lines of text use logs; for a Prometheus page use metrics: [logging and metrics](logging-metrics.md).

## Cargo feature
None. The crate: `rustango-telemetry = "0.2"`. A new project: `cargo rustango new shop --telemetry` writes all of it.

## Example
That is all: requests, queries, jobs, `Cli::scheduler` tasks, cache, files, mail and sign-ins get spans, also what `[cache]`, `[mail]` and the disks build. A worker's own `main` needs the same two lines. Keep the name `_telemetry`: with `let _ =` nothing is sent.

```text
#[rustango::main(logging = false)]
async fn main() -> ExitCode { /* as generated: run(), then manage::exit_code */ }
async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let _telemetry = rustango_telemetry::init()?;
    Cli::new().api(urls::api()).with_settings_from_env().run().await
}
```

A handler can add its own spans with `tracing`; they appear inside the request:
```rust
use tracing::Instrument as _;
#[tokio::main]
async fn main() {
    let load = async { "Post number 7" };
    let title = load.instrument(tracing::info_span!("load_title", post = 7)).await;
    assert_eq!(title, "Post number 7");
}
```

## Options
- Variables: `OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318` switches it on; `OTEL_SERVICE_NAME`, `OTEL_EXPORTER_OTLP_HEADERS` (keys), `OTEL_TRACES_SAMPLER`, `OTEL_LOGS_EXPORTER=otlp` (sends the logs too).
- `Setup::new()`: `.trust_callers(["10.0.0.0/8"])`, `.tenant(TenantField::Id)`, `.spans("info,my_app=debug")`, `.span_events(true)`, `.body_sizes(true)` (two more metrics), `.query_spans(false)`, `.query_metrics(true)`, `.max_queries(500)` (default 200 for each request), `.database_system("mariadb")`, `.resource([("deployment.environment.name", "staging")])`, then `.init()?`.
- Each process gets its own `service.instance.id` at every start; many pods or processes share one `OTEL_SERVICE_NAME`. Pod facts on Kubernetes: `OTEL_RESOURCE_ATTRIBUTES=k8s.pod.name=$(POD_NAME)` from the downward API.
- Each ORM query is a span named `SELECT posts`, never with its SQL. After a failed query call `rustango_telemetry::record_db_error(&err)`; wrap a streamed body that queries: `Body::from_stream(rustango_telemetry::in_request(stream))`.
- Log lines inside a request end with its `trace_id` and `span_id` (top-level fields in JSON). `caller_trace_id` is what the visitor sent.
- Calls to other services: `inject(&mut headers)`, never automatic. With rustango's `HttpClient`: `send(&client, Method::GET, url, "prices", with_trace).await?` makes a span and sends the trace id; `Ok` in place of `with_trace` sends none.
- Work outside a request: `task("import", work()).await`, or `tokio::spawn(task("import", work()))`.
- A cache, disk or mailer you build and use directly, after `init()`: `cache::observed(Arc::new(c))`, `storage::observed(..)`, `email::observed(..)` from `rustango`. A router served without `Cli`: `rustango_telemetry::trace(router)`.

## Errors
- "the logs are already set up": write `#[rustango::main(logging = false)]` and remove `.with_logging()`. "speaks only `http/protobuf`": use port 4318, not 4317.

## Traps
- `span_events` and the logs send error texts, and a database error can quote an email address.
- Never list a network with your proxy or load balancer in `trust_callers`: every visitor would be trusted.
- Never set a fixed `service.instance.id` for several copies: their metrics overwrite each other.
- `init()` comes before you build a cache, a disk, a mailer or the routes; else they have no spans, and it warns.
- The admin, login and operator console show as `GET /admin`. `/health`, `/ready`, static files, rate limits and lockouts have no spans.
- From 0.1: remove `traced_queue`, `traced_cache`, `trace_logins()` and the features. Strict jobs (`deny_unknown_fields`, enum, map) that still wait: deploy `.without_key()` on 0.1 first.

## Full guide
[Telemetry](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md)
