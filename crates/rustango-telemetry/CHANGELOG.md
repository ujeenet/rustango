# Changelog

All notable changes to `rustango-telemetry`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

The first version, 0.1.0. It needs rustango 0.98.

### Added

- `init` sets up the logs from `[logging]` and sends traces and metrics to an OpenTelemetry collector over HTTP. The
  standard `OTEL_*` variables say where. Without an address nothing is sent.
- `trace` gives each request of a router one span, named after its route. How long requests take and how many are open
  are metrics; how big they are is one with `body_sizes(true)`.
- The admin, the login and the operator console have a span under a short name, such as `GET /admin`. Health checks and
  static files have none. A wrong method, a refused form token, a panic and a time limit are counted.
- `inject` writes the current trace into the headers of a call to another service.
- `Setup` has the options `settings`, `spans`, `tenant`, `trust_callers`, `span_events`, `body_sizes` and
  `resource`.
- Each process has its own `service.instance.id`, so any number of pods or processes can share one service name. The host
  on a server, the container and the Kubernetes namespace are found without setup. The command line is never sent.
- A caller that is not trusted gets a new trace with a link to its own, and cannot decide what is recorded.
- Error texts and log lines stay out unless you ask for them. A span never holds the real path or the query, and
  the SQL text that sqlx logs never leaves.
- The value of `init` sends what is left when `main` ends, in three seconds at most.
