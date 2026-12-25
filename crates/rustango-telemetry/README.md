# rustango-telemetry

See inside a [rustango](https://github.com/ujeenet/rustango) app while it runs: which requests are slow, and where the time
goes. This crate sends traces, metrics and, if you want, logs to any collector that speaks OpenTelemetry.

- One span for each request, named after the route, with your own spans inside it
- One span for each database query, named after its tables, and never the SQL
- Metrics: how many requests, how long, how many are open and, if you want, how big
- The trace's id on each log line
- Traces that go on into the services you call, and join those of callers you trust
- Private by default: no error texts, no log lines, no real paths, no queries
- Any number of pods or processes under one service name: each has an id of its own
- A dead collector never slows a request, and holds up a stop for three seconds at most
- The tenant on each request span, in an app with tenants
- Spans for background jobs, scheduled tasks, the cache, files, mail and sign-ins, without a line in your app
- One line each for calls to other services and for work of your own

## Start

A new project gets all of this from the generator: `cargo rustango new shop --telemetry`. In your own project:

```toml
[dependencies]
rustango-telemetry = "0.2"
```

```rust
#[rustango::main(logging = false)]
async fn main() -> std::process::ExitCode {
    if let Err(e) = run().await {
        eprintln!("Error: {e}");
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let _telemetry = rustango_telemetry::init()?;
    rustango::manage::Cli::new()
        .api(my_app::urls::api())
        .with_health()
        .with_settings_from_env()
        .run()
        .await
}
```

Say where to send it, with the standard variables:

```bash
export OTEL_SERVICE_NAME=shop
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
```

Without an address nothing is sent, and the app works as before.

## More

- [The guide](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md): every option, private data, tenants, and
  what to do when nothing arrives
- [The example app](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry/examples/app): runs with one
  SQLite file
- [The telemetry demo](https://github.com/ujeenet/rustango/tree/main/examples/telemetry_demo): a site with Jaeger,
  Prometheus and Grafana, started with one command
- [Changelog](https://github.com/ujeenet/rustango/blob/main/crates/rustango-telemetry/CHANGELOG.md)

## License

MIT or Apache-2.0, as you prefer.
