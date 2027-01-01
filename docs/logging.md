# Logging

Logs are how a running app tells you what it did. **Rustango** builds on
[`tracing`](https://docs.rs/tracing), so logs are structured: an event carries named fields
(`status=500`, `tenant=acme`) rather than a formatted sentence, so a log
aggregator can filter on them.

A scaffolded project already logs. This page is about the part you tune: what
level, which subsystems, what format, where it goes, and how to tell one
tenant's traffic from another's.

> **New to **Rustango**?** The [glossary](glossary.md) covers the framework's
> building blocks. The logging vocabulary — *level*, *target*, *span* — is
> defined on this page as it comes up.

> **Source:** `rustango::logging` (`setup`, `setup_for_env`, `Setup`,
> `Rotation`, `DEFAULT_FILTER`) — the module is ungated, but every installer
> needs the `runtime` feature. `Setup::from_settings` also needs `config`.
> `rustango::middleware::access_log`, `rustango::middleware::tenant_log`, `rustango::middleware::tracing_layer`
> and `rustango::middleware::request_id` need `manage`, `admin` or `tenancy`.
>
> **Runnable version:** the settings and defaults here are pinned by
> [`logging_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/logging_doc.rs)
> (`cargo test -p rustango --test logging_doc`), the file sink by
> [`logging_file_appender_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/logging_file_appender_live.rs),
> and the access log's tenant field by
> [`access_log_tenant_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/access_log_tenant_sqlite_live.rs).

## Table of contents

- [What you already have](#what-you-already-have)
- [Levels, and the filter that picks them](#levels-and-the-filter-that-picks-them)
- [Targets — naming the subsystem](#targets--naming-the-subsystem)
- [Choosing a format](#choosing-a-format)
- [Configuring logging from settings](#configuring-logging-from-settings)
- [Writing to a file](#writing-to-a-file)
- [The access log](#the-access-log)
- [Which tenant was that?](#which-tenant-was-that)
- [Metrics for Prometheus](#metrics-for-prometheus)
- [Request spans and OpenTelemetry](#request-spans-and-opentelemetry)
- [Logging in tests](#logging-in-tests)
- [Nothing is coming out](#nothing-is-coming-out)

---

## Metrics for Prometheus

Prometheus is a tool that visits a page of numbers every few seconds and draws graphs from them. `MetricsRegistry` collects counters (numbers that only go up), gauges (numbers that go up and down, like a fuel gauge) and histograms (how long things took), and `metrics_router` serves them at `/metrics`.

```rust
use rustango::auth::access::RouteAccess;
use rustango::metrics::{metrics_router, MetricsRegistry};

let reg = MetricsRegistry::new();
let app = axum::Router::new().merge(metrics_router(reg.clone(), RouteAccess::allow_anonymous()));

reg.counter("http_requests_total", &[("path", "/api/posts"), ("status", "200")]).inc();
reg.histogram("http_request_duration_seconds", &[("path", "/api/posts")]).observe(0.024);
```

You must say who may read `/metrics`. `RouteAccess::allow_anonymous()` lets anyone who reaches the port in, so serve it on an internal port; `RouteAccess::superuser()` (with `tenancy`) needs a signed-in superuser. The histogram buckets run from 5 ms to 10 s. There are no summaries: compute quantiles in Prometheus. `metrics_router` needs the `admin` feature.

### Gauges

Use a gauge for what is true right now: jobs waiting, open connections, free disk space.

```rust
// Set it when you know the number.
let depth = reg.gauge("queue_depth", &[("queue", "mail")]);
depth.set(12.0);

// Or count what comes and goes.
let open = reg.gauge("uploads_open", &[]);
open.inc(); // an upload starts
open.dec(); // it ends
```

`/metrics` then shows:

```text
# TYPE queue_depth gauge
queue_depth{queue="mail"} 12
# TYPE uploads_open gauge
uploads_open 0
```

- A gauge starts at 0 and may go below 0. `value()` reads it.
- The same name and labels give you the same gauge, so you can ask for it again anywhere.
- Call `dec()` on every way out, also after an error. A missed one leaves the number too high until a restart.
- Each process has its own gauges. With three servers, add them up in Prometheus: `sum(uploads_open)`.
- Use a counter for what only grows, such as requests served. Give a gauge and a counter different names.

---

## What you already have

`#[rustango::main]` installs a subscriber before your code runs. A scaffolded
project gets it for free, which is why `cargo run` prints logs without any
setup call:

```rust,ignore
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A `tracing_subscriber::fmt` subscriber is already installed here.
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

It uses `RUST_LOG` when set, and `info,sqlx=warn` when not — the value of
`rustango::logging::DEFAULT_FILTER`. That default is deliberate: sqlx logs
every statement at `info`, so an unfiltered `info` buries your own events under
SQL.

For JSON logs set `RUSTANGO__LOGGING__FORMAT=json` (also `pretty`, `compact`,
`full`). Like `RUST_LOG`, it is read from the environment, else from `./.env`.

To configure anything beyond the level, install a subscriber yourself. Every
installer is idempotent (`try_init` underneath), so an extra call is a no-op
rather than a panic:

```rust,ignore
fn main() {
    rustango::logging::setup();   // full, env-filter, "info,sqlx=warn"
    // ...
}
```

## Levels, and the filter that picks them

Five levels, quietest last: `error`, `warn`, `info`, `debug`, `trace`. A filter
names the maximum verbosity you want, globally or per module:

```sh
RUST_LOG=info                                  # everything at info and above
RUST_LOG=debug,sqlx=warn,hyper=warn            # debug for you, quiet deps
RUST_LOG=warn,rustango::tenancy=debug          # one subsystem, loudly
RUST_LOG=rustango=info                         # only the framework
```

Set the fallback for when `RUST_LOG` is absent — which is most production
deployments, where the filter belongs in config rather than the environment:

```rust,ignore
rustango::logging::Setup::new()
    .with_default_env_filter("info,sqlx=warn,hyper=warn")
    .install();
```

`RUST_LOG` always wins over that fallback. There is no way to configure a
filter that the environment cannot override, by design — an operator
debugging a live incident should not have to ship a build.

**Which level to expect where.** Framework `warn` events tend to share a shape
worth alerting on: *rustango did something other than what you asked*. An
unknown `format` in your settings, an index clause dropped because the backend
can't express it, an admin route that collided and was skipped, an `update`
call with an empty field list — each of those continues, and the `warn` is the
only sign it did.

## Targets — naming the subsystem

Every event carries a **target**, which is what `RUST_LOG=<target>=<level>`
matches on. Framework events live under the `rustango::` root, so
`RUST_LOG=rustango=warn` reaches all of them:

| Target | What it covers |
|---|---|
| `rustango::admin` | Admin routing and registration |
| `rustango::admin::audit` | Audit-log writes |
| `rustango::admin::sso` | Admin SSO |
| `rustango::atomic_request` | A request transaction that lost a conflict (503), or a write refused for an unresolved tenant |
| `rustango::cache` | Cache backends |
| `rustango::cache_page` | Page-cache middleware |
| `rustango::cors` | CORS policy decisions |
| `rustango_dynmodels` | Runtime models: a view whose own codenames the router's codename check still gates |
| `rustango::email::smtp` | SMTP transport |
| `rustango::email_jobs` | Two queues on one jobs table given different mailers |
| `rustango::error` | The cause behind a 5xx, which the response body withholds, such as an access check that failed on a database error |
| `rustango::errors` | An error-page template that failed to render, or a template dir that did not load |
| `rustango::http` | A failed renewal of an outgoing API's access token |
| `rustango::http::errors` | A framework error rendered in the app's error format (`debug`) |
| `rustango::auth` | An audit row of an account action, such as a password change, that was not written |
| `rustango::auth_flows` | Single-use auth links refused by the cache |
| `rustango::aead` | A blank previous secret key, or a dev secret key that cannot be saved |
| `rustango::hmac_auth` | HMAC request auth setup |
| `rustango::humanize` | Humanize filters |
| `rustango::i18n` | Translation keys kept out of the database, catalog reloads that failed |
| `rustango::jobs` | Background job queues |
| `rustango::jobs::pg` | Database job queue: start, pickup errors, a table without its `context` column |
| `rustango::jobs::runs` | Run history: a row that was not written, a clean-up that failed |
| `rustango::jti_store` | The in-memory JWT revocation store is full |
| `rustango::login` | Login throttle and lockout state a tenant purge could not clear |
| `rustango::logging` | This subsystem's own warnings |
| `rustango::manage` | `manage` verbs |
| `rustango::mcp` | A skill was given a tool this process has not registered; a stream that gets no list changes from other processes |
| `rustango::media::auth` | Media-router authorization refusals |
| `rustango::messages` | Flash messages |
| `rustango::migrate` | Migration runner |
| `rustango::object_permissions` | "view" hook scan cap reached on a list |
| `rustango::outbound` | Checked outbound calls (SSO, Slack, webhooks) |
| `rustango::passkey` | Passkey challenges refused by the cache |
| `rustango::passwords` | Password-hash upgrades on login |
| `rustango::rate_limit` | Rate limiting |
| `rustango::real_ip` | Forwarded headers sent without trusted proxies |
| `rustango::request_timeout` | Per-request timeout |
| `rustango::scheduler` | Cron / scheduled tasks |
| `rustango::security_stores` | Security stores that count per process at boot, and a `[cache]` Redis that could not be reached |
| `rustango::semaphore` | `Semaphore` permits that could not be renewed or were lost |
| `rustango::server` | Server boot and shutdown |
| `rustango::session` | Session and secret key files: loaded, generated, permissions tightened |
| `rustango::shutdown` | Signal handling and shutdown hooks |
| `rustango::sql` | Query execution |
| `rustango::sql::pool` | Connection pool: failed pings, `after_connect` errors, SQLite WAL checkpoints |
| `rustango::sql::lock` | Row-lock clauses |
| `rustango::sse` | `KeyedEventBus` events from another process that could not be read |
| `rustango::sse::pg` | `ClusterEventBus::connect_postgres`: a lost or failed `LISTEN` connection |
| `rustango::sse::table` | `ClusterEventBus::table`: failed polls, and events with a bad signature |
| `rustango::sql::temp` | Temp-table cleanup of an unfinished `TempConn` |
| `rustango::sso` | SSO account linking |
| `rustango::sso::landing` | SSO landing rules: a skipped rule (id and tenant only) or an unreadable rules table |
| `rustango::stamped_cache` | `StampedCache`: the shared cache failed, or an invalidation was lost |
| `rustango::static_files` | Static-file mounts |
| `rustango::storage` | Disks from the settings: an S3 disk without keys |
| `rustango::template_views` | Template-backed views |
| `rustango::tenancy` | Tenancy, general |
| `rustango::tenancy::admin` | Tenant admin |
| `rustango::tenancy::audit` | Tenant changes that could not be written to the audit log |
| `rustango::tenancy::decommission` | Tenant decommission and purge |
| `rustango::tenancy::first_admin` | A new tenant's first admin and its link |
| `rustango::tenancy::login` | Tenant user sign-in field and email checks |
| `rustango::tenancy::logins` | Tenant database logins: adopt, rotate, definer objects |
| `rustango::tenancy::migrate_run` | Per-tenant migrations |
| `rustango::tenancy::operation` | Tenant purge and password rotation runs |
| `rustango::tenancy::operator_console` | Operator console |
| `rustango::tenancy::pools` | Tenant pool lifecycle |
| `rustango::tenancy::provision` | Tenant provisioning |
| `rustango::tenancy::provision_webhook` | Provisioning webhooks |
| `rustango::tenancy::resolver` | Tenant resolution |
| `rustango::tenancy::secrets` | Sealed tenant secrets |
| `rustango::tenancy::server_admin` | Tenant databases made on a saved server |
| `rustango::tenancy::sso` | Tenant SSO |
| `rustango::tenancy::sweep` | Retention sweeps |
| `rustango::tenancy::totp` | Tenant users' two-factor devices and code step |
| `rustango::viewset` | ViewSets mounted with open write actions |
| `rustango::workers` | `run-workers`: start and a periodic heartbeat |

Console changes also go to `rustango::tenancy::operator_console::action`,
one event per change, so `RUST_LOG=rustango::tenancy::operator_console::action=info`
shows them alone.

Those are the subsystem targets. Every other framework event pins the module
path it was written in, which gives the same shape — `rustango::access_log` and
`rustango::tracing_layer` are reachable exactly like the rows above, and keep
their target when code moves.

> **A target is a string, not a path.** `target: "crate::cache"` compiles
> happily and then sits in a namespace no filter matches. Forty-eight call
> sites had drifted that way before
> [`tracing_targets.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/tracing_targets.rs)
> started failing the build over it. If you add targets in your own code, use
> your crate's real name.

## Choosing a format

| Format | Use for | How |
|---|---|---|
| `full` | The default — one line per event, with span context | default |
| `pretty` | Development — multi-line, one field per line, source location | `.with_format(Format::Pretty)` |
| `compact` | Development — terser single line, span fields at the end | `.with_format(Format::Compact)` |
| `json` | Production — one object per event, for Loki / CloudWatch / Datadog | `.json()` |

All four render differently.

### Colour

Colour is on when stdout is a terminal, and off when it is not — piping
to a file or running under CI needs no configuration. `NO_COLOR` is
honoured. `json` and the file sink are never coloured.

| `color` | Behaviour |
|---|---|
| `auto` | Colour iff stdout is a terminal and `NO_COLOR` is unset. The default |
| `always` | Colour even when piped |
| `never` | Never colour |

```rust,ignore
rustango::logging::Setup::new()
    .json()
    .with_default_env_filter("info")
    .install();
```

Or let the tier decide. `setup_for_env()` reads `RUSTANGO_ENV` and picks JSON
when it is `prod` or `production`, `full` otherwise:

```rust,ignore
rustango::logging::setup_for_env();
```

Two display knobs are worth knowing: `.with_line_numbers()` adds source
locations (useful in dev, noisy in prod), and `.without_targets()` hides the
target column — do that only if you have given up on filtering by it.
`.with_thread_ids()` adds the thread id, and `.with_color(Color::Never)` sets
colour in code. Under `#[rustango::main]` colour always follows the `auto`
rule, because the macro installs first.

A management verb (`dumpdata`, `migrate`, …) sends terminal logs to stderr,
so its stdout stays clean: `cargo run -- dumpdata > fixtures.json` works.
The server keeps logging to stdout.

> Each format value reaches its own formatter. `compact` used to be
> accepted and then render as the default — that is fixed.

## Configuring logging from settings

Everything above has a TOML equivalent, so a deployment can change its logging
without a rebuild. The section is `[logging]`:

```toml
# config/dev_settings.toml
[logging]
level             = "info,sqlx=warn"
format            = "pretty"
color             = "auto"
with_line_numbers = true
```

```toml
# config/prod_settings.toml
[logging]
level         = "info"
format        = "json"
file_dir      = "/var/log/myapp"
file_prefix   = "app"
file_rotation = "daily"
```

| Key | Type | Default | Notes |
|---|---|---|---|
| `level` | string | `info,sqlx=warn` | `RUST_LOG` syntax. Used only when `RUST_LOG` is unset |
| `format` | string | `full` | `full` / `pretty` / `compact` / `json`. Unknown values fall back to `full` with a `warn` |
| `color` | string | `auto` | `auto` / `always` / `never`. `auto` colours only a terminal, and honours `NO_COLOR` |
| `access_log` | bool | `true` | One line per request, plus the span that carries `tenant` into handler events |
| `with_thread_ids` | bool | `false` | Thread id on every event |
| `with_line_numbers` | bool | `false` | Source line on every event |
| `without_targets` | bool | `false` | Hide the target column |
| `file_dir` | string | unset | Set it to turn the file sink on |
| `file_prefix` | string | `app` | Filename stem |
| `file_rotation` | string | `daily` | `daily` / `hourly` / `minutely` / `never`. Unknown values fall back to `daily` with a `warn` |
| `file_only` | bool | `false` | Drop stdout. No-op unless `file_dir` is set |

Apply it with one call on the `Cli`:

```rust,ignore
rustango::manage::Cli::new()
    .with_settings_from_env()
    .with_logging()               // installs from Settings.logging
    .api(urls::api())
    .run()
    .await
```

`with_logging()` is opt-in — default off, so a project that calls
`logging::setup()` itself doesn't get a second installer. Order in the chain
doesn't matter: the install happens at `run()`, against the final settings.

> **Tell `#[rustango::main]` to step aside.** The macro installs a subscriber
> before the runtime is even built, and every installer uses `try_init`, so the
> first one wins. Pass `logging = false` and yours installs first:
>
> ```rust,ignore
> #[rustango::main(logging = false)]
> async fn main() -> Result<(), Box<dyn std::error::Error>> {
>     rustango::manage::Cli::new()
>         .with_settings_from_env()
>         .with_logging()
>         .run().await
> }
> ```
>
> Without it the `[logging]` section is read and discarded. That used to be
> silent; `install()` now warns on stderr and through `tracing` when it finds a
> subscriber already in place.

Any key can be overridden per-deployment with an environment variable, using
the section and key as path segments:

```sh
RUSTANGO__LOGGING__LEVEL=debug
RUSTANGO__LOGGING__FORMAT=json
```

To build the subscriber yourself from the same section — when you need the
returned guard, see below — use `Setup::from_settings`:

```rust,ignore
let settings = rustango::config::Settings::load_from_env()?;
let _guard = rustango::logging::Setup::from_settings(&settings.logging).install();
```

## Writing to a file

Logs go to stdout unless you ask otherwise, which is right for a container.
When you need files, `with_file` tees to a rolling appender:

```rust,ignore
use rustango::logging::{Rotation, Setup};

let _guard = Setup::new()
    .json()
    .with_file("/var/log/myapp", "app", Rotation::Daily)
    .install();
```

Files land at `{dir}/{prefix}.YYYY-MM-DD` for `Daily`, and the directory is
created on first write. `Rotation` is `Daily`, `Hourly`, `Minutely` or `Never`.
Add `.file_only()` to drop the stdout layer — for a headless worker or a
daemonized process, where nothing reads stdout anyway.

> **Keep the guard alive.** `install()` returns
> `Option<tracing_appender::non_blocking::WorkerGuard>` — `Some` when a file
> sink is configured. The file writer is non-blocking, so a stalled disk can't
> pause request handling; the cost is that buffered events are flushed when the
> guard drops. Bind it for the life of the process (a `static`, a `OnceLock`,
> or a `let` in `main` that outlives everything). `let _ = ...install();`
> drops it immediately and you lose writes. `Cli::with_logging()` holds it for
> you.

## The access log

One event per completed request, with the fields an operator greps:

```rust,ignore
use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt};

let app = router.access_log(AccessLogLayer::default());
```

```text
INFO rustango::access_log: http.request.method=GET url.path=/api/posts url.query=page=2 http.response.status_code=200 duration_ms=12.4 client.address=192.0.2.1 tenant=acme
```

The level carries meaning, so alerting can key on it:

| Condition | Level |
|---|---|
| Normal response | `info` |
| Status >= 400 | `warn` |
| Slower than `slow_threshold_ms` (default 1000) | `warn`, message `slow request` |

Tuning:

```rust,ignore
AccessLogLayer::default()
    .errors_only()               // skip 2xx/3xx entirely
    .slow_threshold_ms(250)      // what counts as slow
    .without_ip()                // omit the client IP
    .use_real_ip(true)           // TrustedRealIp from RealIpLayer, never raw headers
    .skip_paths(["/health", "/ready"]) // no line for probes; matches whole segments
```

`RealIpLayer` must run before the access log. With `server::Builder`, pass it
to `.real_ip(layer)`; a layer on the api router runs too late.

Credential-bearing query params are masked with `[redacted]` before the line is
written. A key is masked when it holds a secret word, matched by word, so
`api_key`, `reset_token` and `X-Api-Key` all count. The words include
`password`, `pass`, `pwd`, `token`, `jwt`, `secret`, `key`, `signature`,
`auth`, `credential`, `cookie`, `session`, `otp`, plus the OAuth names `code`,
`state` and `assertion`. Extend with `.redact_additional("ref")`, or replace
the whole list with `.redact(vec![...])`; the credential words (`password`, `passwd`,
`token`, `secret`, `api_key`, `encryption_key`, ...), `signature` and `code`
stay masked either way, also inside a joined key (`secretary` contains
`secret`), and a custom list cannot undo that. The request span's `url.query` is masked the same way.
This covers query strings, and the path parts you list (next section); see
[security.md](security.md#keeping-secrets-out-of-your-logs) for the rest.

### Masking more query parameters from settings

Does your app pass `?ref=abc` and you want that hidden too? Add the name to `[audit]` instead of changing code:

```toml
[audit]
redact_query_params = ["ref", "invite"]
```

These names are added to the built-in list, never in place of it. Pass the loaded settings to the layer with `AccessLogLayer::default().with_audit_settings(&settings.audit)`. The request span's `url.query` uses the same list.

### Hiding secrets in the path

Some links carry a secret inside the path, not after the `?`. Think of an
unsubscribe link like `/t/abc123secret`: anyone who reads the log can click it.
List the path shape, written like the route, and each `{…}` part is logged as
`[redacted]`:

```toml
[audit]
redact_paths = ["/t/{token}", "/files/{id}/{signature}", "/dl/{*path}"]
```

Now `/t/abc123secret` is logged as `/t/[redacted]`. Plain parts like `t` must
match exactly. `{*path}` hides everything after it. A path that matches no
shape is logged as it is. In code, use
`AccessLogLayer::default().redact_path("/t/{token}")`. The request span's
`url.path` hides the same parts, also when the access log is off.

The list is not taken from your routes: the log runs before the router picks
one. So add a shape here when you add a route with a secret in its path.

The error line of a handler that panics hides the same parts. Your own
`tracing` calls do not use the list: don't log the path there.

## Which tenant was that?

`tenant` names the tenant the request resolved to, and is `-` when none did —
an apex-domain or operator-console request, or a single-tenant app. It is never
blank, so "no tenant" reads differently from a field that went missing.

Nothing to wire: `ChainResolver` publishes the identity when it resolves one,
and the access log reads it back. The mechanism is
[`rustango::middleware::tenant_log`](https://docs.rs/rustango/latest/rustango/middleware/tenant_log/),
a per-request slot that exists because tenant identity lives in an extractor —
inside the handler, below the middleware that needs to log it.

The slug is operator-chosen and is often the customer's name. When logs leave
your infrastructure, label by id instead:

```rust,ignore
use rustango::middleware::access_log::{AccessLogLayer, TenantField};

AccessLogLayer::default().tenant_field(TenantField::Id)     // tenant=42
AccessLogLayer::default().tenant_field(TenantField::Both)   // tenant=acme#42
AccessLogLayer::default().tenant_field(TenantField::Off)    // tenant=-
```

> **The request path only.** A background job runs outside the request that
> enqueued it and has no tenant to log — the slot is per-task and
> `tokio::spawn` does not inherit it. This is a known gap.

## Request spans and OpenTelemetry

`TracingLayer` wraps each request in a span using the
[OpenTelemetry v1.30 semantic conventions](https://opentelemetry.io/docs/specs/semconv/http/http-spans/),
so a collector needs no attribute-renaming rules:

```rust,ignore
use rustango::middleware::tracing_layer::TracingLayer;
use tower::ServiceBuilder;

let app = ServiceBuilder::new().layer(TracingLayer::new()).service(router);
```

The span carries `http.request.method`, `url.path`, `url.query`,
`network.protocol.version`, `user_agent.original`,
`http.response.status_code`, `http.response.body.size`, `duration_ms`, and
`tenant` / `org_id` once a tenant resolves. When the request arrives with a W3C
`traceparent` header, `trace_id`, `parent_span_id` and `trace_flags` are
recorded too, so you can search the logs for a trace. They are plain fields: an
OpenTelemetry layer does not join the trace from them. To send traces to a
collector and to join them, use the add-on crate
[`rustango-telemetry`](telemetry.md).

Two lines at the start come from the target `rustango::observe`. `traced` says
which parts of the app are watched. `OTEL_EXPORTER_OTLP_ENDPOINT is set, but
nothing is traced` says that you named a collector, but this program does not
use the crate.

Status, body size and duration are recorded when the response comes back,
after the request's events are already written. The `fmt` subscriber prints
span fields only on events, so it never shows those three. Read them from the
access-log line, or from an OpenTelemetry layer, which reads the span when it
closes.

This layer earns its keep through the tenant field: because the fields sit on
the *span*, every event emitted during the request — including the ORM's —
carries them in span context, with no subsystem knowing what a tenant is.

**`Cli` installs it for you**, on every serving path, together with the access
log.

`[logging] access_log = false` turns off **the access log only**. The request
span and the `X-Request-Id` header stay mounted. That setting names the log,
and the service it exists for — one logging requests at the edge — is precisely
the one that still wants trace context and request correlation.

`server::Builder` mounts them too when `Cli` hands it the configuration, which
it does on the tenancy serving paths — the tenant admin and the operator
console are behind a Host dispatch the api router never sees, so the layers go
on the outermost router rather than on the one you pass in. Building a
`server::Builder` entirely by hand mounts none of the layers `Cli` adds:
call `.observability(..)` for the span and access log, and `.security_headers(..)`,
`.allowed_hosts(..)` and `.ssl_redirect(..)` for the `[security]` layers — each
is off until you do.

## Logging in tests

Installers use `try_init`, so calling `logging::setup()` from a test is safe
even when another test already installed one. For asserting on output, prefer a
scoped subscriber over a global one:

```rust,ignore
let subscriber = tracing_subscriber::fmt()
    .with_writer(make_writer)
    .with_max_level(tracing::Level::INFO)
    .finish();
let _guard = tracing::subscriber::set_default(subscriber);
```

`set_default` is thread-local and returns a guard that restores the previous
subscriber, so parallel tests don't fight. `#[tokio::test]` runs a
current-thread runtime, which keeps the whole future on the thread the guard
covers.

## Nothing is coming out

- **`RUST_LOG` set, still silent.** The filter is read once, at install. Setting
  the variable after `setup()` has run changes nothing.
- **Your own crate is quiet at `info`.** `RUST_LOG=info` applies to every
  target; if you set `RUST_LOG=rustango=info` you filtered your own code out.
  Name both: `RUST_LOG=info,rustango=warn`.
- **A filter on `crate::something` matches nothing.** Targets are strings; see
  the note under [Targets](#targets--naming-the-subsystem).
- **File is empty after a crash.** The guard from `install()` was dropped, or
  the process died before the appender flushed. See
  [Writing to a file](#writing-to-a-file).
- **Two subscribers, second one ignored.** `try_init` means first install wins.
  If you call `logging::setup()` *and* `Cli::with_logging()`, the
  settings-driven one loses. `install()` warns when this happens — look for
  `logging setup ignored` on stderr. Under `#[rustango::main]`, add
  `logging = false`.
