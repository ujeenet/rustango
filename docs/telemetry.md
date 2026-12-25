# Telemetry

A user writes: "The page was slow this morning." Which page? Slow where, in your code, in the database or in another
service? **Telemetry** is data your app sends out about itself, so you can answer such questions without guessing. The
add-on crate `rustango-telemetry` sends it to a program that stores it and draws it.

Think of a parcel with a tracking number. You see every stop it made and how long it waited there. This crate gives each
request a tracking number. (Unlike some parcels, the request really does arrive.)

> **New to a term here?** *trace*, *span*, *metric*, *collector*, *tenant*, *middleware* — see the
> [glossary](glossary.md).

> **Source:** the crate [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry)
> (`init`, `inject`, `send`, `task`, `trace`, `Setup`, `Telemetry`, `Error`). It listens to the module
> [`rustango::observe`](https://docs.rs/rustango/latest/rustango/observe/index.html).
>
> **Runnable version:** the
> [example app](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry/examples/app). It needs no
> database server: it makes one SQLite file.
>
> **See it in the tools:** the
> [telemetry demo](https://github.com/ujeenet/rustango/tree/main/examples/telemetry_demo) starts a site with Jaeger,
> Prometheus and Grafana, with one command.

## Table of contents

- [Four words first](#four-words-first)
- [When to use it, and when not](#when-to-use-it-and-when-not)
- [Set it up](#set-it-up)
- [Try the example app](#try-the-example-app)
- [Read your first trace](#read-your-first-trace)
- [What is sent](#what-is-sent)
- [Your own spans](#your-own-spans)
- [Database queries](#database-queries)
- [From a log line to its trace](#from-a-log-line-to-its-trace)
- [Calls to other services](#calls-to-other-services)
- [Calls from other services](#calls-from-other-services)
- [Jobs, cache, files, mail and sign-ins](#jobs-cache-files-mail-and-sign-ins)
- [Send only a part](#send-only-a-part)
- [Private data](#private-data)
- [Several tenants](#several-tenants)
- [Where the app runs](#where-the-app-runs)
- [The logs](#the-logs)
- [When the app stops](#when-the-app-stops)
- [When the collector is down](#when-the-collector-is-down)
- [Options](#options)
- [Variables](#variables)
- [Errors and what to do](#errors-and-what-to-do)
- [What needs a line from you](#what-needs-a-line-from-you)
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

**A new project?** The generator writes all of this for you: `cargo rustango new shop --telemetry`. Then go on with
[step 3](#3-say-where-to-send-it).

### 1. Add the crate

```toml
[dependencies]
rustango-telemetry = "0.2"
```

It needs the rustango version that the [list of add-on crates](addon-crates.md#the-list) names. It has no features you must
choose. **Do you come from version 0.1?** See [Coming from version 0.1](#coming-from-version-01).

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
        .api(my_app::urls::api())
        .with_health()
        .with_settings_from_env()
        .run()
        .await
}
```

This is the `main.rs` of a generated project with two changes. Keep the other lines of your `run()` as they are. Both
matter:

1. **`logging = false`**. Only one part of a program can set up the logs. `init()` does it now.
2. **`let _telemetry = rustango_telemetry::init()?;`** in `run()`, right after `rustango::env::load_dotenv()`. So your `.env` file is
   read first. Keep the name. The value sends what is left when `run()` ends. With `let _ = ...` Rust throws the value
   away at once, and nothing is sent.

That is all. Requests, database queries, [jobs, the cache, files, mail and sign-ins](#jobs-cache-files-mail-and-sign-ins)
now have spans. A worker is a program of its own, so its `main` needs the same two changes. `make:worker` writes them when
the project has the crate.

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
INFO rustango_telemetry: telemetry export service="shop" instance="01a29fba-6af3-756a-8b8f-87cb46f205e4" traces=to http://localhost:4318/v1/traces metrics=to http://localhost:4318/v1/metrics logs=off (not switched on)
```

Is something off? The reason is in the same line, for example `traces=off (OTEL_EXPORTER_OTLP_ENDPOINT is not set)`. The
line has the level `info`: with `level = "warn"` you do not see it.

A second line says which parts of the app are watched:

```text
INFO rustango::observe: traced routes=true jobs="send_welcome" mail=true cache=true disks=false
```

`disks=false` only means that this app made no disk. When you miss something here, `init()` came too late: see
[It does not work](#it-does-not-work).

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

## Read your first trace

This is a tour with pictures. You start a small news site, open its pages, and find each visit again in the tools. You need
Docker. The first start builds the app, and that takes about 10 minutes.

### 1. Start the demo

```bash
git clone https://github.com/ujeenet/rustango
cd rustango/examples/telemetry_demo
docker compose up
```

This starts the site, a second service for prices, a worker, and the tools. A small program visits the pages three times a
second, so there is always something to see. When the start page answers, you are ready:

| Address | What it is |
|---|---|
| <http://acme.localhost:8080> | The site. Its start page has a link to each case below |
| <http://localhost:16686> | **Jaeger**: one request as a tree |
| <http://localhost:3000/d/telemetry-demo> | **Grafana**: all requests as graphs |

The times in the pictures come from one busy laptop. Yours will be different. The shapes will be the same.

### 2. Find a trace

Open <http://acme.localhost:8080/n-plus-one>. Wait ten seconds, then open Jaeger:

1. Under **Service**, choose `telemetry-demo`.
2. Under **Span Name**, choose `GET /n-plus-one`.
3. Press **Find Traces**.

[![The search page of Jaeger: the service telemetry-demo and the span name GET /n-plus-one are chosen, and a table lists 20 traces with their duration](img/telemetry-search.png)](img/telemetry-search.png)

Each dot and each line of the table is one visit, yours or one of the small program. A dot higher up was slower. Click the
name in a line to open its trace.

### 3. Read a page that asks too often

[![The trace of GET /n-plus-one: one SELECT article, then load_author with SELECT author again and again, as a long stair](img/telemetry-n-plus-one.png)](img/telemetry-n-plus-one.png)

How to read it:

- **Each row is a span.** On the left is its name, on the right a bar. The bar starts when the work started. Its length is
  the time it took.
- **A row that is moved to the right is inside the row above it.** `SELECT article` is inside `load_list`, and that is
  inside the request.
- **The small picture at the top** shows the whole trace at once.
- **The black line in a bar** is drawn by Jaeger. It marks the work that the answer was waiting for at that moment.

Now look at the small picture: a long stair. Each step is `load_author` with one query in it, 50 times. No query is slow, but
there are 51 of them. The page asks for the list, and then once more for each row. This is called **N+1**.

Open <http://acme.localhost:8080/one-query> and find its trace. It is the same page done right:

[![The trace of GET /one-query: the request, load_list and one query, SELECT article author](img/telemetry-one-query.png)](img/telemetry-one-query.png)

One query, `SELECT article author`, brings the articles and their authors together. In the code this is
`.select_related(Article::author)`, see [the ORM guide](orm.md).

You may see one more query, `SELECT rustango_orgs`. That is rustango looking up the [tenant](tenancy.md).

### 4. Read a slow page

Open <http://acme.localhost:8080/report> and find `GET /report`:

[![The trace of GET /report: load_every_article with its query takes 747 ms of 841 ms, count_words takes 90 ms](img/telemetry-slow-page.png)](img/telemetry-slow-page.png)

No stair here, but one long bar. `load_every_article` takes 747 of the 841 milliseconds. Making `count_words` faster would
help very little. **Look for the longest bar that has nothing inside it.** That is where the time goes.

### 5. Read an error

Open <http://acme.localhost:8080/broken>. The browser shows an error, and that is right. Find `GET /broken` and click its
first row:

[![The trace of GET /broken: the request has a red mark and error.type 23505, and in its last step, save_article, the query INSERT article has a red mark too](img/telemetry-error.png)](img/telemetry-error.png)

- The red mark says that the request failed. `error.type` says how: `23505`, the database's code for "this value is taken".
- `SELECT article` went well. The last step before the end was `save_article`, with the query `INSERT article`. The query
  has a red mark too. So the app failed while it saved.
- The text of the error is not here. It can hold private data, so it stays in the app's log. `docker compose logs app`
  shows it: the page tried to save a name that is already taken.

The query is red because the page told the crate about the error, with one line. See [Database queries](#database-queries).

### 6. Follow a request into another service

Open <http://acme.localhost:8080/price/7> and find `GET /price/{id}`:

[![The trace of GET /price/{id}: two blue rows of telemetry-demo and, inside them, two orange rows of the service prices](img/telemetry-two-services.png)](img/telemetry-two-services.png)

Two colours, two programs, one trace. Blue is the site, orange is the service `prices`. The site only waited. The time went
into `work_out_price`, in the other program. [Calls to other services](#calls-to-other-services) shows how the two halves
find each other.

### 7. Look at all requests

A trace shows one request. Grafana shows all of them. Open <http://localhost:3000/d/telemetry-demo>:

[![Four graphs in Grafana: requests by service, errors, busiest pages, and slowest pages with /report far above all others](img/telemetry-graphs.png)](img/telemetry-graphs.png)

| Graph | What you see |
|---|---|
| Requests by service | About three a second for the site, fewer for `prices` |
| Errors | One line, `/broken`. In your own app you want this graph to be empty |
| Busiest pages | `/articles/{id}` is asked for most |
| Slowest pages | `/report` is far above the rest. 95 of 100 visits are faster than the line |

**The graphs say that something is wrong. The trace says why.** So start here, note the name of the page, and look for that
name in Jaeger.

Stop the demo with Ctrl-C. `docker compose down --volumes` removes its containers and its data.

---

## What is sent

**For each request, one span.** Its name is the method and the route, such as `GET /posts/{id}`. It holds the method, the
route, the status code, the browser's name and, with [tenants](#several-tenants), the tenant.

What went wrong is in `error.type`:

| `error.type` | What happened |
|---|---|
| `500`, `503`, `504` and so on | The app answered with this status. `504` is your time limit |
| `panic` | The handler panicked |
| `cancelled` | The visitor left before the answer was ready |
| `23505` and other codes | A 500 after a database error that you [told the crate about](#database-queries) |

**rustango's own pages** have a span too, with a short name. Every page of the admin is `GET /admin`: the name of a table
or the key of a row does not leave your server. The same goes for the login and the operator console.

**Pages without a route.** A CMS, a static site or a single-page app often serves its pages from the router's
`.fallback(...)`: it looks the path up in a table or a folder. Such a page has a span named `GET (fallback)`, and the
numbers have it under the route `(fallback)`. All these pages share that one name, because the real path does not leave
your server. To tell them apart, put a span of your own around the lookup and name it as you like.

**No span:** `/health`, `/ready` and static files under `static_url`, because they only make noise. An address that does
not exist, so the fallback answers 404, has no span either. It is in the numbers, without its address.

**For each of your own spans, one more**, inside the request it belongs to.

**Two metrics**, every 60 seconds:

| Metric | What it tells you |
|---|---|
| `http.server.request.duration` | How many requests, and how long they took |
| `http.server.active_requests` | How many are open right now |

The numbers are split by method, route and status code. A wrong method (405), a refused form token and the 500 after a
panic are counted as well.

Two more tell you how big the requests and the answers are: `http.server.request.body.size` and
`http.server.response.body.size`. They are off, because each number costs space in your metrics store. Switch them on with
the option [`body_sizes(true)`](#options).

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

## Database queries

You do nothing for this. Each query your app makes is a span inside the request, or inside your own span:

```
GET /posts/{id}                 31 ms
├── SELECT posts                 4 ms   1 row
└── load_author                 22 ms
    └── SELECT authors          21 ms   1 row
```

The name says what the query does and with which tables. The SQL itself is never sent, and no value from it. Only tables of
your models and of rustango get a name; for any other table you see just `SELECT`.

Think of a phone bill: it lists whom you called and for how long, not what you said.

**A query failed.** The database driver does not say so in its log. Tell the crate where you get the error:

```rust
async fn save(post: &mut Post, pool: &Pool) -> Result<(), ExecError> {
    let saved = post.insert(pool).await;
    if let Err(e) = &saved {
        rustango_telemetry::record_db_error(e);
    }
    saved
}
```

The span of that query then turns red and holds the database's error code, such as `23505`. The error's text stays home.
Call it right after the query, before the next `.await`. If you call it later, or your database is SQLite, the span
*around* the query gets the code. A request that ends with a 500 shows the code as well.

**A streamed answer** runs its queries after your handler has ended. Wrap the stream, and they stay in the request:

```rust
async fn export() -> Body {
    let lines = stream::iter(["1\n", "2\n"]).map(Ok::<_, std::io::Error>);
    Body::from_stream(rustango_telemetry::in_request(lines))
}
```

**A page with very many queries.** One request sends 200 spans of queries and [cache calls](#the-cache) at most, and the
whole app 2,000 in a second. What is over that is left out. The request's span then says how many, in `rustango.queries_left_out`, and the log says it once.
Such a page mostly has a query in a loop: that is worth a look.

| On the span | Example | |
|---|---|---|
| `db.system.name` | `postgresql` | Also `mysql`, `sqlite`. For `mariadb` use the option [`database_system`](#options) |
| `db.query.summary` | `SELECT posts` | The same as the name |
| `db.response.returned_rows` | `20` | |
| `server.address`, `server.port`, `db.namespace` | `db.internal`, `shop` | Only in a request, and only in an app built without the `tenancy` feature: a tenant can have a database of its own |
| `error.type`, `db.response.status_code` | `23505` | With `record_db_error` |

**What it costs:** a few millionths of a second for each query, and almost nothing for a request that is
[not kept](#send-only-a-part).

---

## From a log line to its trace

Each line your app logs inside a request gets two numbers at its end: `trace_id` and `span_id`.

```text
WARN shop::orders: the card was refused trace_id=8f1c0e6b27a94d53b1f0c2a7d9e4365b span_id=5b1a2c3d4e5f6071
```

Copy the `trace_id` into the search of Jaeger or Grafana and you see the whole request. You set up nothing for this. With
`format = "json"` both are fields at the top level of the line, where log tools look for them.

- Two lines with the same `trace_id` belong to the same request, also over several services.
- If you [send only a part](#send-only-a-part) of the traces, the number is on every line, but not every trace was kept.
- A visitor can send a trace id of his own. rustango writes it on the line as well. It is called `caller_trace_id` here, so
  you do not mix it up with yours.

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

A request often waits for something else: a file, a mail server, another service. Each of these has a span too. For most of
them you write nothing. It is like the cameras in a shop: once they hang, nobody has to press a button for each customer.

| What | You write | You get | Holds |
|---|---|---|---|
| A background job | nothing | `process send_welcome` for each try | The job's name, the tenant |
| A task of `Cli::scheduler` | nothing | A span with the task's name for each time it runs | |
| The cache | nothing, or [`observed`](#your-own-cache-disk-or-mailer) | `cache.get` and the others | `cache.hit`, `cache.bytes` |
| Files | nothing, or `observed` | `storage.save` and the others | `storage.hit`, `storage.bytes` |
| Mail | nothing, or `observed` | `email.send` | `email.bytes` |
| Sign-ins | nothing | `login` | `login.result`, `login.reason`, `login.source` |
| A call to another service | `send(&client, ..)` | `GET prices` | Method, host, port, status |
| Work of your own, outside a request | `task("import", work)` | A span around it | The type of the error |

When something fails, the span is red and has `error.type`: one word such as `transport`, never the text of the error. A
key, a file's name, a mail address, a user's name or what is in a job is **never** in a span.

**Try all of them.** This example needs no server. Start Jaeger as in [Try the example app](#try-the-example-app), then:

```bash
cd crates/rustango-telemetry
export OTEL_SERVICE_NAME=tour
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_METRICS_EXPORTER=none
cargo run --example tour --features sqlite
```

You find one trace, `tour`, with everything inside, and a second one, `process send_welcome`.

### A background job

You change nothing. This is a normal [queue](jobs.md), and each run of a job has a span:

```rust
Cli::new().jobs(|init| async move {
    DatabaseJobQueue::ensure_table(init.pool()).await?;
    let queue = DatabaseJobQueue::new(init.pool().clone());
    queue.register::<SendWelcome>().await;
    Ok(queue)
})
```

```rust
async fn sign_up(Extension(queue): Extension<Arc<DatabaseJobQueue>>) -> Result<(), JobError> {
    queue.dispatch(&SendWelcome { user: 7 }).await
}
```

It is the same for the memory queue, for the jobs of [tenants](tenancy.md) and for [schedules](schedules.md).

**Each run is a trace of its own with a link to the request.** Not one shared trace, because a job can run hours later, and
more than once.

**How does the job know?** The ids of the request are stored beside the job, in the column `context` of its row. What is
*in* the job does not change, and a sealed job stays sealed. When the ids are missing or broken, the run has no link, and
nothing else happens. So old and new workers can run side by side.

**When you [keep one trace in ten](#send-only-a-part)**, a job is kept when its request was kept. A job that *another job*
queued has a link too, but it is kept or left out by its own luck. Else a job that starts the next one, again and again,
would be in your traces always or never. Both need a sampler that starts with `parentbased_`.

A run that fails is red. `error.type` is mostly `retryable`, `fatal` or `panic`. Two more words are worth knowing:

| `error.type` | What happened |
|---|---|
| `undecodable` | The stored job does not fit its type any more. Look for it on the Jobs page of the admin |
| `lease_lost` | The run took too long, and another worker has the job now. The result of this run was thrown away |

**A queue that is not rustango's** (your own, or one of another crate) has no spans. Put `task("resize", ..)` around the
work of its worker.

### Your own cache, disk or mailer

What rustango builds from `[cache]`, `[mail]` and the disks in your settings is watched already. So are a mailer you give to
`Cli::mailer` and a disk you put into a `StorageRegistry`. Do you build a cache or a disk in your code and use it directly?
Then hand it over once, where you make it, **after** `init()`:

```rust
async fn cache() -> Result<(), CacheError> {
    let cache = cache::observed(Arc::new(InMemoryCache::new()));
    cache.set("greeting", "hello", None).await?;
    cache.get("greeting").await?;
    Ok(())
}
```

```rust
async fn files() -> Result<(), StorageError> {
    let disk = storage::observed(Arc::new(InMemoryStorage::new()));
    disk.save("avatars/7.png", b"not really a picture").await?;
    disk.load("avatars/7.png").await?;
    Ok(())
}
```

`email::observed(mailer)` does the same for a mailer. The three are in rustango, not in this crate: `rustango::cache`,
`rustango::storage` and `rustango::email`. Calling one twice changes nothing.

A file that is not there is `storage.hit=false`, and the span is not red.

### The cache

- Only calls inside a request, a job or a task make a span.
- They count together with the [queries](#database-queries): 200 for one request.
- What protects your app is never in a trace: rate limits, locked accounts, used tokens, login limits, sessions, and links
  that work once (a password reset, a magic link, a passkey). Their calls would tell who was here.
- The [idempotency](middleware.md) layer uses your cache as your own code does, so its calls are there. Its keys are not.

### Sign-ins

Each sign-in on a page of rustango, good or refused, makes a short span `login`. `login.reason` is `invalid_credentials`,
`inactive`, `locked`, `no_access` or `other`. `login.source` says which page: `admin`, `jwt` and so on. If you check
passwords in your own code, call `send_user_logged_in` and `send_user_login_failed` from
`rustango::orm::signals::auth` there too.

The span is inside the request that signed in. For the admin that is `POST /admin` or `POST /login`.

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

### Too many spans?

Switch one part off with the option [`spans`](#options): `spans("info,rustango_telemetry::cache=off")`. The parts are
`task`, `send`, `jobs`, `cache`, `storage`, `email` and `login`. If your filter does not start with `info`, add
`rustango_telemetry=info`, or all of them are off.

Your own logs show the span as well: a line that a job writes starts with `jobs{otel.name="process send_welcome" ...}`.

### Coming from version 0.1

In 0.1 you wrapped each part. Now rustango tells the crate itself, so the wrappers are gone:

| In 0.1 | Now |
|---|---|
| `trace(api())` for `Cli::api` | `api()`. The old way still works |
| `traced_queue(queue)`, also `.inner()` | The queue itself. Handlers take `Extension<Arc<DatabaseJobQueue>>` again |
| `traced_cache(c)`, `traced_storage(d)`, `traced_mailer(m)` | `cache::observed(c)`, `storage::observed(d)`, `email::observed(m)`, and only for your own ones |
| `trace_logins()` | Remove the line |
| The features `jobs`, `cache`, `storage`, `email`, `login` | Remove them |

**Are jobs waiting while you deploy?** Version 0.1 put a key `_trace` into each stored job. Most jobs ignore it, and you
have nothing to do. But a job with `deny_unknown_fields`, `#[serde(flatten)]`, or one that is an enum or a map, does not.
For such jobs deploy twice:

1. Still on 0.1, change `traced_queue(queue)` to `traced_queue(queue).without_key()`. Wait until all older jobs are gone,
   also delayed and failed ones.
2. Then upgrade.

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
| The path | The route: `/posts/{id}`, not `/posts/7`. `(fallback)` for a page of the router's fallback. Left out when nobody serves the address | |
| The query (`?token=...`) | Never on a span | |
| Log lines and error texts | Not sent | `span_events(true)` |
| The logs | Not sent | `OTEL_LOGS_EXPORTER=otlp` |
| The text of a database query | Never sent, also not with the logs or `span_events` | |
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

The tenant comes from the access log's memory. With `[logging] access_log = false` a span may have no tenant.

---

## Where the app runs

An app often runs more than once: three copies of the site and one for the [jobs](jobs.md). They all have the same
`OTEL_SERVICE_NAME`, because they are one service. So each copy also needs something that is only its own.

Think of shop tills. Every till counts its own money. If two tills write their total on the same line of the same sheet,
the sheet is wrong. So the crate gives each running process a number of its own, `service.instance.id`, new at every start.
**You do not have to do anything.** Three pods, a site and a worker on one server, two processes in one container: their
numbers do not mix. Their traces do not either: each trace has a random number.

The crate also finds out where it runs, without asking anybody and without a permission:

| Where | What is sent |
|---|---|
| Everywhere | `service.instance.id`, `os.type` |
| Linux server | `host.name`, `host.arch`, `process.pid` |
| Mac or Windows | `process.pid`. Not the computer's name: it often holds a person's name |
| Container | `container.id`, when it can be found. Not `host.name`: a container's name is not a server |
| Kubernetes | `k8s.namespace.name`, when the pod has a service account token. For more, see below |

The command line, the user and the machine's secret id are never sent.

To add a fact or to change one, use the variable `OTEL_RESOURCE_ATTRIBUTES` or the option `resource`:

```rust
let _telemetry = Setup::new()
    .resource([("deployment.environment.name", "staging")])
    .init()?;
```

If a fact comes from several places, the first of these wins: the option `resource`, `OTEL_SERVICE_NAME`,
`OTEL_RESOURCE_ATTRIBUTES`, what the crate found.

**Do not write a `service.instance.id` into a file that several copies read**, such as `.env` or a Deployment. Then they
all have the same one, and their numbers are wrong. On Kubernetes the app warns about it at the start.

### On Kubernetes

The app cannot find out the name of its pod for sure, so it does not guess. Kubernetes tells it when you ask in the YAML:

```yaml
env:
  - { name: POD_NAME, valueFrom: { fieldRef: { fieldPath: metadata.name } } }
  - { name: POD_UID, valueFrom: { fieldRef: { fieldPath: metadata.uid } } }
  - { name: NODE_NAME, valueFrom: { fieldRef: { fieldPath: spec.nodeName } } }
  # Must come after the three above. `web` is the name of this Deployment and container.
  - name: OTEL_RESOURCE_ATTRIBUTES
    value: "k8s.pod.name=$(POD_NAME),k8s.pod.uid=$(POD_UID),k8s.node.name=$(NODE_NAME),\
      k8s.deployment.name=web,k8s.container.name=web"
```

- **Do you use the OpenTelemetry Operator?** The annotation `instrumentation.opentelemetry.io/inject-sdk` writes these
  values for you, and an id made of the names of the pod and the container. Then leave the YAML out. Run only one process
  in each container: two would get the same id.
- **Does your collector have the `k8sattributes` processor?** It adds the pod and the node by itself. It does not know the
  container, so keep `k8s.container.name`. It does not change what the app has sent.
- **Stopping.** Give the pod time: `terminationGracePeriodSeconds: 60`. See [When the app stops](#when-the-app-stops) and
  [Deploying on Kubernetes](deploying-kubernetes.md#probes).

A complete set of files, with two web pods, a worker and a collector, is in the
[telemetry demo](https://github.com/ujeenet/rustango/tree/main/examples/telemetry_demo/deploy/kubernetes).

### On one server

There is nothing to add to the unit of systemd. The site and the worker are two units with one environment file:

```ini
[Service]
EnvironmentFile=/etc/shop.env
ExecStart=/opt/shop/shop
TimeoutStopSec=60
```

The file holds `OTEL_SERVICE_NAME` and the address of the collector. Often a small collector runs on the same server:
`http://localhost:4318`.

### The numbers of one pod in Prometheus

Prometheus turns the id into the label `instance`, and `OTEL_SERVICE_NAME` into `job`. So a sum over all copies is:

```text
sum by (job) (rate(http_server_request_duration_seconds_count[5m]))
```

The pod's name is not on the numbers. It is on one extra line, `target_info`. To have it everywhere, tell Prometheus:

```yaml
otlp:
  promote_resource_attributes: [k8s.namespace.name, k8s.pod.name]
```

Then you can write `sum by (k8s_pod_name) (...)`.

**It costs space.** Every start of a process begins new lines in Prometheus, one set for each route and status. The old
lines go away when Prometheus deletes old data. Use `rate(...)` and not the bare number: a new copy starts to count at zero.

---

## The logs

`init()` sets up the logs from `[logging]` and `RUST_LOG`, with every option from the [logging guide](logging.md): level,
format, colours, file. They go to stdout. Only with one of rustango's own commands, such as `dumpdata`, they go to
stderr, so `cargo run -- dumpdata > data.json` stays clean. Your own commands and arguments log to stdout.

The logs can go to the collector too:

```bash
export OTEL_LOGS_EXPORTER=otlp
```

Then every log line that you see is also sent, and a line that was written inside a request knows its trace. Two kinds stay
home. The lines of `hyper`, `reqwest` and `rustls`: sending uses them, so sending them would write more. And the lines of
`sqlx::query`, such as `slow statement`: they quote the SQL, and that can hold a value. You still see them in your own log.

What is sent includes the access log, with the visitor's address, the real path and the query (its secret words hidden).
Read [Private data](#private-data) first.

---

## When the app stops

Spans wait a few seconds before they leave, so that many go together. When `run()` ends, the value of `init()` sends the
rest. This works

- when the server gets SIGTERM or Ctrl-C and stops in the normal way;
- when a command is done;
- when `run()` returns an error.

It takes three seconds at most, after open requests (20 seconds) and jobs (5 seconds) had their time. So the 30 seconds
that Kubernetes gives a pod are too short. Use `terminationGracePeriodSeconds: 60`.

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
    .body_sizes(true)
    .query_spans(true)
    .query_metrics(true)
    .max_queries(500)
    .database_system("mariadb")
    .resource([("deployment.environment.name", "staging")])
    .init()?;
```

| Option | Default | What it does |
|---|---|---|
| `settings(&settings)` | loads them | Uses settings you have already |
| `tenant(TenantField::Id)` | `Slug` | How a span names the tenant |
| `trust_callers([..])` | nobody | Whose traces a request may join. Never a network with [your proxy](#calls-from-other-services) |
| `spans("info,my_app=debug")` | `info` | Which of your own spans are sent. The same form as `RUST_LOG`. Start it with `info`: without that, the crate's own spans (jobs, cache, files, mail, sign-ins and so on) are hidden too. Requests and database queries are always sent |
| `span_events(true)` | off | Sends the log lines inside your own spans, and error texts |
| `body_sizes(true)` | off | Two more metrics: how big the requests and the answers are |
| `query_spans(false)` | on | One span for each [database query](#database-queries) |
| `query_metrics(true)` | off | The metric `db.client.operation.duration`: how long queries take, by database, words and tables |
| `max_queries(500)` | `200` | How many spans of queries and cache calls one request sends at most |
| `database_system("mariadb")` | from the database address | The name of your database program. Say it for a MariaDB server, whose address starts with `mysql://` too, or when the app uses PostgreSQL and MySQL side by side |
| `resource([("zone", "b")])` | none | Facts that go with everything the app sends. See [Where the app runs](#where-the-app-runs) |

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
| `OTEL_RESOURCE_ATTRIBUTES` | none | More facts about the app: `deployment.environment.name=staging,zone=b`. An empty value does not count |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | everything | See [Send only a part](#send-only-a-part) |
| `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER` | `otlp` | `none` switches one kind off |
| `OTEL_LOGS_EXPORTER` | off | `otlp` sends the logs, `none` keeps them home |
| `OTEL_METRIC_EXPORT_INTERVAL` | `60000` | Milliseconds between two reports of the metrics |
| `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE` | `cumulative` | `delta` counts since the last report, not since the start. Datadog wants that |
| `OTEL_BSP_SCHEDULE_DELAY` | `5000` | Milliseconds that spans wait before they leave |
| `OTEL_SDK_DISABLED` | `false` | `true` switches everything off |

One kind of data can go to its own place: put `TRACES`, `METRICS` or `LOGS` in the middle of the name, as in
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`. Such an address is used as it is, so write the whole path, with `/v1/traces`.

Three variables you may meet in other guides do not work here. `OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE` and
`OTEL_EXPORTER_OTLP_CLIENT_KEY` stop the start with an error. `OTEL_PROPAGATORS` is ignored: the crate always uses the
header `traceparent`.

### Which tools work

The crate speaks OTLP over HTTP, the common language of these tools. Most take it directly. When a tool takes only a part,
put an OpenTelemetry Collector between: it is a post office that takes everything and hands each kind to the right place.

| Tool | Address | It does not take |
|---|---|---|
| OpenTelemetry Collector | `http://host:4318` | |
| Jaeger 2 | `http://host:4318` | metrics, logs |
| Prometheus 3 | Metrics only: `http://host:9090/api/v1/otlp/v1/metrics`. Start it with `--web.enable-otlp-receiver` | traces, logs |
| Tempo | `http://host:4318`. Write `endpoint: 0.0.0.0:4318` in its settings | metrics, logs |
| Loki 3 | Logs only: `http://host:3100/otlp/v1/logs`, with `OTEL_LOGS_EXPORTER=otlp` | traces, metrics |
| Grafana Cloud | `https://otlp-gateway-<region>.grafana.net/otlp`, header `Authorization=Basic%20<key>` | |
| Honeycomb | `https://api.honeycomb.io`, header `x-honeycomb-team=<key>` | |
| Datadog | Its Agent or a Collector. Set the variable for `delta` above, or the metrics vanish without an error | |
| Sentry | Traces and logs: its own address for each, header `x-sentry-auth=sentry sentry_key=<key>` | metrics |
| Zipkin | Through a Collector | metrics, logs |

We test the Collector, Jaeger and Prometheus in each release. The others follow their own guides, so look there when
something is refused. For "only" and "for each" use the variables with `METRICS`, `TRACES` or `LOGS` in the name, and set
the kinds a tool does not take to `none`.

### In a `.env` file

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

## What needs a line from you

Most things need nothing. These do:

| You write | You forget it |
|---|---|
| `observed(..)` around a [cache or a disk you build](#your-own-cache-disk-or-mailer) and use directly | Its time is a gap in the trace |
| `record_db_error(&err)` after a failed query | The query is there, but it does not look failed |
| `in_request(stream)` around a streamed answer | Its queries are missing in the trace |
| `.instrument(span)` or `task(..)` in `tokio::spawn` | The work and its queries are missing in the request |
| `inject(&mut headers)` or `with_trace` for a call | The other service starts a trace of its own |
| `send(..)` for a call | The call works, but its time is a gap in the trace |
| `trace(router)` around routes you serve **without** `Cli` and `server::Builder` | Their requests have no span |

---

## It does not work

| What you see | Why, and what to do |
|---|---|
| The start line says `off` | The reason is in the line. Often the address is not set in *this* terminal, or `.env` is loaded after `init()` |
| No start line | Your log level is `warn`. Set `RUST_LOG=info` once |
| ``nothing is traced: the value of `init()` is gone already`` | You wrote `let _ = rustango_telemetry::init()?;`. Write `let _telemetry = ...` |
| ``nothing is traced: call `rustango_telemetry::init()` before `trace()` `` | `init()` must come before the line with `trace()` |
| ``call `rustango_telemetry::init()` first in `main` `` … `was built before it` | A cache, a disk, a mailer or the routes were made before `init()`. They have no spans. Move `init()` up |
| `OTEL_… is set, but nothing is traced` | This program never calls `init()`. Often it is a worker, with a `main` of its own. Did you call it? Then your build has two versions of rustango: look at `cargo tree -d` |
| Requests are there, jobs are not | The worker is another program. Give it `init()` and the variables too |
| A job has no link to its request | It was sent outside a request, or by a program without `init()` |
| `logging setup ignored: a tracing subscriber is already installed` | `.with_logging()` or `logging::setup()` is still there. Remove it |
| `the collector's port 4317 speaks gRPC` | Use port 4318 |
| `telemetry export failed … network error` | The collector is not there. Check the address. In a container `localhost` is the container itself |
| `… failed with status code: 401` or `403` | The key is missing or wrong |
| `… failed with status code: 404` | The address already has a path like `/v1/traces`, or this collector does not take metrics. For the second, set `OTEL_METRICS_EXPORTER=none` |
| `the last telemetry was not sent` | The collector did not answer while the app stopped. The last seconds are lost |
| Metrics come, traces do not | Look at `OTEL_TRACES_SAMPLER`. `always_off` and a ratio of `0` keep nothing |
| My spans are there, but not inside a request | The work runs in `tokio::spawn`. Make the span in the handler and hand it over: `tokio::spawn(work().instrument(info_span!("work")))` |
| A request has no query spans | Its queries run in `tokio::spawn`, or in a [streamed answer](#database-queries) |
| `some query spans are not sent` | A page makes more than 200 queries and cache calls, or the app more than 2,000 in a second. See [Database queries](#database-queries) |
| `some spans are not sent` | The app makes more spans than the collector takes. [Send only a part](#send-only-a-part), or set `OTEL_BSP_MAX_QUEUE_SIZE` higher than 2048 |
| `OTEL_PROPAGATORS asks for another header` | This crate knows `traceparent` only, which nearly every tool speaks. Set `OTEL_PROPAGATORS=tracecontext` or remove it |
| I see nothing for ten seconds | That is normal. Spans leave every 5 seconds, metrics every 60 |

---

## Limits

- The query of an address (`?page=2`) is never on a span, not even a harmless one. Put what you need on your own span.
- A stream ends in the trace when its headers leave. An open WebSocket is not counted as open.
- A router that you nest under the prefix of the admin shows as the admin: `GET /admin`.
- A wrong method (the answer 405) and a refused form token (CSRF) are counted, and have no span of your route.
- When the fallback answers 404, your own spans and those of the cache and files inside it are sent all the same, without the
  request around them.
- `record_db_error` in a page of the fallback marks the request, not the query.
- `span_events` sends only the lines written inside one of your own spans. A line written straight in a handler stays out.
- The connection pool has no spans of its own yet.
- A migration run has no spans. For the time of the whole command, wrap it: `task("migrate", ..)`.
- A refused permission shows only as the status 403. The span does not say which permission was missing.
- The header `baggage` is not read and not passed on.
- On SQLite, a query inside a span that your `spans` filter leaves out has no span either. On other databases it does.
- The time a query waits for a free connection is not in its span. Look for a gap before it.
- The start of a transaction (`BEGIN`) has no span on PostgreSQL. On SQLite its end has none either.
- A query in `tokio::spawn` has a span only when you hand the span over, see [It does not work](#it-does-not-work).
- A job queue that is not rustango's has no spans.
- A cache type of your own around an observed cache hides it: rustango can then no longer keep its rate limits out of the
  traces. Put `observed` on the outside: `cache::observed(Arc::new(MyCache::new(plain)))`.
- One `send` is one span, also when the client tried three times. The standard would like one for each try, but the client
  does not say when it tries again.
- `send` ends when the headers of the answer are there, and `load_stream` when the file opens. Reading the rest is not in
  the time.
- With [`trust_callers`](#calls-from-other-services) a page of rustango's own gets its span when it ends. Its queries are
  there, but your own spans in it, such as `login`, are traces of their own, and its log lines have no `trace_id`.
- It speaks HTTP, not gRPC.
