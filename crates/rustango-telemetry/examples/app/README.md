# The example app of rustango-telemetry

Two pages whose requests go to a collector. The guide in `docs/telemetry.md` quotes `main.rs`.

This is the small example, to read. To see Jaeger, Prometheus and Grafana at work, start the big one:
[`examples/telemetry_demo`](../../../../examples/telemetry_demo).

Start something that shows traces, for example Jaeger:

```bash
docker run --rm -p 16686:16686 -p 4318:4318 jaegertracing/jaeger:2.23.0
```

Then run the app from `crates/rustango-telemetry`. It makes `telemetry-demo.db` in that folder and needs no database
server.

```bash
export OTEL_SERVICE_NAME=demo
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_METRICS_EXPORTER=none    # Jaeger stores traces only
cargo run --example app --features sqlite
```

Ask for a page:

```bash
curl http://localhost:8080/posts/7
curl http://localhost:8080/broken
```

Wait five seconds, then open <http://localhost:16686> and choose the service `demo`.
