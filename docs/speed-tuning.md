# Making Rustango fast on axum

Good news first: a Rustango app is fast out of the box. You do not need to
tune anything to serve tens of thousands of requests per second.

This page is for the day you want more. It shows the few knobs that really
matter, what each one gives you, and how to measure it yourself. Spoiler: most
of the time the database is the limit, not your Rust code.

> **New to a term here?** *pool*, *middleware*, *layer* — see the
> [glossary](glossary.md). Want the numbers next to other frameworks? See
> [Benchmarks](benchmarks.md).

## Table of contents

- [Measure first](#measure-first)
- [The allocator: mimalloc](#the-allocator-mimalloc)
- [The pool: when the database is the limit](#the-pool-when-the-database-is-the-limit)
- [Ask once, not in a loop](#ask-once-not-in-a-loop)
- [Worker threads](#worker-threads)
- [One runtime per core](#one-runtime-per-core)
- [SQLite for development](#sqlite-for-development)
- [Middleware: what costs, what to keep](#middleware-what-costs-what-to-keep)
- [A short checklist](#a-short-checklist)
- [Measured numbers](#measured-numbers)
- [See also](#see-also)

---

## Measure first

Never tune by feel. Measure, change one thing, measure again.

Three numbers matter:

- **Requests per second (rps):** how many requests the app answers each second.
- **Latency:** how long one request takes. Look at p50 (a normal request) and
  p99 (the slowest 1 in 100). Users feel p99.
- **CPU per request:** how much work each request costs. Less CPU means more
  room on the same server, and a smaller cloud bill.

A simple load tool is [oha](https://github.com/hatoo/oha). Install it once:

```bash
cargo install oha
```

Then build your app in release mode and hit one endpoint:

```bash
cargo build --release
RUST_LOG=warn ./target/release/myapp &

# 64 clients at once, for 10 seconds.
oha -z 10s -c 64 http://127.0.0.1:8080/api/products
```

oha prints the requests per second and the latency spread. Run it three times
and take the middle result. A single run can be noisy.

Tips that save you from fake results:

- **Always use `--release`.** A debug build is like timing a sprinter in ski
  boots. The numbers tell you nothing.
- **Warm up first.** The first seconds open connections and fill caches. Run
  oha once and throw that result away.
- **Watch CPU while it runs** (`top` or `htop`). If your app sits at 100 % of
  every core, the app is the limit. If it does not, something else is: often
  the database or the pool.
- **Mind the logs.** The access log writes one line per request at `info`
  level. `RUST_LOG=warn` turns that off for the test. In production you
  usually want the log, so measure both ways.

## The allocator: mimalloc

Every Rust program asks for small pieces of memory all the time: a string here,
a list there. The **allocator** is the part that hands them out and takes them
back.

Think of a busy kitchen handing out plates. The default allocator is one shelf
of plates that all cooks share. Cooks bump into each other at the shelf.
**mimalloc** gives each cook a small stack of plates of their own. Less
bumping, faster service.

**How to turn it on.** A project from `cargo rustango new` already has it. Look
in your `Cargo.toml`:

```toml
[dependencies]
mimalloc = { version = "0.1", optional = true }

[features]
default = ["postgres", "mimalloc"]
mimalloc = ["dep:mimalloc"]
```

and at the top of `src/main.rs`:

```rust
// The `mimalloc` feature (on by default) swaps in a faster allocator.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
```

An older project can copy these lines. Note that `mimalloc` is a feature of
**your** app, not of Rustango.

To go back to the system allocator, build without it:

```bash
cargo build --release --no-default-features --features postgres
```

**What it gives you:**

- More requests per second where your app does the work itself (plain text,
  JSON, fast SQLite reads): about 7–12 % more.
- About the same rps where the database is the limit. But each request uses
  less CPU (11–21 % less), so the server has more room for other work.
- It costs a little memory: a few MiB more per process.

So keep it on. It is one of the cheapest wins you can get.

## The pool: when the database is the limit

A **pool** is a set of open database connections that requests share. Picture
a taxi rank. A request takes a taxi (a connection), rides to the database, and
gives the taxi back. Opening a new connection is slow, so the pool keeps a few
taxis waiting.

When every taxi is out, the next request waits in line. That is what "**the
pool is the limit**" means: the app could do more work, but it has no
connection to do it with.

How to tell: CPU is not full, but latency grows as you add clients. In our
benchmark, the pool had no free connection 59–76 % of the time on the database
endpoints. And three different web stacks all hit the same ceiling of about
36,000 rps. The database was the limit, not the code.

**What to do:**

1. **Make each request use fewer queries.** This is the biggest win by far.
   Fetch related rows in one query instead of one per row (see
   [The ORM](orm.md)). One query fewer beats any knob on this page.
2. **Size the pool.** Set `pool_max_size` in `[database]`, or
   `RUSTANGO_DB_MAX_CONNECTIONS` in the environment:

   ```toml
   [database]
   pool_max_size = 16
   ```

   A good first guess is about twice the number of CPU cores of the
   **database** server. Then measure. A bigger pool is not always faster: past
   a point the database just juggles more connections at once.
3. **Count every replica.** The database has its own limit (PostgreSQL: often
   100). Ten app servers with a pool of 16 need 160 connections. See
   [`pool_max_size`](database-tuning.md#pool_max_size).

**Under multi-tenancy (schema mode),** each tenant gets its own small pool: 3
connections by default (`[tenancy] scoped_pool_max_connections`).
One very busy tenant can hit that cap long before the database is busy. See
the tenant pool settings in [manage](manage.md).

**Make sure the settings are applied.** `Cli::with_settings(...)` and
`Cli::with_settings_from_env()` apply `[database]` to every pool. If your `Cli`
has no settings (the plain API template), call this first thing in `run()`:

```rust
rustango::sql::configure_pools(rustango::sql::PoolTuning::default());
```

It also turns off SQLite's memory statistics (see the next sections). The
environment variables still work either way.

## Ask once, not in a loop

You have a list of ids and want the rows. Do not run one query per id. Each
query is a trip to the database and back.

It is like shopping: take the whole list to the shop once. Do not drive home
after each tomato.

```rust
// Slow: 50 ids, 50 trips to the database.
let mut products = Vec::new();
for id in &ids {
    products.extend(Product::objects().where_(Product::id.eq(*id)).fetch(&pool).await?);
}

// Fast: 50 ids, one trip.
let products = Product::objects().where_(Product::id.is_in(ids)).fetch(&pool).await?;
```

The rows may come back in any order: add `.order_by(...)` if it matters. An
empty list is fine and gives no rows. For related rows, use `select_related` or
`prefetch_related`: see [the ORM guide](orm.md).

## Worker threads

A **worker thread** is one of the threads that run your request handlers.
`#[rustango::main]` starts one per CPU core. That is usually right.

To change the number, set an environment variable:

```bash
TOKIO_WORKER_THREADS=4 ./target/release/myapp
```

When to change it:

- **When the database is on the same machine.** Leave some cores for it.

In a Linux container with a CPU limit you have nothing to do: the number of
threads follows the limit.

More threads than cores does not make the app faster. It just adds switching.

New connections are accepted on one thread for every four workers, at most 16.
Up to 4,096 more clients can wait in line. There is nothing to set, but the
system can make the line shorter: on Linux, `net.core.somaxconn` is the limit.

## One runtime per core

Normally all worker threads share one queue of work. A request can start on one
core and finish on another. That is fair, but the cores spend time talking to
each other.

You can give each core its own small server instead. A connection then stays on
the core that accepted it. Think of a supermarket: one long shared line, or one
line per checkout.

```toml
# config/prod_settings.toml
[server]
runtime = "per-core"
```

| Value | What it does |
|---|---|
| `"shared"` (or not set) | One runtime for all threads. The default. |
| `"per-core"` | One runtime per core. Not on Windows. |

Or set a variable. It wins over the file:

```bash
RUSTANGO_SERVE_RUNTIME=per-core ./target/release/myapp
```

Use the variable if your app does not read settings: that is an app without
`Cli::with_settings...`, or one built with `AppBuilder`.

Any other value stops the start with an error, so a typo cannot hide. On Windows,
`per-core` does too: use `shared` there.

**What it gives you.** In our test with 4 server cores and 256 clients, against
`shared`: about 9 % more plain requests, 16 % more requests with one PostgreSQL
query, and 6 % more in a `Cli` app with the usual settings. Measure your own app.

**The number of cores** is the number of worker threads, so
`TOKIO_WORKER_THREADS` sets it.

**Give it a big enough pool.** Each core gets its own part of the database pool,
and so do the background jobs. That needs at least 2 connections for each part:

```text
pool_max_size >= 2 × (cores + 1)      # 8 cores: at least 18
```

A smaller pool still works, but all cores share it, and database requests can
then be **slower** than in `shared` mode. The server logs a warning at start with
your numbers and the size to set. `cargo run -- check --deploy` says the same,
for the machine it runs on.

This often happens with many small tenant pools. The warning is about the main
pool only. For the tenant pools, the start log has an `INFO` line.

A busy core can borrow free connections from the others: at once when they were
not used lately, after about a tenth of a second otherwise.

**Never block in a handler.** In `shared` mode another thread can pick up the
waiting requests. In `per-core` mode they wait on that core. Use
`tokio::task::spawn_blocking` for slow, blocking work.
`tokio::task::block_in_place` panics in this mode.

Good to know:

- Background jobs, the scheduler and tenant provisioning stay on the main
  runtime. A process that only runs jobs (`run-workers`) ignores the setting.
- `#[rustango::main]` sets the stack size of the core threads too.
  `RUST_MIN_STACK` does not.
- `after_connect` hooks run on the main runtime, and `min_connections` keeps
  connections open for the main part only.

### Switch and switch back

Before you set `per-core`, check four things:

1. **No handler blocks.** Look for slow file reads, password hashing, big loops
   and `std::thread::sleep`. Move them into `tokio::task::spawn_blocking`.
2. **No `tokio::task::block_in_place`,** in your code or in a crate you call.
   It panics.
3. **The pool is big enough.** Set `[database] pool_max_size` to at least
   2 × (cores + 1). `cargo run -- check --deploy` tells you if it is not.
4. **The server does not run on Windows.**

Then set `runtime = "per-core"` and restart. Read the start log. It names the mode:

```text
INFO rustango::server: serving on the per-core runtime cores=8
```

If there is a warning about the database pool, fix that first. Then measure your
own app in both modes.

To switch back, set `runtime = "shared"` or delete the line, and restart. In a
hurry? `RUSTANGO_SERVE_RUNTIME=shared` wins over the file. Nothing is stored, so
you can switch as often as you like. Your code, your data and your URLs stay the
same.

### Connection limits

These three keys work in both modes. The defaults are fine for most apps.

| `[server]` key | Variable | Default | What it does |
|---|---|---|---|
| `max_connections` | `RUSTANGO_MAX_CONNECTIONS` | 10 000 | Connections open at once, WebSockets too. The next client waits. |
| `header_read_timeout_secs` | `RUSTANGO_HEADER_READ_TIMEOUT_SECS` | 30 | How long a new connection may take to send its first request. |
| `keep_alive_timeout_secs` | `RUSTANGO_KEEP_ALIVE_TIMEOUT_SECS` | 75 | How long an idle connection stays open. Keep it above the idle timeout of your proxy, or users see 502 errors. |

The variable wins over the file. A `0` in the file stops the start with an error.
A `0` in a variable is skipped with a warning.

## SQLite for development

SQLite is great for development and tests: no server, just a file. Rustango
sets it up for speed already:

- **WAL mode** for a file database. Readers do not block the writer.
- **`synchronous = NORMAL`** under WAL. A commit skips the slow disk flush. An
  app crash loses nothing. A power cut can lose the last few commits.
- **Memory statistics off.** With them on, every SQLite allocation takes one
  lock for the whole process. A busy list endpoint then spends most of its time
  in line for it. `configure_pools` turns them off at boot (see
  [the pool section](#the-pool-when-the-database-is-the-limit)). Keep
  `sqlite_memory_stats` at `false`.
- **A WAL checkpoint every second,** so the WAL file does not grow forever.

Remember: SQLite has **one writer at a time**, whatever the pool size. A bigger
pool helps reads, never writes. For production with many writers, use
PostgreSQL or MySQL. Details are in
[Database tuning](database-tuning.md#backends-differ).

## Middleware: what costs, what to keep

**Middleware** is code that runs around every request: before your handler and
after it. Each piece is a **layer**. More layers, more work per request. See
[Middleware](middleware.md) for the full list.

We measured the whole stack that `Cli` mounts, not each layer alone. On
endpoints that do no database work, the stack is a real part of the CPU cost.
On endpoints that talk to the database, it is small next to the query.

**Keep these.** They are cheap and they protect you. Turning them off to win a
benchmark is like taking the brakes off a car to make it lighter.

| Layer | Why keep it |
|---|---|
| Security headers | Stops clickjacking, sniffing and friends. See [Security headers](middleware.md#security-headers). |
| Request id | Ties every log line of one request together. |
| Error format | Every error answer has the same shape, panics included. |
| Panic guard | A panic in a handler becomes a 500, not a dropped connection. |
| Body limit, request timeout | Stop a huge upload or a stuck request from eating the server. |
| Allowed hosts, CSRF | Block forged requests. |

**Look at these.** They cost more, or only help some apps.

| Layer | What to know |
|---|---|
| Access log | One log line per request. Keep it in production, but ship logs fast (stdout, not a slow file). `[logging] access_log = false` turns it off. See [The access log](logging.md#the-access-log). |
| Compression | Costs CPU on every big response. Often better done by your proxy (nginx, a CDN). Or [lower the level](#the-compression-level). |
| ETag | Hashes the response body. Helps only when clients send `If-None-Match`. |
| CSP nonce | With the `admin` feature on, `Cli` adds it to every response. An API-only app can build without `admin`. |
| Debug panel, live reload | Development only. Never in production. |

### The compression level

Compression works like packing a suitcase. Pack fast, and it is bigger. Fold
everything neatly, and it is smaller, but it takes time.

The **level** says how neatly, from 1 to 9. Turn compression on for your own
routes in the settings. It needs the `compression` feature:

```toml
[server]
compression_level = 4
```

Without this key, nothing is compressed. The admin pages are not compressed
either way.

Or add the layer in code, for the whole router or a part of it. Its default level
is 4:

```rust
use rustango::middleware::compression::{CompressionLayer, CompressionRouterExt};

let app = app.compression(CompressionLayer::new().level(1));
```

We measured JSON answers of 4 to 8 KB:

| Level | Time per answer | Size of the answer |
|---|--:|--:|
| 1 | about 15 µs | 27–36 % bigger than level 4 |
| 4 (default) | about 27 µs | |
| 6 | about 32 µs | 1 % smaller than level 4 |

Pick 1 when the CPU is full and your clients are near, such as other services in
the same data centre. Keep 4 for browsers and phones: there the network is slower
than your CPU.

## A short checklist

1. Build with `--release`. Always.
2. Keep mimalloc on.
3. Count the queries per request. Remove the ones you do not need.
4. Size the pool to the database, and count every replica.
5. Make sure `configure_pools` runs before the first pool opens.
6. Try `[server] runtime = "per-core"` with a big enough pool, and measure. Read
   [Switch and switch back](#switch-and-switch-back) first.
7. Keep the safety layers. Drop only the dev-only ones.
8. Measure again. Celebrate. Maybe with a coffee (a fast one).

<!-- measured-version -->
## Measured numbers

These numbers come from one benchmark run, measured on version 0.97.1 on
2026-12-19. Machine: Apple M3 Pro, 4 worker threads, a pool of 16 (SQLite: 10),
oha on the same machine, each number the middle of 3 runs. They will move a
little from release to release. The full tables are on the
[Benchmarks](benchmarks.md) page.

**Requests per second, 64 clients, mimalloc on:**

| Endpoint | PostgreSQL | MySQL | SQLite |
|---|--:|--:|--:|
| Plain text | 192,690 | 193,865 | 194,490 |
| JSON | 193,102 | 194,262 | 194,359 |
| One row by id | 35,888 | 34,325 | 137,513 |
| List of 50 rows | 30,815 | 16,337 | 58,414 |
| Create one row | 22,458 | 7,979 | 29,698 |

**mimalloc against the system allocator:**

| | Plain text / JSON | One row | List | Create | CPU per request (one row, list) |
|---|--:|--:|--:|--:|--:|
| PostgreSQL | +7 % | +1 % | +2 % | -1 % | -11 % |
| MySQL | +8 % | +1 % | +2 % | 0 % | -14 to -21 % |
| SQLite | +8 % | +12 % | +10 % | -1 % | -11 % |

Peak memory (RSS) went up 2–4 MiB per process with mimalloc.

**The pool:** on PostgreSQL, with a pool of 16, the pool had no free
connection 59–76 % of the time on the database endpoints. Each ORM call was
one round trip to the database.

**The middleware stack:** the same ORM served by actix-web, with no `Cli`
layers, used about 22 % less CPU per request on plain text, at the same rps.
See [Rustango with actix-web](actix-web.md#measured-numbers).

## See also

- [Database tuning](database-tuning.md): every pool setting.
- [Middleware](middleware.md): all built-in layers.
- [Logging](logging.md): the access log and log levels.
- [Benchmarks](benchmarks.md): Rustango next to other frameworks.
- [Rustango with actix-web](actix-web.md): the ORM without axum.
