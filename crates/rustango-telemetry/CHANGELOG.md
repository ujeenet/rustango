# Changelog

All notable changes to `rustango-telemetry`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

## [0.2.2] — 2027-01-01

It goes with rustango 0.99.6.

### Fixed

- The new command `update-skill` writes its logs to stderr, as the other commands do.

## [0.2.1] — 2026-12-31

It needs rustango 0.99.5.

### Fixed

- Only `/health` and `/ready` themselves are left out of the traces, not pages below them.
- Spans name the table of every framework query, not only of some.

## [0.2.0] — 2026-12-26

It needs rustango 0.99.2. What to change is in [the guide](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md#coming-from-version-01).

### Breaking changes

- Removed: `traced_queue`, `TracedQueue`, `traced_cache`, `traced_storage`, `traced_mailer` and `trace_logins`; `init()` traces the same work.
- Removed: the features `jobs`, `cache`, `storage`, `email` and `login`.
- Jobs: the link to the sending request is stored beside the payload, not as the key `_trace` inside it.
- Jobs: a payload that refuses or keeps unknown keys needs two deploys; see UPGRADING.md of rustango.
- Jobs: a queue that is not rustango's has no spans; use `task` in its worker.
- Cache: calls count against `max_queries` (200 per request) together with the queries.

### Added

- Requests: `Cli`, `server::Builder` and `server::AppBuilder` name the routes; `trace` is only for a router served without them.
- Requests: the admin under your own `[admin] url_prefix` is named by that prefix.
- Jobs: each run has the `tenant` it belongs to.
- Jobs: an unreadable payload is a red span `undecodable`, and a run whose result was thrown away has `lease_lost`.
- Scheduler: each run of a `Cli::scheduler` task is its own trace.
- Setup: the cache, mailer and disks built from the settings have spans.
- Setup: `init` warns when something was built before it and has no spans.
- Setup: a process that only runs jobs also warns about `let _ = init()`.

### Fixed

- Jobs: with a ratio sampler, a job that keeps starting the next one is sampled anew on each run.

## [0.1.0] — 2026-12-24

The first version; it needs rustango 0.99.

### Added

- Setup: `init` sets up logs from `[logging]` and sends traces and metrics over OTLP HTTP, per `OTEL_*` variables.
- Setup: without a collector address nothing is sent.
- Setup: `Setup` options are `settings`, `spans`, `tenant`, `trust_callers`, `span_events`, `body_sizes`.
- Setup: more `Setup` options are `query_spans`, `query_metrics`, `max_queries`, `database_system`, `resource`.
- Setup: each process has its own `service.instance.id`; host, container and Kubernetes namespace are detected.
- Setup: `init` warns when `OTEL_PROPAGATORS` asks for a header other than `traceparent`.
- Setup: dropping the `init` value sends remaining data for at most three seconds.
- Requests: `trace` gives each request a span named after its route, with duration and in-flight metrics.
- Requests: `body_sizes(true)` adds body size metrics.
- Requests: admin, login and operator console spans use short names such as `GET /admin`; health checks and static files have none.
- Requests: wrong methods, refused form tokens, panics and time limits are counted.
- Requests: fallback pages get a `GET (fallback)` span; fallback 404s get none.
- Database: each query has a span in its request, named such as `SELECT posts`.
- Database: a request sends at most 200 query spans and reports how many were left out.
- Database: query spans have their own queue, and a full queue logs once that spans are dropped.
- Database: `record_db_error` adds the database error code, and `in_request` keeps streamed-answer queries in their request.
- Logs: terminal and file lines carry `trace_id` and `span_id`; a visitor's id is `caller_trace_id`.
- Propagation: `inject` writes the current trace into outgoing headers.
- Propagation: `send` calls a service in its own span without a trace id unless `with_trace` is used.
- Propagation: an untrusted caller gets a new linked trace and cannot decide what is recorded.
- Privacy: SQL text, real paths, queries and the command line are never sent; error texts and log lines are opt-in.
- Jobs: `traced_queue` (feature `jobs`) spans each job run, linked to the sending request and recorded when it was.
- Jobs: `traced_queue` works with any queue, including a tenant's; sealed jobs stay sealed.
- Jobs: use `without_key` for the first and last deploy with `traced_queue`.
- Tracing: `task` puts a span around work outside a request.
- Tracing: `traced_cache`, `traced_storage`, `traced_mailer` and `trace_logins` record time, hit, size or sign-in result.
- Tracing: they need features `cache`, `storage`, `email`, `login` and record no keys, names, addresses or error texts.
