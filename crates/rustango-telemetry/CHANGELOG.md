# Changelog

All notable changes to `rustango-telemetry`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

Version 0.2.0. `init()` alone now traces the whole app: the wrappers of 0.1 are gone. "Coming from version 0.1" in
[the guide](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md#coming-from-version-01) has a line for each.

### Breaking changes

- Removed: `traced_queue`, `TracedQueue`, `traced_cache`, `traced_storage`, `traced_mailer`, `trace_logins` and the features
  `jobs`, `cache`, `storage`, `email` and `login`. Jobs, cache, files, mail and sign-ins have the same spans without them.
- The link of a job is stored beside its payload, no longer as the key `_trace` inside. Jobs that refuse or keep a key they
  do not know need two deploys: see UPGRADING.md of rustango.
- Job queues that are not rustango's have no spans any more. Use `task` in their worker.
- Cache calls count against `max_queries`, 200 for one request, together with the queries.

### Added

- `Cli`, `server::Builder` and `server::AppBuilder` name the routes themselves. `trace` is only for a router you serve
  without them.
- Each run of a job says the `tenant` it belongs to. A payload that cannot be read is a short red span `undecodable`, and a
  run whose result was thrown away says `lease_lost`.
- Each run of a `Cli::scheduler` task is a trace of its own.
- What rustango builds from `[cache]`, `[mail]` and the disks of the settings has spans too.
- The admin under your own `[admin] url_prefix` is named by that prefix.
- `init` warns when something was built before it and has no spans.
- `let _ = init()` is also said in a process that only runs jobs.

### Fixed

- A job that starts the next one, again and again, was recorded always or never with a ratio sampler. Each run decides anew now.

## [0.1.0] — 2026-12-24

The first version. It needs rustango 0.99.

### Added

- `init` sets up the logs from `[logging]` and sends traces and metrics to an OpenTelemetry collector over HTTP. The
  standard `OTEL_*` variables say where. Without an address nothing is sent.
- `trace` gives each request of a router one span, named after its route. How long requests take and how many are open
  are metrics; how big they are is one with `body_sizes(true)`.
- The admin, the login and the operator console have a span under a short name, such as `GET /admin`. Health checks and
  static files have none. A wrong method, a refused form token, a panic and a time limit are counted.
- A page served by the router's fallback has a span `GET (fallback)`, with its queries inside. A 404 of the fallback has
  none: nobody serves that address.
- Each database query has a span inside its request, named after its words and tables, such as `SELECT posts`. The SQL is
  never sent. One request sends 200 at most, and says how many it left out. What is inside a request waits in a queue
  of its own, so it cannot push a request out. When a queue is full the log says once
  that some spans are not sent.
- `record_db_error` puts the database's error code on the query that failed. `in_request` keeps the queries of a streamed
  answer in their request.
- Log lines in the terminal and the log file name their `trace_id` and `span_id`. The id a visitor sent is on the line as
  `caller_trace_id`.
- `inject` writes the current trace into the headers of a call to another service.
- `Setup` has the options `settings`, `spans`, `tenant`, `trust_callers`, `span_events`, `body_sizes`,
  `query_spans`, `query_metrics`, `max_queries`, `database_system` and `resource`.
- Each process has its own `service.instance.id`, so any number of pods or processes can share one service name. The host
  on a server, the container and the Kubernetes namespace are found without setup. The command line is never sent.
- A caller that is not trusted gets a new trace with a link to its own, and cannot decide what is recorded.
- Error texts and log lines stay out unless you ask for them. A span never holds the real path or the query, and
  the SQL text that sqlx logs never leaves.
- `init` warns when `OTEL_PROPAGATORS` asks for another header than `traceparent`.
- The value of `init` sends what is left when `main` ends, in three seconds at most.
- `traced_queue` (feature `jobs`) gives each run of a job a span, linked to the request that sent it. A run is recorded when
  its request was. A sealed job stays sealed. Works with every queue, also a tenant's. `without_key` is for the first deploy with it and the last.
- `send` calls another service in a span of its own. It sends no trace id; `with_trace` adds it.
- `task` puts a span around work outside a request.
- `traced_cache`, `traced_storage`, `traced_mailer` and `trace_logins` (features `cache`, `storage`, `email`, `login`): time,
  hit and size, or the result of a sign-in. Never a key, a name, an address or an error text.
