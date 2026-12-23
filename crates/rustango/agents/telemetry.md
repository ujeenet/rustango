# Telemetry

This sends a record of each request (a trace) and request numbers (metrics) to a collector, so you can see where time goes. No Cargo feature of rustango: it is the extra crate `rustango-telemetry`; other names: OpenTelemetry, OTLP, distributed tracing, APM, observability, spans.

## When to use

- To find the slow step of a request, or to follow a request through several services.
- For lines of text use logs; for a Prometheus page use metrics: [logging and metrics](logging-metrics.md).

## Cargo feature

None. The crate:

```toml
rustango-telemetry = "0.1"
```

## Example

`run()` sets it up, after the `.env` file. Keep the name `_telemetry`: with `let _ =` nothing is sent.

```text
#[rustango::main(logging = false)]
async fn main() -> ExitCode { /* as generated: run(), then manage::exit_code */ }

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let _telemetry = rustango_telemetry::init()?;
    Cli::new().api(rustango_telemetry::trace(urls::api()))
        .with_settings_from_env().run().await
}
```

A handler can add its own spans with `tracing`; they appear inside the request:

```rust
use tracing::Instrument as _;

async fn show_post() -> String {
    let load = async { "Post number 7".to_owned() };
    load.instrument(tracing::info_span!("load_title", post = 7)).await
}

#[tokio::main]
async fn main() {
    assert_eq!(show_post().await, "Post number 7");
}
```

## Options

- Variables: `OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318` switches it on; `OTEL_SERVICE_NAME`, `OTEL_EXPORTER_OTLP_HEADERS` (keys), `OTEL_TRACES_SAMPLER`, `OTEL_LOGS_EXPORTER=otlp` (sends the logs too).
- `Setup::new()`: `.trust_callers(["10.0.0.0/8"])`, `.tenant(TenantField::Id)`, `.spans("info,my_app=debug")`, `.span_events(true)`, then `.init()?`.
- Calls to other services: `inject(&mut headers)`, never automatic. With rustango's `HttpClient`: `send(&client, Method::GET, url, "prices", with_trace).await?` makes a span and sends the trace id; `Ok` in place of `with_trace` sends none.
- Work outside a request: `task("import", work()).await`, or `tokio::spawn(task("import", work()))`.
- Wrap once where you build it, with the crate's feature of that name: `jobs`: `traced_queue(queue)`, `cache`: `traced_cache(Arc::new(cache))`, `storage`: `traced_storage(..)`, `email`: `traced_mailer(..)`, `login`: `trace_logins()` after `init()`. For the cache also `postgres`, `mysql` or `sqlite`.
- Tenants: `traced_queue(jobs.clone()).register::<J>().await`, then `traced_queue(jobs.on(&tenant)).dispatch(&job).await?`.

## Errors

- "the logs are already set up": write `#[rustango::main(logging = false)]` and remove `.with_logging()`. "speaks only `http/protobuf`": use port 4318, not 4317.

## Traps

- `span_events` and the logs send error texts, and a database error can quote an email address.
- Never list a network with your proxy or load balancer in `trust_callers`: every visitor would be trusted.
- Only routes given to `trace()` are traced, not the admin or `nest_with`.
- After `traced_queue` handlers take `Extension<Arc<TracedQueue<DatabaseJobQueue>>>`; the old type compiles and answers 500.
- Register and send jobs through the wrapper: the payload gets a key `_trace`. In a running app deploy `traced_queue(q).without_key()` first, then without it; the reverse to remove it. Else strict payloads fail on old workers.

## Full guide

[Telemetry](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md)
