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
- `Setup` has the options: `service_name`, `settings`, `spans`, `tenant`, `trust_callers`, `raw_path`, `span_events` and
  `logs`.
- A caller that is not trusted gets a new trace with a link to its own, and cannot decide what is recorded.
- Error texts, log lines, real paths and secret query values stay out unless you ask for them.
- The value of `init` sends what is left when `main` ends, in three seconds at most.
