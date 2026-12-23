# Telemetry

A user writes: "The page was slow this morning." Which page? Slow where, in your code, in the database or in another
service? **Telemetry** is data your app sends out about itself, so you can answer such questions without guessing. The
add-on crate `rustango-telemetry` sends it to a program that stores it and draws it.

Think of a parcel with a tracking number. You see every stop it made and how long it waited there. This crate gives each
request a tracking number. (Unlike some parcels, the request really does arrive.)

> **New to a term here?** *trace*, *span*, *metric*, *collector*, *tenant*, *middleware* — see the
> [glossary](glossary.md).

> **Source:** the crate [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry)
> (`init`, `trace`, `inject`, `send`, `task`, `traced_queue`, `Setup`, `Telemetry`, `Error`).
>
> **Runnable version:** the
> [example app](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry/examples/app). It needs no
> database server: it makes one SQLite file.

## Table of contents

- [Four words first](#four-words-first)
- [When to use it, and when not](#when-to-use-it-and-when-not)
- [Set it up](#set-it-up)
- [Try the example app](#try-the-example-app)
- [What is sent](#what-is-sent)
- [Your own spans](#your-own-spans)
- [Calls to other services](#calls-to-other-services)
- [Calls from other services](#calls-from-other-services)
- [Jobs, cache, files, mail and sign-ins](#jobs-cache-files-mail-and-sign-ins)
- [Send only a part](#send-only-a-part)
- [Private data](#private-data)
- [Several tenants](#several-tenants)
- [The logs](#the-logs)
- [When the app stops](#when-the-app-stops)
- [When the collector is down](#when-the-collector-is-down)
- [Options](#options)
- [Variables](#variables)
- [Errors and what to do](#errors-and-what-to-do)
- [It does not work](#it-does-not-work)
- [Limits](#limits)

---

## Four words first

- **Span** — one piece of work with a start and an end: "answer `GET /posts/{id}`, 24 ms". It has a name and some facts,
  such as the status code.
- **Trace** — all spans of one request, as a tree. The request is the trunk. The work inside it is the branches.
- **Metric** — a number that is counted all the time: how many requests, how long they take, how many are open now.
- **Collector** — the program that receives all this. It speaks **OpenTelemetry**, a common language for telemetry. You
  can run a collector yourself, and many monitoring services have one for you.

---

## When to use it, and when not

**Use it when**

- you want to see where the time of a slow request goes;
- a request passes through several services and you want one picture of it;
- your company has a monitoring service that understands OpenTelemetry (most do).

**Use something else when**

| You want | Use |
|---|---|
| To read what happened, line by line | The [logs](logging.md). You have them already |
| Numbers for Prometheus, and nothing else | The [`/metrics` page](logging.md) |
| A list of who changed what | The audit log of the [admin](admin.md) |

---

## Set it up

### 1. Add the crate

```toml
[dependencies]
rustango-telemetry = "0.1"
```

It needs rustango 0.98. It has no features you must choose. Some add [more spans](#jobs-cache-files-mail-and-sign-ins).

### 2. Change `main`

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
        .api(rustango_telemetry::trace(my_app::urls::api()))
        .with_health()
        .with_settings_from_env()
        .run()
        .await
}
```

This is the `main.rs` of a generated project with three changes. Keep the other lines of your `run()` as they are. Each
change matters:

1. **`logging = false`**. Only one part of a program can set up the logs. `init()` does it now.
2. **`let _telemetry = rustango_telemetry::init()?;`** in `run()`, right after `rustango::env::load_dotenv()`. So your `.env` file is
   read first. Keep the name. The value sends what is left when `run()` ends. With `let _ = ...` Rust throws the value
   away at once, and nothing is sent.
3. **`rustango_telemetry::trace(...)`** around your routes. It makes a span and the numbers for each request.

If you had `.with_logging()` or `logging::setup()`, remove it.

**Your logs may look different now.** A generated project does not read the `[logging]` section of `config/*.toml`:
`#[rustango::main]` sets up plain logs before the settings are there. `init()` does read it. So a `level`, a `format` or a
`file_dir` that did nothing until today starts to work. `RUST_LOG` still wins over `level`.

### 3. Say where to send it

```bash
export OTEL_SERVICE_NAME=shop
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
```

These names are the same in every OpenTelemetry program, so the page of your monitoring service shows them too. Without an
address nothing is sent, and the app works as always. So you can leave the code in and set the address only in production.

A monitoring service usually wants a key. It goes into a header:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=https://otlp.example.com
export OTEL_EXPORTER_OTLP_HEADERS="x-api-key=your-key"
```

Outside development a key needs an `https` address. The key is never written to a log or an error.

### 4. Look at the first line

The app says what it does when it starts:

```text
INFO rustango_telemetry: telemetry export service="shop" traces=to http://localhost:4318/v1/traces metrics=to http://localhost:4318/v1/metrics logs=off (not switched on)
```

Is something off? The reason is in the same line, for example `traces=off (OTEL_EXPORTER_OTLP_ENDPOINT is not set)`. The
line has the level `info`: with `level = "warn"` you do not see it.

---

## Try the example app

First start something that shows traces. [Jaeger](https://www.jaegertracing.io) is free and fits in one container:

```bash
docker run --rm -p 16686:16686 -p 4318:4318 jaegertracing/jaeger:2.23.0
```

Then get the rustango source, and in a second terminal:

```bash
cd crates/rustango-telemetry
export OTEL_SERVICE_NAME=demo
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_METRICS_EXPORTER=none    # Jaeger stores traces only
cargo run --example app --features sqlite
```

Ask for a page, twice:

```bash
curl http://localhost:8080/posts/7
curl http://localhost:8080/broken
```

Wait five seconds: spans leave in groups. Open <http://localhost:16686>, choose the service `demo` and press
**Find Traces**. You see `GET /posts/{id}`, and inside it `load_title` with its 20 milliseconds. `GET /broken` is red.

---

## What is sent

**For each request, one span.** Its name is the method and the route, such as `GET /posts/{id}`. It holds the method, the
route, the status code, the browser's name and, with [tenants](#several-tenants), the tenant. A status of 500
or more marks it as an error. A handler that panicked has `error.type=panic`. A request that was cut off, by the visitor
or by your time limit, has `error.type=cancelled`.

**For each of your own spans, one more**, inside the request it belongs to.

**Four metrics**, every 60 seconds:

| Metric | What it tells you |
|---|---|
| `http.server.request.duration` | How many requests, and how long they took |
| `http.server.active_requests` | How many are open right now |
| `http.server.request.body.size` | How big the requests are |
| `http.server.response.body.size` | How big the answers are |

The numbers are split by method, route and status code.

**A stream** (server-sent events, a big download) counts as answered when its headers leave. The span and the time end
there, not with the last byte. An open **WebSocket** is the same: it is not in `active_requests`.

---

## Your own spans

A request span tells you *that* a page is slow. Your own spans tell you *why*. Use the `tracing` crate, as for logs:

```rust
async fn show_post(Path(id): Path<u32>) -> String {
    let title = load_title(id)
        .instrument(tracing::info_span!("load_title", post = id))
        .await;
    format!("{title}\n")
}
```

`post = id` is a fact about the span. You see it next to the span, and you can search for it. Do not put personal data in
there.

`.instrument(...)` is for async code. It needs `use tracing::Instrument;`. For normal code write
`info_span!("resize").in_scope(|| ...)`.

Spans of level `info` and above are sent. The log level does not change that: with `level = "warn"` your logs are quiet
and the traces are complete. Choose other spans with the option [`spans`](#options).

---

## Calls to other services

Your app calls the price service. To see both in one trace, the call must carry the trace's id. `inject` writes it into
the headers:

```rust
async fn price(client: &reqwest::Client, product: u32) -> Result<String, reqwest::Error> {
    let mut headers = HeaderMap::new();
    rustango_telemetry::inject(&mut headers);
    let url = format!("http://prices.internal/{product}");
    client.get(url).headers(headers).send().await?.text().await
}
```

`HeaderMap` is `axum::http::HeaderMap`. Any HTTP client that takes such a map works.

This never happens on its own. A trace id tells a stranger a little about your system, so you say which calls carry it. Do
not use `inject` for an address that a user typed in.

Do you call with rustango's own `HttpClient`? Then [`send`](#a-call-to-another-service) is shorter, and it also makes a span.

---

## Calls from other services

Another service can send its trace id to you, in the header `traceparent`. But everybody on the internet can send that
header too. So there are two cases:

| The caller is | What happens |
|---|---|
| Not on your list (the default) | Your app starts a new trace. The new trace has a **link** to the caller's trace |
| On your list | Your span joins the caller's trace |

A stranger can therefore not mix his requests into your traces, and cannot decide that a request is recorded.

You make the list with addresses or networks:

```rust
let _telemetry = Setup::new()
    .trust_callers(["10.20.0.0/16", "192.168.1.7"])
    .init()?;
```

**Is there a proxy or a load balancer in front of your app?** Then every request comes from the proxy's address. Two
rules:

- **Never put a network on the list that holds your proxy or load balancer.** Every visitor would look like a trusted
  caller. Watch out for big networks such as `10.0.0.0/8`: the balancer is often in there.
- Tell rustango about the proxy with `[server] trusted_proxies`. Then it knows the real caller, and you can list that one.

There is a safety net. When a request carries a sign of a proxy (`Forwarded`, `Via`, `X-Real-IP` or any `X-Forwarded-...`
header) and rustango does not know the proxy, the request is not trusted. But a proxy that adds no such header cannot be
seen. The net has a hole there; the first rule has not.

---

## Jobs, cache, files, mail and sign-ins

A request often waits for something else: a file, a mail server, another service. Each of these can have its own span. You
wrap the thing once, where you make it. Like a sticker on a suitcase: put it on at home, and every airport can read it.

Switch on what you use:

```toml
[dependencies]
rustango-telemetry = { version = "0.1", features = ["postgres", "jobs", "cache", "storage", "email", "login"] }
```

`postgres` is the database your app uses. It can be `mysql` or `sqlite` too.

| You write | Feature | You get | Holds | You forget it |
|---|---|---|---|---|
| `task("import", work)` | | A span around any work, also outside a request | The type of the error | The work is in no trace, or its spans have no common parent |
| `send(&client, ..)` | | `GET prices` | Method, host, port, status | The call works, but its time is a gap in the trace |
| `traced_queue(queue)` | `jobs` | `process send_welcome` for each try of a job | The job's name | A job is in no trace. Nothing warns you |
| `traced_cache(cache)` | `cache` | `cache.get` and the others | `cache.hit`, `cache.bytes` | A gap in the trace |
| `traced_storage(disk)` | `storage` | `storage.save` and the others | `storage.hit`, `storage.bytes` | A gap in the trace |
| `traced_mailer(mailer)` | `email` | `email.send` | `email.bytes` | A gap in the trace |
| `trace_logins()` | `login` | `login` | `login.result`, `login.reason`, `login.source` | You see `POST /login`, but not why it was refused |

When something fails, the span is red and has `error.type`: one word such as `transport`, never the text of the error. A
key, a file's name, a mail address, a user's name or what is in a job is **never** in a span.

**Try all of them.** This example needs no server. Start Jaeger as in [Try the example app](#try-the-example-app), then:

```bash
cd crates/rustango-telemetry
export OTEL_SERVICE_NAME=tour
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_METRICS_EXPORTER=none
cargo run --example wrappers --features sqlite,jobs,cache,storage,email,login
```

You find one trace, `tour`, with everything inside, and a second one, `process send_welcome`.

### A task

A **task** is work without a request: a command, a clean-up at night, something you start with `tokio::spawn`.

```rust
async fn in_the_background() {
    tokio::spawn(task("resize_all", resize_all()));
}
```

Called inside a request, its span is in that request's trace. Called outside, it starts a trace of its own. The work gives
back nothing or a `Result`. An `Err` makes the span red.

Write `tokio::spawn(task(..))`, not `tokio::spawn(async { task(..).await })`: `task` looks for its parent when you call it,
and a spawned block has already forgotten the request.

### A background job

Wrap the queue. Then register and send through the wrapped one.

> **Your app already runs? Then deploy two times.** During a deploy old servers still work, and an old worker does not know
> the key that the wrapper puts into a job.
>
> 1. First deploy: `traced_queue(..).without_key()`, on every server. It reads the key, but puts none in.
> 2. Second deploy: remove `.without_key()`. Now the runs have links.
>
> **To remove the wrapper**, or to go back to a version without it, do the same in reverse. Deploy `.without_key()`. Wait
> until no older job is left: delayed jobs, jobs that wait for the next try, and failed jobs you may start again. Then remove
> the wrapper.
>
> **What happens if you do it in one step?** An old worker gets a job with the key. Most jobs ignore it. A job with
> `deny_unknown_fields` or an enum cannot be read: it fails, and after its last try it is dead (after about 15 seconds with
> the normal settings). A map, or a field with `#[serde(flatten)]`, gets one entry more, `_trace`.

```rust
Cli::new().jobs(|init| async move {
    DatabaseJobQueue::ensure_table(init.pool()).await?;
    let queue = traced_queue(DatabaseJobQueue::new(init.pool().clone()));
    queue.register::<SendWelcome>().await;
    Ok(queue)
})
```

The queue has a new type now, so your handlers ask for that one:

```rust
async fn sign_up(
    Extension(queue): Extension<Arc<TracedQueue<DatabaseJobQueue>>>,
) -> Result<(), JobError> {
    queue.dispatch(&SendWelcome { user: 7 }).await
}
```

A handler that still asks for `Extension<Arc<DatabaseJobQueue>>` compiles, but answers with status 500 (missing extension).

With [tenants](tenancy.md) wrap twice: once to register, once to send. `Cli::tenant_jobs` gets the `TenantJobs` without a
wrapper.

```rust
async fn register_for_tenants(jobs: &TenantJobs) {
    traced_queue(jobs.clone()).register::<SendWelcome>().await;
}
```

```rust
traced_queue(jobs.on(&tenant))
    .dispatch(&SendWelcome { user: 7 })
    .await
```

**Each run is a trace of its own with a link to the request.** Not one shared trace, because a job can run hours later, and
more than once. When you [keep one trace in ten](#send-only-a-part), the job is kept when its request was kept. That needs a
sampler that starts with `parentbased_`.

**How does the job know?** The wrapper adds one key to the stored payload, `_trace`, with the ids. The worker takes it out
before your job sees it. A sealed job stays sealed, and the key is sealed with it. Three things to know:

- A worker without the wrapper sees the key. That is why you deploy two times, as above.
- A payload that is not an object, such as `struct Resize(i64)`, has no place for the key. The run has a span, but no link.
- A payload that has a key `_trace` of its own keeps it, and has no link.

A job whose stored payload cannot be read has no span: it fails before the wrapper knows about it. Look for it on the Jobs
page of the admin.

Do you use [schedules](schedules.md)? Install them on the queue inside: `schedules.install(queue.inner())`. Their pages work
with the wrapper.

`register_email_job`, `dispatch_email` and webhooks take the wrapped queue as well. The warning about two mailers on one job
table does not see through the wrapper. For what only the inner queue can do, write `queue.inner()`, for example
`queue.inner().on_dead_letter(..)`.

### A call to another service

`send` makes the call and the span. The word `"prices"` is your name for the call. You see it as `GET prices`.

```rust
async fn order(client: &HttpClient, base: &str, product: u32) -> Result<(), HttpError> {
    let url = format!("{base}/orders");
    let body = serde_json::json!({ "product": product });
    send(client, reqwest::Method::POST, url, "orders", |request| {
        request.json(&body)
    })
    .await?;
    Ok(())
}
```

The last part finishes the request. Nothing to add? Write `Ok`.

This sends **no** trace id. For a service of your own, whose spans should be in the same trace, say so with `with_trace`:

```rust
async fn price(client: &HttpClient, base: &str, product: u32) -> Result<String, HttpError> {
    let url = format!("{base}/prices/{product}");
    let answer = send(client, reqwest::Method::GET, url, "prices", with_trace).await?;
    let text = answer.text().await;
    Ok(text.unwrap_or_default())
}
```

To do both, write `|request| with_trace(request.json(&body)?)`. If you forget `with_trace`, the other service starts a trace
of its own, and you see two halves. Never use it for an address that a user typed in.

### The cache

```rust
async fn cache() -> Result<(), CacheError> {
    let cache = traced_cache(Arc::new(InMemoryCache::new()));
    cache.set("greeting", "hello", None).await?;
    cache.get("greeting").await?;
    Ok(())
}
```

- Only calls inside a request, a job or a task make a span. Rate limits and locks use a cache all day long.
- A cache that rustango builds from `[cache]` in the settings has no spans. Build it in your code and wrap it.
- Switch on one of this crate's database features: `postgres`, `mysql` or `sqlite`. rustango checks that workers do not use
  the cache of the main database, and that check needs any one of the three to look through the wrapper. With none,
  `cargo build` stops and says so.

### Files

```rust
async fn files() -> Result<(), StorageError> {
    let disk = traced_storage(Arc::new(InMemoryStorage::new()));
    disk.save("avatars/7.png", b"not really a picture").await?;
    disk.load("avatars/7.png").await?;
    Ok(())
}
```

A file that is not there is `storage.hit=false`, and the span is not red.

### Mail

```rust
Cli::new().mailer(traced_mailer(Arc::new(mailer)))
```

`mailer` is the one you made, such as an `SmtpMailer`. A mailer that rustango builds from `[mail]` in the settings has no
spans.

### Sign-ins

```rust
let _telemetry = rustango_telemetry::init()?;
trace_logins();
```

Now each sign-in on a page of rustango, good or refused, makes a short span `login`. `login.reason` is `invalid_credentials`,
`inactive`, `locked`, `no_access` or `other`. `login.source` says which page: `admin`, `jwt` and so on. If you check
passwords in your own code, call `send_user_logged_in` and `send_user_login_failed` from
`rustango::orm::signals::auth` there too.

A sign-in on the admin stands alone, in a trace of its own: `trace()` does not go around the admin's pages.

### Too many spans?

Switch one part off with the option [`spans`](#options): `spans("info,rustango_telemetry::cache=off")`. The parts are
`task`, `send`, `jobs`, `cache`, `storage`, `email` and `login`. If your filter does not start with `info`, add
`rustango_telemetry=info`, or all of them are off.

Your own logs show the span as well: a line that a job writes starts with `jobs{otel.name="process send_welcome" ...}`.

---

## Send only a part

A busy app makes a lot of traces, and many services take money for each one. Keep one in ten:

```bash
export OTEL_TRACES_SAMPLER=parentbased_traceidratio
export OTEL_TRACES_SAMPLER_ARG=0.1
```

`0.1` means 10 percent. A trace is kept as a whole or not at all. With `parentbased_`, a trusted caller's decision counts
for your part too, so you never get half a trace. The metrics still count every request.

---

## Private data

Traces leave your server. So the crate sends little by default:

| | By default | To change it |
|---|---|---|
| The path | The route: `/posts/{id}`, not `/posts/7`. Left out when no route fits | |
| The query (`?token=...`) | Never on a span | |
| Log lines and error texts | Not sent | `span_events(true)` |
| The logs | Not sent | `OTEL_LOGS_EXPORTER=otlp` |
| The body, cookies and other headers | Never sent | |
| Names of source files | Never sent: the path can hold your user name | |
| rustango's own spans | Never sent: some hold the name of an operator | |

**Why error texts stay home.** A database error can quote the value it refused:
`Key (email)=(eve@example.com) already exists`. Think about it before you switch on `span_events` or the logs. You cannot
call the data back.

A fact you put on your own span is sent as you wrote it, except `error`, `err` and `exception.*`.

---

## Several tenants

With [tenancy](tenancy.md) each request span has the fact `tenant`, such as `tenant=acme`. So you can ask your monitoring
service for one customer's slow requests.

The name of a tenant is often a customer's name. Send its number instead, or nothing:

```rust
let _telemetry = Setup::new().tenant(TenantField::Id).init()?;
```

`TenantField` can be `Slug` (the default), `Id`, `Both` or `Off`. Metrics never name a tenant: a thousand tenants would
make a thousand copies of every number.

The tenant comes from the access log's memory. With `[logging] access_log = false` the spans have no tenant.

---

## The logs

`init()` sets up the logs from `[logging]` and `RUST_LOG`, with every option from the [logging guide](logging.md): level,
format, colours, file. They go to stdout. Only with one of rustango's own commands, such as `dumpdata`, they go to
stderr, so `cargo run -- dumpdata > data.json` stays clean. Your own commands and arguments log to stdout.

The logs can go to the collector too:

```bash
export OTEL_LOGS_EXPORTER=otlp
```

Then every log line that you see is also sent, and a line that was written inside a request knows its trace. The lines of
`hyper`, `reqwest` and `rustls` stay home: sending uses them, so sending them would write more.

What is sent includes the access log, with the visitor's address, the real path and the query (its secret words hidden).
Read [Private data](#private-data) first.

---

## When the app stops

Spans wait a few seconds before they leave, so that many go together. When `run()` ends, the value of `init()` sends the
rest. This works

- when the server gets SIGTERM or Ctrl-C and stops in the normal way;
- when a command is done;
- when `run()` returns an error.

It takes three seconds at most. In Kubernetes, `terminationGracePeriodSeconds` must have room for that.

It does **not** work when the process ends without leaving `run()`: `std::process::exit`, `panic = "abort"`, `kill -9`, the
command `dbshell` (it turns into the database's own program), and SIGTERM during a command that does not listen for it.

---

## When the collector is down

Your app does not wait for it. A request is as fast as always, and the data is thrown away. You get one line at the first
failure, not one for each:

```text
WARN rustango_telemetry: telemetry export failed; the app keeps working, the data is lost until the collector answers to=http://localhost:4318/v1/traces error=Operation failed: HTTP export failed: network error
```

and `telemetry export works again` when it is back.

---

## Options

`init()` is short for `Setup::new().init()`. All options together:

```rust
let settings = rustango::config::Settings::load_from_env()?;
let _telemetry = Setup::new()
    .settings(&settings)
    .tenant(TenantField::Id)
    .trust_callers(["10.20.0.0/16"])
    .spans("info,my_app=debug")
    .span_events(true)
    .init()?;
```

| Option | Default | What it does |
|---|---|---|
| `settings(&settings)` | loads them | Uses settings you have already |
| `tenant(TenantField::Id)` | `Slug` | How a span names the tenant |
| `trust_callers([..])` | nobody | Whose traces a request may join. Never a network with [your proxy](#calls-from-other-services) |
| `spans("info,my_app=debug")` | `info` | Which of your own spans are sent. The same form as `RUST_LOG`. The request span is always sent |
| `span_events(true)` | off | Sends the log lines inside your own spans, and error texts |

---

## Variables

The crate uses the standard OpenTelemetry variables. These are the useful ones:

| Variable | Default | What it does |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | none: nothing is sent | The collector's address. The crate adds `/v1/traces` and so on |
| `OTEL_EXPORTER_OTLP_HEADERS` | none | Keys: `name=value,other=value`. Write a comma in a value as `%2C` |
| `OTEL_EXPORTER_OTLP_TIMEOUT` | `10000` | Milliseconds to wait for the collector |
| `OTEL_EXPORTER_OTLP_COMPRESSION` | none | `gzip` sends less |
| `OTEL_EXPORTER_OTLP_CERTIFICATE` | public ones | A PEM file with your company's own certificate |
| `OTEL_SERVICE_NAME` | `unknown_service:` and the program's name | The app's name |
| `OTEL_RESOURCE_ATTRIBUTES` | none | More facts about the app: `deployment.environment.name=staging` |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | everything | See [Send only a part](#send-only-a-part) |
| `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER` | `otlp` | `none` switches one kind off |
| `OTEL_LOGS_EXPORTER` | off | `otlp` sends the logs, `none` keeps them home |
| `OTEL_METRIC_EXPORT_INTERVAL` | `60000` | Milliseconds between two reports of the metrics |
| `OTEL_BSP_SCHEDULE_DELAY` | `5000` | Milliseconds that spans wait before they leave |
| `OTEL_SDK_DISABLED` | `false` | `true` switches everything off |

One kind of data can go to its own place: put `TRACES`, `METRICS` or `LOGS` in the middle of the name, as in
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`. Such an address is used as it is, so write the whole path, with `/v1/traces`.

Three variables you may meet in other guides do not work here. `OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE` and
`OTEL_EXPORTER_OTLP_CLIENT_KEY` stop the start with an error. `OTEL_PROPAGATORS` is ignored: the crate always uses the
header `traceparent`.

Do you keep the variables in a `.env` file? Then load the file before `init()`, with `rustango::env::load_dotenv()` as in
[Set it up](#set-it-up).

---

## Errors and what to do

`init()` refuses to start with a wrong setting, instead of running without telemetry. The message starts with `telemetry:`.

| Error | You see | What to do |
|---|---|---|
| `LogsAlreadySetUp` | the logs are already set up | Write `#[rustango::main(logging = false)]`. Call `init()` before anything else sets up logs. Remove `logging::setup()` |
| `CalledTwice` | `init` was called twice | Call it once |
| `Settings` | the settings could not be read | The message names the file and the place in it. Correct it |
| `Variable` | the name of a variable and what is wrong with it | Correct the variable. A list is below |
| `KeyOverHttp` | OTEL_EXPORTER_OTLP_HEADERS holds a key, but … is plain http | Use an `https` address. Plain `http` is allowed when `RUSTANGO_ENV` is not set, `dev`, `development`, `local` or `test`, and for a collector on the same machine |
| `Network` | trust_callers: `…` is not an address or a network | Write `10.20.0.0/16` or `10.20.0.7`, not a name |
| `SpanFilter` | spans: `…` is not a filter | Write it like `RUST_LOG`: `info,my_app=debug` |
| `Export` | the export could not be set up | The message says why. Often it is a compression other than `gzip` |

The usual `Variable` messages:

| You see | What to do |
|---|---|
| ``OTEL_EXPORTER_OTLP_PROTOCOL is `grpc`; this crate speaks only `http/protobuf` `` | Remove the variable. Use the collector's HTTP port, usually 4318, not 4317 |
| `is not an address like http://localhost:4318` | Add `http://` or `https://` in front |
| ``holds a user, a password or a `?` part`` | Move the key to `OTEL_EXPORTER_OTLP_HEADERS` |
| `could not be read at entry 2` | The second entry of the headers has no `=`. Write a comma inside a value as `%2C` |
| `must be a number from 0 to 1 when OTEL_TRACES_SAMPLER is …` | `OTEL_TRACES_SAMPLER_ARG` is missing, or it is a percentage. Write `0.1`, not `10` |
| `holds no readable PEM certificate` | The file is empty, or in another format. PEM starts with `-----BEGIN CERTIFICATE-----` |
| `this crate cannot show a client certificate` | Remove the variable. If your collector asks for a client certificate, run a small collector near the app and let that one show it |
| `write milliseconds, like 10000` | A time has no unit: not `10s` |

---

## It does not work

| What you see | Why, and what to do |
|---|---|
| The start line says `off` | The reason is in the line. Often the address is not set in *this* terminal, or `.env` is loaded after `init()` |
| No start line | Your log level is `warn`. Set `RUST_LOG=info` once |
| ``nothing is traced: the value of `init()` is gone already`` | You wrote `let _ = rustango_telemetry::init()?;`. Write `let _telemetry = ...` |
| ``nothing is traced: call `rustango_telemetry::init()` before `trace()` `` | `init()` must come before the line with `trace()` |
| `logging setup ignored: a tracing subscriber is already installed` | `.with_logging()` or `logging::setup()` is still there. Remove it |
| `the collector's port 4317 speaks gRPC` | Use port 4318 |
| `telemetry export failed … network error` | The collector is not there. Check the address. In a container `localhost` is the container itself |
| `… failed with status code: 401` or `403` | The key is missing or wrong |
| `… failed with status code: 404` | The address already has a path like `/v1/traces`, or this collector does not take metrics. For the second, set `OTEL_METRICS_EXPORTER=none` |
| `the last telemetry was not sent` | The collector did not answer while the app stopped. The last seconds are lost |
| Metrics come, traces do not | Look at `OTEL_TRACES_SAMPLER`. `always_off` and a ratio of `0` keep nothing |
| My spans are there, but not inside a request | The work runs in `tokio::spawn`. Make the span in the handler and hand it over: `tokio::spawn(work().instrument(info_span!("work")))` |
| I see nothing for ten seconds | That is normal. Spans leave every 5 seconds, metrics every 60 |

---

## Limits

- The query of an address (`?page=2`) is never on a span, not even a harmless one. Put what you need on your own span.
- Give a route to `trace()` once. In `trace(trace(api()))` each request has two spans and is counted twice.
- A stream ends in the trace when its headers leave. An open WebSocket is not counted as open.
- Only the routes you give to `trace()` are traced. The admin, the operator console, routes from `nest_with`, health checks
  and static files are not.
- A page that does not exist may be missing, and a wrong method (the answer 405) always is: both are answered outside
  your routes.
- An error that is made outside your routes is not in the metrics: the 500 after a panic, a refused form token (CSRF), the
  504 of a time limit.
- `span_events` sends only the lines written inside one of your own spans. A line written straight in a handler stays out.
- Database queries and the connection pool have no spans of their own yet.
- A job that another job queues with `ctx.enqueue`, and one that the schedules crate starts, has a span but no link.
- One `send` is one span, also when the client tried three times. The standard would like one for each try, but the client
  does not say when it tries again.
- `send` ends when the headers of the answer are there, and `load_stream` when the file opens. Reading the rest is not in
  the time.
- It speaks HTTP, not gRPC.
