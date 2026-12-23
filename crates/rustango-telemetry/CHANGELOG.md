# Changelog

All notable changes to `rustango-telemetry`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

The first version, 0.1.0. It needs rustango 0.98.

### Added

- `init` sets up the logs from `[logging]` and sends traces and metrics to an OpenTelemetry collector over HTTP. The
  standard `OTEL_*` variables say where. Without an address nothing is sent.
- `trace` gives each request of a router one span, named after its route, and four metrics.
- `inject` writes the current trace into the headers of a call to another service.
- `Setup` has the options `settings`, `spans`, `tenant`, `trust_callers` and `span_events`.
- A caller that is not trusted gets a new trace with a link to its own, and cannot decide what is recorded.
- Error texts and log lines stay out unless you ask for them. A span never holds the real path or the query.
- The value of `init` sends what is left when `main` ends, in three seconds at most.
- `traced_queue` (feature `jobs`) gives each run of a job a span, linked to the request that sent it. A run is recorded when
  its request was. A sealed job stays sealed. Works with every queue, also a tenant's. `without_key` is for the first deploy with it and the last.
- `send` calls another service in a span of its own. It sends no trace id; `with_trace` adds it.
- `task` puts a span around work outside a request.
- `traced_cache`, `traced_storage`, `traced_mailer` and `trace_logins` (features `cache`, `storage`, `email`, `login`): time,
  hit and size, or the result of a sign-in. Never a key, a name, an address or an error text.
