# Background jobs

Some work shouldn't happen during a request — sending a welcome email, resizing
an upload, syncing a third-party API. Doing it inline makes the user wait and
couples the response to a flaky external call. A **background job** moves that
work onto a queue: the handler returns immediately, and a pool of workers runs
the job moments later, with **automatic retries** and a **dead-letter** path for
failures.

[![Background jobs in Rustango: a handler dispatches a Job onto a queue, worker tasks run it, retryable failures back off and retry, fatal ones go to a dead-letter handler](img/jobs.png)](img/jobs.png)

> **New to a term here?** *queue*, *worker*, *retry/backoff*, *dead-letter* — see
> the [glossary](glossary.md).

> **Source:** `rustango::jobs` (`Job`, `JobQueue`, `InMemoryJobQueue`,
> `JobError`, `JobDeadLetter`) and `rustango::jobs::DatabaseJobQueue` (the
> table-backed queue, alias of `pg::PgJobQueue`) — behind the `jobs` feature;
> `DatabaseJobQueue` and `make:worker` also need `jobs-postgres` (both in `batteries`, not in the default set).
>
> **Runnable version:** the in-memory, retry, and dead-letter snippets are
> copied from [`jobs_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_doc.rs)
> (`cargo test -p rustango --test jobs_doc`); the persistent queue is dogfooded
> on SQLite by
> [`jobs_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_sqlite_live.rs)
> (`cargo test -p rustango --features sqlite,jobs-postgres --test jobs_sqlite_live`).

## Table of contents

- [Step 1 — Define a job](#step-1--define-a-job)
- [Step 2 — Start a queue](#step-2--start-a-queue)
- [Step 3 — Dispatch from a handler](#step-3--dispatch-from-a-handler)
- [Step 4 — Wire it into your app](#step-4--wire-it-into-your-app) — the full example
- [Delayed, cancellable and unique jobs](#delayed-cancellable-and-unique-jobs)
- [Running the workers (CLI + production)](#running-the-workers-cli--production)
- [Retries and backoff](#retries-and-backoff)
- [The job context: id, attempt, stop](#the-job-context-id-attempt-stop)
- [The dead-letter handler](#the-dead-letter-handler)
- [Run history: when did it run, and how long?](#run-history-when-did-it-run-and-how-long)
- [The Jobs page in the admin](#the-jobs-page-in-the-admin)
- [The persistent queue (production)](#the-persistent-queue-production) · [Sealed payloads](#sealed-payloads-keep-a-jobs-data-secret)
- [Who started this job?](#who-started-this-job)
- [Jobs under multi-tenancy](#jobs-under-multi-tenancy)
- [Scheduled sweeps under multi-tenancy](#scheduled-sweeps-under-multi-tenancy)
- [Scheduler shutdown](#scheduler-shutdown)
- [Reference](#reference)
- [See also](#see-also)

---

## Step 1 — Define a job

A job is a serializable struct that implements `Job`. The payload is what gets
queued (serialized to JSON); `run()` is the work. `NAME` routes a queued payload
back to its handler, so it must be unique.

Scaffold a skeleton with the CLI — `cargo run -- make:job WelcomeEmail` writes
`src/welcome_email.rs` and adds `pub mod welcome_email;` to `src/lib.rs` — or write it
by hand:

```rust
// src/welcome_email.rs
use rustango::jobs::{Job, JobError};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "welcome email job ran");
        Ok(())
    }
}
```

`run()` gets only the payload: no database pool, no mailer. So put in the payload
what the job needs, such as the address. [Step 4](#step-4--wire-it-into-your-app)
gives the job a mailer, so it can really send.

`run()` returns:

- `Ok(())` — done.
- `Err(JobError::Retryable(msg))` — transient; the worker retries with backoff.
- `Err(JobError::Fatal(msg))` — permanent; skip retries, dead-letter it now.

Override `const MAX_ATTEMPTS: u32 = 3;` on the impl to change the ceiling on
**total attempts** — not retries. The default of 5 is one initial run plus four
retries; `MAX_ATTEMPTS = 3` gives two retries. `0` counts as `1`: the job runs
once.

A handler that needs state the payload cannot carry, such as a mailer, can be
registered with `queue.register_with(move |job: WelcomeEmail, _ctx| async move { … })`.
That closure runs in place of `Job::run`, and it can hold values you move into
it. Both built-in queues support it. Step 4 shows a full one.

`Job` and `JobQueue` use native `async fn`: write `async fn run(&self)` as above, with no `#[async_trait]` and no `async-trait` dependency. Only a trait you use as `dyn`, such as an auth backend, still needs `#[async_trait]`.

---

## Step 2 — Start a queue

For a single process (and for dev and tests), `InMemoryJobQueue` runs jobs on
tokio worker tasks — no database. **Register every job type, then `start()` the
workers** (jobs aren't picked up until you do):

```rust
use rustango::jobs::{InMemoryJobQueue, JobQueue, JobRegistry};
use std::sync::Arc;

let queue = Arc::new(InMemoryJobQueue::with_workers(4));   // 4 worker tasks
queue.register::<WelcomeEmail>().await;                    // before start/dispatch
queue.start().await;

// ... app runs ...

queue.shutdown().await;   // on shutdown: drain in-flight jobs, then stop
```

`shutdown()` gives running jobs a grace period (`shutdown_grace`, default 5s),
then aborts and re-queues them. Queued jobs and parked retries stay queued, and
`start()` again picks them up.

Jobs are **at-least-once**. A running job sees the stop through
[`JobCtx::stopping`](#the-job-context-id-attempt-stop), and an aborted
job runs again from the start (the DB queue releases its row even if the job had
just finished). The abort spends an attempt. Make every job idempotent.

Keep the `Arc<InMemoryJobQueue>` in your app state so handlers can reach it.

> **In-memory means in-memory.** Jobs queued or in-flight are **lost on
> restart**. For anything you can't afford to drop, use the
> [persistent queue](#the-persistent-queue-production).

---

## Step 3 — Dispatch from a handler

Once the queue is running, dispatch is one call — it enqueues and returns
immediately, so the request doesn't wait for the work:

```rust
queue.dispatch(&WelcomeEmail { to: "ada@example.com".into() }).await?;
```

A worker picks it up and runs `run()` moments later. Verified end to end: three
dispatched jobs all run on the workers.

```rust
for to in ["a@example.com", "b@example.com", "c@example.com"] {
    queue.dispatch(&WelcomeEmail { to: to.into() }).await.unwrap();
}
// → all three WelcomeEmail::run() calls execute on the worker pool
```

---

## Delayed, cancellable and unique jobs

`dispatch_at` queues a job to run later and returns its `JobId`. Store the id
(`id.to_string()`), and `cancel` drops the job until a worker starts it:

```rust
use rustango::jobs::{Dispatch, JobId, JobSink, UniqueKey};

let when = chrono::Utc::now() + chrono::Duration::days(7);
let id = queue.dispatch_at(&DeleteAccount { user_id: 42 }, when).await?;
account.deletion_job = Some(id.to_string());

// Later, maybe from another process:
let id: JobId = stored.parse()?;
let dropped = queue.cancel(&id).await?;   // false once the job runs or ran
```

`enqueue` takes every option. A `UniqueKey` keeps one job of a type with that
key queued or running; a second dispatch returns `Enqueued::Duplicate` with the
first job's id and queues nothing:

```rust
let key = UniqueKey::new(format!("delete-account:{}", user.id))?;
let queued = queue
    .enqueue(&DeleteAccount { user_id: user.id }, Dispatch::at(when).unique(key))
    .await?;
let id = queued.id();   // the new job, or the one already queued
```

- `cancel` also drops a job waiting on a retry. It never stops a running job.
- A key is 1 to 200 characters, with no leading or trailing whitespace, and
  compared exactly (case counts) on every backend. It is free again once its
  job finishes, dead-letters or is cancelled.
- On the database queue a key needs the `unique_key` column, which
  `ensure_table` adds; until then a unique dispatch is refused.
- In an `atomic` block, both queues hold the key from the `enqueue`: a
  second one in the block returns `Duplicate`, and a rollback frees it.

---

## Step 4 — Wire it into your app

Putting Steps 1–3 together for the app from [Getting started](getting-started.md):
give the job a mailer, register it **once at boot**, start the workers, hand the
queue to a route, and drain on shutdown.

First the job file. It keeps the `WelcomeEmail` job from Step 1 and adds two
things: a `register` function and a `/signup` route.

```rust
// src/welcome_email.rs
use std::sync::Arc;

use axum::{http::StatusCode, routing::post, Extension, Json, Router};
use rustango::email::{BoxedMailer, Email};
use rustango::jobs::{InMemoryJobQueue, Job, JobError, JobRegistry, JobSink};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    // Not called here: `register` below gives the queue a handler instead.
    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "welcome email job ran");
        Ok(())
    }
}

/// Register the job with a handler that holds the mailer. Call it once at
/// boot, before `start()`.
pub async fn register<Q: JobRegistry>(queue: &Q, mailer: BoxedMailer) {
    queue
        .register_with(move |job: WelcomeEmail, _ctx| {
            // The closure runs once per job, so each run takes its own copy.
            let mailer = mailer.clone();
            async move {
                Email::new()
                    .to(job.to)
                    .subject("Welcome")
                    .body("Thanks for signing up.")
                    .send(&*mailer)
                    .await
                    .map_err(|e| {
                        if e.is_retryable() {
                            JobError::Retryable(e.to_string()) // mail server down
                        } else {
                            JobError::Fatal(e.to_string()) // bad address: no retry
                        }
                    })
            }
        })
        .await;
}

#[derive(Deserialize)]
pub struct Signup {
    pub email: String,
}

async fn signup(
    Extension(queue): Extension<Arc<InMemoryJobQueue>>,
    Json(form): Json<Signup>,
) -> StatusCode {
    // ... create the user here ...
    // `dispatch` returns at once; a worker sends the email.
    match queue.dispatch(&WelcomeEmail { to: form.email }).await {
        Ok(()) => StatusCode::CREATED,
        Err(e) => {
            tracing::error!(error = %e, "could not queue the welcome email");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

pub fn router(queue: Arc<InMemoryJobQueue>) -> Router {
    Router::new()
        .route("/signup", post(signup))
        .layer(Extension(queue))
}
```

`mailer` is an `Arc`, so `&*mailer` passes the mailer inside it.

Then `src/main.rs`. This is the scaffolded file from Getting started, with the
queue added. The scaffolder puts the body in `run()`; the lines go there. The
lines marked `NEW` are the additions — keep the admin and settings lines:

```rust
// src/main.rs: keep the scaffolded main(), which calls run()
use std::sync::Arc;

use myblog::urls;
use rustango::jobs::{InMemoryJobQueue, JobQueue}; // NEW

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let loaded = rustango::config::Settings::load_from_env();
    let settings = loaded.as_ref().cloned().unwrap_or_default();
    let admin_settings = settings.clone();

    // NEW 1. The mailer, from the [mail] settings (see the email guide).
    let mailer = rustango::email::from_settings(&settings.mail)?;

    // NEW 2. Build the queue and register every job type BEFORE start().
    let queue = Arc::new(InMemoryJobQueue::with_workers(4));
    myblog::welcome_email::register(&*queue, mailer).await;
    queue
        .on_dead_letter(|dl| async move {
            tracing::error!(job = dl.name, attempts = dl.attempts, error = %dl.error,
                            "job dead-lettered");
        })
        .await;

    // NEW 3. Start the workers — tokio tasks that run inside THIS process.
    queue.start().await;
    let draining = Arc::clone(&queue);

    rustango::manage::Cli::new()
        // NEW 4. Mount the /signup route, which holds the queue.
        .api(urls::api().merge(myblog::welcome_email::router(queue)))
        .try_nest_with(urls::admin_prefix(&settings), move |pool| {
            urls::admin_router(pool, &admin_settings)
        })
        .with_health()
        .with_loaded_settings(loaded)
        // NEW 5. Drain the queue after the server stops (SIGINT and SIGTERM).
        .on_shutdown(move || async move { draining.shutdown().await })
        .run()
        .await
}
```

Try it with `cargo run`, and in another terminal:

```bash
curl -X POST http://localhost:8080/signup \
     -H "content-type: application/json" \
     -d '{"email":"ada@example.com"}'
```

The request returns `201` at once. With the default console mail backend, the
email prints in the server's terminal a moment later.

To send an `Email` you build in the handler, you do not need your own job type:
`rustango::email::jobs::register_email_job` and `dispatch_email` do it in two
calls. See [Send it off the request](email.md#send-it-off-the-request).

> **Put the drain in `on_shutdown`, not after `run()`.** Earlier
> versions of this example
> called `queue.shutdown()` on the line *after* `run()`, and that line could
> never execute: nothing handled SIGTERM, so an orchestrator's stop killed
> the process outright. `run()` now returns on signal, so code after it does
> run — but `on_shutdown` is still the right place, because it also runs on
> the tenancy path and orders correctly against the server's own drain.

> **Store the concrete queue type.** The `JobQueue` trait is **not object-safe**
> (its `register`/`dispatch` are generic), so you can't hold `Arc<dyn JobQueue>`
> in state — keep the concrete `Arc<InMemoryJobQueue>` (or `Arc<DatabaseJobQueue>`).

### A job that reads the database

`Cli::jobs` builds the queue once `runserver` has migrated the database, so a
job can hold the server's pool. The builder gets a `JobsInit`: the pool, the
app's one mailer (`Cli::mailer`, else `[mail] backend`), the settings and the
tier. The `Cli` starts the queue, gives it to handlers as
`Extension<Arc<DatabaseJobQueue>>`, and runs its `shutdown()` after the drain,
before `on_shutdown`:

```rust
// src/main.rs
use myblog::blog::models::Post;
use myblog::welcome_email::WelcomeEmail;
use rustango::email::Email;
use rustango::jobs::{DatabaseJobQueue, JobError, JobRegistry, JobsInitError};
use rustango::sql::FetcherPool;

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::manage::Cli::new()
        .with_settings_from_env() // [mail] backend builds the app's one mailer
        // Runs once the database is migrated, with the server's pool.
        .jobs(|init| async move {
            DatabaseJobQueue::ensure_table(init.pool()).await?;
            let queue = DatabaseJobQueue::with_workers(init.pool().clone(), 4);
            let pool = init.pool().clone();
            let mailer = init.mailer().cloned()
                .ok_or_else(|| JobsInitError::other("set [mail] backend"))?;
            queue
                .register_with(move |job: WelcomeEmail, _ctx| {
                    let (pool, mailer) = (pool.clone(), mailer.clone());
                    async move {
                        let posts = Post::objects()
                            .fetch(&pool)
                            .await
                            .map_err(|e| JobError::Retryable(e.to_string()))?;
                        Email::new()
                            .to(job.to)
                            .subject("Welcome")
                            .body(format!("There are {} posts waiting for you.", posts.len()))
                            .send(&*mailer)
                            .await
                            .map_err(|e| JobError::Retryable(e.to_string()))
                    }
                })
                .await;
            Ok(queue)
        })
        .run()
        .await
}
```
`Cli::jobs` is for a single-database app: with `Cli::tenancy()` it is refused
(`JobsUnderTenancy`), because its job table would live in the registry, which
workers never write. For work in each tenant's database use
[`Cli::tenant_jobs`](#jobs-under-multi-tenancy). On the prod tier a `console` or `memory` mailer stops the boot.

---

## Running the workers (CLI + production)

`start()` spawns the workers as **tokio tasks inside the current process**. So
when you launch your app with the CLI — `cargo run` (which runs the server) —
the workers run right alongside it. For most apps that's all you need: **one
process serves requests *and* drains the queue**; there's no separate worker
command.

```bash
cargo run                 # starts the server AND the in-process workers
cargo run -- make:job WelcomeEmail   # scaffold a new job type
```

### `run-workers`: the same binary, no HTTP

A binary that registers its queue with `Cli::jobs` (or `Cli::tenant_jobs` with
`Cli::tenancy()`) and, without tenancy, its scheduler with `Cli::scheduler` can run just those:

```bash
cargo run -- run-workers
```

It never migrates: it waits until the database (under
tenancy the registry and every tenant) holds every migration of this binary,
then starts the queue and the scheduler, and binds no port unless you ask for [probes](#probes-for-run-workers). That needs an engine
v2 project; on engine v1, or to skip the wait, set `[migrate] boot = "off"`.
`[migrate] database_url` is used for the wait like at boot. The `seed` and
`before_serve` hooks do not run. It logs `workers running` every minute on
`rustango::workers`. It writes nothing to the registry: the boot checks it runs
are read-only.

On SIGTERM it stops the scheduler, then the queue or queues (running jobs finish within
the queue's shutdown grace), then runs `on_shutdown`. With no queue and no
scheduler registered it exits with an error. `runserver` starts the scheduler
too unless it gets `--no-scheduler`, so give web pods the flag when workers run
elsewhere:

```rust
Cli::new()
    .jobs(|init| async move { /* build the queue */ })
    .scheduler(|init| {
        let s = Scheduler::new();
        s.every("sweep", Duration::from_secs(300), || async { /* .. */ });
        s
    })
```

`Cli::scheduler` is refused with `Cli::tenancy()` (`SchedulerUnderTenancy`): its
pool would be the registry's. The scheduler's `every` ticks from each process's own start, so run one
`run-workers` pod for it, or guard the task with `once_per_period`. Under tenancy start your own loop in
[`Cli::tenant_tasks`](tenancy.md#tenant-pools-in-a-background-task), which gets every tenant's pool.

#### Probes for `run-workers`

A *probe* is a small HTTP question that Kubernetes asks your pod again and again:
"are you alive?" and "are you ready?". A worker has no web server, so by default
nothing answers. Give it an address, and it answers these two questions and
nothing else:

```bash
cargo run -- run-workers --probe-addr 0.0.0.0:8081
curl -i http://127.0.0.1:8081/ready
```

```yaml
livenessProbe:
  httpGet: { path: /health, port: 8081 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /ready, port: 8081 }
  periodSeconds: 5
```

| Path | Answer |
|---|---|
| `/health` | 200 as soon as the process starts, also during a long wait for migrations. 503 when the main loop of `run-workers`, or under tenancy the loop that hands out tenant jobs, has not moved for 30 seconds. Kubernetes then restarts the pod. |
| `/ready` | 503 while it waits for migrations and while it stops. 200 when the workers run and the database answers (with tenancy: the registry). |

`/health` watches the process, not your jobs: one slow job does not make it fail,
and a database that is down does not either. A restart would not repair those.

The address comes from `--probe-addr`, then the variable `RUSTANGO_PROBE_ADDR`,
then `probe_addr` under `[workers]` in the settings file. If the port is taken,
the process stops at once and says so. The answers hold only a status, no names
and no errors. Keep the port inside your cluster anyway.

### A dedicated worker process (production)

At scale you often want workers **separate** from the web tier — so a traffic
spike can't starve jobs, and you scale each independently. With the
[persistent queue](#the-persistent-queue-production) every process pulls from the
same `rustango_jobs` table, so just run a second, server-less binary that builds
the queue, starts it, and blocks until a signal. `cargo run -- make:worker Worker`
writes a skeleton. Here the worker opens its own pool, so its `register_with`
closure can hold the pool and the mailer. The job reads the `Post` model from
Getting started:

```rust
// src/bin/worker.rs — run with `cargo run --bin worker`
use std::sync::Arc;

use myblog::blog::models::Post;
use myblog::welcome_email::WelcomeEmail;
use rustango::email::Email;
use rustango::jobs::{DatabaseJobQueue, JobError, JobQueue, JobRegistry};
use rustango::sql::{FetcherPool, Pool};

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A worker never runs main.rs, so it loads `.env` and the settings itself.
    rustango::env::load_dotenv();
    let settings = rustango::config::Settings::load_from_env()?;
    let mailer = rustango::email::from_settings(&settings.mail)?;
    let pool = Pool::connect_from_env().await?; // DB_* or DATABASE_URL
    DatabaseJobQueue::ensure_table(&pool).await?;

    let queue = Arc::new(DatabaseJobQueue::with_workers(pool.clone(), 8));
    // Register the SAME job types the web process dispatches.
    queue
        .register_with(move |job: WelcomeEmail, _ctx| {
            let pool = pool.clone();
            let mailer = mailer.clone();
            async move {
                let posts = Post::objects()
                    .fetch(&pool)
                    .await
                    .map_err(|e| JobError::Retryable(e.to_string()))?;
                Email::new()
                    .to(job.to)
                    .subject("Welcome")
                    .body(format!("There are {} posts waiting for you.", posts.len()))
                    .send(&*mailer)
                    .await
                    .map_err(|e| JobError::Retryable(e.to_string()))
            }
        })
        .await;
    queue.start().await;

    // Blocks until Ctrl-C (SIGINT) *or* SIGTERM. `tokio::signal::ctrl_c()`
    // alone is SIGINT-only on Unix, so a worker waiting on it is killed
    // outright by `docker stop` / a pod eviction and drains nothing.
    rustango::server::shutdown::shutdown_signal().await;
    queue.shutdown().await;                     // drain in-flight, then exit
    Ok(())
}
```

Deploy it as its own container/service and scale to **N replicas** — they all
pull from the shared table safely. The web process only dispatches: it must
still `register` every job type it dispatches (no `start()` needed), or build
its queue with `.allow_unregistered_dispatch()`; an unregistered dispatch is
refused. A started queue frees a crashed worker's rows itself (see
[Recovering crashed workers](#the-persistent-queue-production)).

Two different queues on one table (say, a mailer and a report runner with their
own handlers) pick each other's jobs. Give each its own name with
`.queue_name("mailer")` on the dispatching and the working side: a named queue
runs only its jobs, an unnamed one only unnamed jobs. Spell the name the same
on both sides: "Mailer" and "mailer" are two queues.
Workers from before `queue_name` existed ignore it and run named jobs too:
stop them before you dispatch on a named queue.

---

## Retries and backoff

A job that returns `Retryable` is re-queued with **exponential backoff** (1s, 2s,
4s, 8s, …, capped at 1024s) until `MAX_ATTEMPTS` total attempts are spent. Use it
for transient failures — a timeout, a rate-limited API, a deadlock:

```rust
impl Job for FlakyImport {
    const NAME: &'static str = "flaky_import";
    async fn run(&self) -> Result<(), JobError> {
        match call_external_api().await {
            Ok(_)  => Ok(()),
            Err(e) => Err(JobError::Retryable(e.to_string())),   // try again later
        }
    }
}
```

The backing test dispatches a job that fails once then succeeds, and asserts it
**ran more than once and eventually succeeded** — the retry actually happens.

To change the wait for every job of a type, override
`fn retry_backoff(failed_attempt: u32) -> Duration` on the impl
(`failed_attempt` is 0 after the first run). To set the cap or the wait from
the payload, override `fn max_attempts(&self) -> u32` or
`fn retry_delay(&self, failed_attempt: u32) -> Duration`; by default they
return `MAX_ATTEMPTS` and `retry_backoff`. The cap is read at dispatch.
`jobs::exponential_backoff(base, failed_attempt)` is the default curve with your
own base: `base`, doubled per failure, capped at `base · 1024`.

---

## The job context: id, attempt, stop

Both queues call `Job::run_with(&self, ctx: &JobCtx)`. By default it calls
`run()`, so jobs that implement only `run` work unchanged. Override it to read:

- `ctx.id()` — the job's id, the same on every retry. Unique on its queue only.
- `ctx.idempotency_key(scope)` — the id under your scope, for an outside system.
- `ctx.attempt()` — 1 for the first run, 2 for the first retry.
- `ctx.stopping()` / `ctx.is_stopping()` — the queue is shutting down; finish
  within `shutdown_grace` or the run is aborted and re-queued. On the database
  queue they also fire when the run lost its lease (`ctx.lease_lost()`): another
  worker took the row, so stop early, as this run's result is dropped.

Use `idempotency_key` as the key an outside system sees, so a retried charge is
not charged twice. The database queue's id is the row id plus its enqueue time,
so a recreated table does not repeat it. Tenants with their own job tables still
start at row 1, so pass a scope that tells the tables apart, such as the tenant
slug:

```rust
use rustango::jobs::{Job, JobCtx, JobError};

impl Job for ChargeCard {
    const NAME: &'static str = "charge_card";

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("ChargeCard runs through run_with".into()))
    }

    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let key = ctx.idempotency_key(&self.tenant);   // same key on every retry
        stripe_charge(self.order_id, self.cents, &key)
            .await
            .map_err(|e| JobError::Retryable(e.to_string()))
    }
}
```

A handler passed to `register_with` gets the payload and the `JobCtx`:
`register_with(|job: T, ctx: JobCtx| async move { … })`.

### A job that starts another job

Sometimes one job ends and a second one must start, like a runner who hands over
the baton. The second job is a *follow-up*. Queue it with `ctx.enqueue`:

```rust
use rustango::jobs::{Dispatch, JobCtx, JobRegistry as _};
use std::time::Duration;

queue
    .register_with(|order: PayOrder, ctx: JobCtx| async move {
        // ... take the payment, then:
        let receipt = SendReceipt { order_id: order.order_id };
        ctx.enqueue(&receipt, Dispatch::after(Duration::from_secs(60))).await?;
        Ok(())
    })
    .await;
queue.register::<SendReceipt>().await; // the follow-up needs a handler too
```

- The follow-up goes to the queue this job came from. On a tenant's worker it
  goes to the same tenant. You do not need to carry the queue around.
- It works on every built-in queue. A job type with no handler there is refused
  with an error.
- If the database is busy or away for a moment, `?` ends this run and the job is
  tried again later. The work before the `enqueue` then runs again too.
- `ctx.pool()` is the database of this queue (the tenant's own one on a tenant's
  worker). It is an `Option`: the in-memory queue has no database, so there it is
  `None`.
- Inside an `atomic` block on `ctx.pool()` (a transaction: all of it is saved, or
  none) the follow-up is saved together with your other writes. No worker sees it
  before the commit. The block needs its own copy of the context, so call
  `ctx.clone()` first.

---

## The dead-letter handler

When a job exhausts its retries — or returns `Fatal` immediately — it's handed
to the **dead-letter** callback instead of vanishing. Register one (before
`start`) to log, alert, or persist the failure:

```rust
queue
    .on_dead_letter(|dl| async move {
        // dl: JobDeadLetter { name, payload, attempts, error, tenant }
        tracing::error!(job = dl.name, attempts = dl.attempts, error = %dl.error,
                        "job dead-lettered");
    })
    .await;
```

A `Fatal` error skips retries and lands here on the first attempt:

```rust
async fn run(&self) -> Result<(), JobError> {
    Err(JobError::Fatal("unprocessable payload".into()))   // → dead-letter now
}
```

The test confirms the callback fires exactly once for a `Fatal` job, with the
job's `name` and `error` intact.

On the database queue a dead job first moves to `rustango_jobs_failed` (name,
payload, attempts, error, context, queue name, unique key and limit), then the callback
runs. A panicking or missing callback loses nothing. The callback runs at most
once: a crash between the move and the callback skips it, so treat the table,
not the callback, as the record. Dead jobs stay until you say otherwise, because
you can still retry them. Let the queue delete old ones, or do it yourself:

```rust
// The queue does it, about once an hour.
let queue = DatabaseJobQueue::with_workers(pool.clone(), 4)
    .purge_failed_after(Duration::from_secs(90 * 86_400));

// Or by hand.
DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await?;
```

`migrate` creates both tables, as `ensure_table` does. A queue refuses to
dispatch or run jobs (`JobError::TableMissing`) until both tables exist, so a
hand-written migration needs this too (Postgres types; MySQL uses `JSON` / `DATETIME(6)` /
`VARCHAR(255)`, SQLite `TEXT`):

```sql
CREATE TABLE rustango_jobs_failed (
    id         BIGSERIAL   PRIMARY KEY,
    job_id     BIGINT      NOT NULL,
    name       TEXT        NOT NULL,
    payload    JSONB       NOT NULL,
    attempts   INTEGER     NOT NULL,
    error      TEXT        NOT NULL,
    context    JSONB,
    queue_name TEXT,
    unique_key TEXT,
    limit_key  TEXT,
    limit_max  INTEGER,
    created_at TIMESTAMPTZ,
    failed_at  TIMESTAMPTZ NOT NULL,
    max_attempts INTEGER,
    budget     INTEGER
);
CREATE INDEX rustango_jobs_failed_at_idx ON rustango_jobs_failed (failed_at);
CREATE INDEX rustango_jobs_failed_job_idx ON rustango_jobs_failed (job_id);
```

`max_attempts` is the run limit the job died with. `budget` is how many runs a
retry gives; while it is empty, `max_attempts` counts. A retry sets it, and so
does a dead job that could not be moved here at once.
`rustango_jobs` has a `budget INTEGER` column too.

**Missing indexes.** `migrate` and `ensure_table` add them to tables you already
have. On PostgreSQL a table with rows gets them with `CREATE INDEX CONCURRENTLY`:
slower, but jobs keep running meanwhile. It waits for older open transactions to
end. Two servers that start together take turns. An index that a crash left half
built is dropped and built again. Inside an `atomic` block, and on MySQL and
SQLite, the build is a normal one.

---

## Run history: when did it run, and how long?

A finished job leaves the queue without a trace, like a guest who cleans up and
goes home. That keeps the table small. But then nobody can say whether last
night's report ran at all.

The **run history** is the guest book. The queue writes one row for every run
that ended: when it was due, when it started and finished, how long it took, and
how it went. A **run** is one try of a job. A job that needed three tries has
three runs.

It is off by default. Turn it on where you build the queue:

```rust
use rustango::jobs::{DatabaseJobQueue, RunHistory};

let queue = DatabaseJobQueue::with_workers(pool.clone(), 4)
    .run_history(RunHistory::new());
```

That is all. `migrate` already made the table, `rustango_job_runs`, in the same
database as the jobs. Under tenancy, call the same method on `TenantJobs`: each
tenant's runs stay in its own database.

Each run has one **result**:

| Result | What it means |
|---|---|
| `ok` | It went well. |
| `retry` | It failed and will run again. |
| `failed` | It failed for good. The job is on the Dead tab. |
| `lost` | The worker went away in the middle: a crash, or a stop that did not wait. The job runs again if it has tries left. |

You see the runs on the [Jobs page](#the-jobs-page-in-the-admin), under
**History**, and on the page of each job.

### Your jobs come first

The history never changes what happens to a job. If a row cannot be written, the
job still finishes, retries or fails as it would without a history. The log gets
one warning per database, not one per job.

What if something locks the history table, such as a long `ALTER TABLE`? A job
waits for it one second at most, and then ends without a history row. After that
the history of this database rests for a minute: jobs do not wait at all, and
their runs are not recorded.

### How long are runs kept?

Good runs stay 7 days. All other runs stay 90 days, because you look for them
later. The running queue deletes old rows about once an hour, in small steps, so
jobs are not held up. You choose the ages:

```rust
use rustango::jobs::{HistoryMode, RunHistory};

let history = RunHistory::new()
    .keep_ok(Duration::from_secs(86_400))              // good runs: one day
    .keep_failures(Duration::from_secs(30 * 86_400))   // all others: 30 days
    .mode(HistoryMode::FailuresOnly);                  // write only runs that did not go well
```

**How big does it get?** Count about 230 MB for a million runs. A queue with
100,000 jobs a day keeps 700,000 good runs in 7 days: about 160 MB. For a busy
queue of tiny jobs use `HistoryMode::FailuresOnly`, or say it on the noisy job
type alone:

```rust
impl Job for Heartbeat {
    const NAME: &'static str = "heartbeat";
    const HISTORY: HistoryMode = HistoryMode::FailuresOnly;   // or HistoryMode::Never
    // ...
}
```

When the queue and the job type disagree, the stricter one wins.

Good to know:

- **To switch it off, use `run_history(RunHistory::off())`** for a while. It
  writes nothing new and still deletes old rows. Without any `run_history` call
  nobody deletes them.
- Each queue deletes the rows of its own [name](#the-persistent-queue-production) only.
  So two queues can keep their runs for different times.
- The settings belong to the process that runs the workers. Give all processes
  the same ones.
- Under tenancy a suspended tenant is not visited. Call
  `DatabaseJobQueue::purge_runs(&pool, &RunHistory::new())` on its pool if its
  old runs must go too.

### Read it from your code

```rust
use rustango::jobs::{DatabaseJobQueue, RunFilter, RunOutcome};

// What failed since yesterday? Newest first, 50 at a time.
let yesterday = chrono::Utc::now() - chrono::Duration::days(1);
let failed = RunFilter::new().outcome(RunOutcome::Failed).since(yesterday);
let page = DatabaseJobQueue::runs(&pool, &failed).await?;
for run in &page.runs {
    println!("{} failed after {:?}: {:?}", run.name, run.duration, run.error);
}
// The next page, if there is one.
if let Some(next) = page.next {
    let older = DatabaseJobQueue::runs(&pool, &failed.before(next)).await?;
    println!("and {} more", older.runs.len());
}

// How is each job type doing?
for t in DatabaseJobQueue::run_summary(&pool, yesterday).await? {
    println!("{}: {} good, {} not, average {:?}", t.name, t.ok, t.failed, t.average);
}
```

- `RunFilter` also has `job_type`, `job`, `until` and `limit` (500 at most).
- A `JobRun` has `due_at`, `started_at`, `finished_at` and `duration`, and
  `waited()`: how long it stood in the queue.
- `last_runs(&pool, &ids)` gives the newest run of each job you name.
- `run_summary` reads every run of the period, so a month costs more than a day.

### Errors can hold personal data

The history never stores the payload. It does store the error text, cut at 4 KB,
and an error can quote anything: "no mailbox for ann@example.com".

- A [sealed job](#sealed-payloads-keep-a-jobs-data-secret) keeps its secrets: the
  history, `last_error` and the dead row show only the length and a hash of its
  error. If the texts are harmless, set `const HISTORY_ERRORS: bool = true` on the job.
- Somebody asks you to delete their data? `DatabaseJobQueue::forget_runs(&pool, &job_id)`
  blanks the errors of that job. **Delete** on the Jobs page does the same.
  **Cancel** does not: a try that failed before you cancelled is still true, so
  its error stays. Call `forget_runs` if it must go.
- When a tenant is purged, its history goes with its database. Your backups still
  have it, as they have everything else.

### What it cannot know

- During a deploy, workers of the version before 0.98 do not write the history.
  Their runs, and some `lost` rows, are missing. While both versions work on one
  database, a `lost` row can also show a wrong start and a wrong execution time.
- The wait compares two clocks: the one of the server that queued the job and the
  one of the database. If they disagree, a wait can be a little wrong. It is never
  below zero.
- The in-memory queue has no history. The tasks of
  `rustango::scheduler::Scheduler` have none either: they are not jobs. Use
  [schedules](schedules.md), or let the task dispatch a job.

---

## The Jobs page in the admin

The admin has a page for background jobs. It needs the features `admin` and
`jobs-postgres`; there is nothing else to turn on. Open `/admin/__jobs` (your
admin prefix, then `/__jobs`), or click **Jobs** in the sidebar. A **job** is one
piece of work for a worker, such as "send this email". The page shows the jobs of
the database this admin uses: the app database, or the tenant's own database in a
tenant admin.

The page has a tab for each **state** (where a job stands now), and one for what is over:

| Tab | What it means |
|---|---|
| Dead | It failed for good. It does not run again on its own. |
| Waiting | The job waits for a worker. A job that failed and will try again waits here too, with its last error. |
| Running | A worker has it now. The badge "out of attempts" means it has no tries left. |
| History | Runs that ended. It stays empty until you [turn the run history on](#run-history-when-did-it-run-and-how-long). |

[![The Jobs page on the Dead tab: three failed jobs with their type, queue, attempts, time and error](img/jobs-page.png)](img/jobs-page.png)

The page opens on Dead, because that is why people come here. Click a job id
to see its details: type, queue, attempts, times, the worker that holds it, and
the full error.

A running job shows **Last seen**. That is the last time its worker said "I am
still on it", every 10 seconds by default. It is not the time the job started. With
the run history on, **Started** stands beside it.

The **History** tab shows each run: its type, result, start, end, execution time
(how long the job worked), wait (how long it stood in the queue), attempt and the
beginning of the error. Below the list you find one line per job type: how many
runs went well, the average time and the longest time, over the latest 10,000
runs. Above the list stands how long the oldest waiting job has been due. Look
there first when the history is quiet: workers that are switched off write no
runs, so silence alone is not good news.

A finished job opens from its history. You see its runs, not its payload: that
went away with the job. There are no buttons, because there is nothing left to
retry.

[![One dead job: Retry and Delete buttons, the error, the payload, and when it was queued and failed](img/jobs-page-detail.png)](img/jobs-page-detail.png)

You can filter by job type and queue. A filter must match exactly. On a big
table a filter looks at 2,000 rows of the tab at a time. The page tells you
when there may be more, and "next" goes on. A list shows 50 rows per page. The
History tab can also filter by result.

### What you can do

| Button | When | What happens |
|---|---|---|
| Retry | A dead job | It waits again, **under the same job id**, and is due now. It gets its tries again: a job with `MAX_ATTEMPTS = 5` gets 5 more runs, on every retry. |
| Cancel | A waiting job | It is removed and will not run. A job that already started cannot be cancelled. |
| Delete | A dead job, or a live one with no tries left that no worker runs now | The row is removed for good. Its runs stay in the history, but their error texts are blanked. |

Retry keeps the attempt count. So inside the job, `ctx.attempt()` keeps rising:
a job that died after 1 run sees `2` on its first retry. A run that a worker
lost may still be busy somewhere, and a retry does not stop it. **Make handlers
idempotent**: running one twice must be safe. If your job writes to another
system, send `ctx.idempotency_key(..)` with it: the key stays the same after a
retry, because the job id does.

A retried job also keeps its queue, unique key and [limit](#limits-over-all-processes).
An example: a job with a limit of 1 waits after the retry until the running job
with the same key ends.

A live job can be deleted when its tries are used up and no worker holds it. A
worker that is gone counts as holding it for 5 minutes.

A worker in the same process starts a retried job at once. A worker in another
process finds it at its next check (for a tenant worker that is up to
`idle_poll_max`, 5 minutes by default).

Some retries are refused, and the page says why:

- Another job that waits or runs holds the same unique key. The page opens that job.
- The dead row is very old and has no enqueue time. Dispatch a new job instead.
- The jobs table lacks a column the job needs. Run `migrate`, then retry.
- The job id is in use again, or (PostgreSQL) is higher than any id the jobs
  table gave out, for example after a restore. Dispatch a new job instead.

### Who may do what

Four permissions (codenames) guard the page. A superuser holds all of them.

| Codename | Lets you |
|---|---|
| `rustango_jobs.view` | See the page, the history, the errors and the sizes |
| `rustango_jobs.view_payload` | See a job's input (its payload) |
| `rustango_jobs.manage` | Retry and cancel |
| `rustango_jobs.delete` | Delete |

```rust
// This user can look and retry, but not delete.
let admin = rustango::admin::Builder::new(pool)
    .with_user_perms(["rustango_jobs.view".to_owned(), "rustango_jobs.manage".to_owned()])
    .build();
```

Admin staff logins can hold `view` and `manage` only. A read-only admin
(`.read_only(["rustango_jobs"])` or `.read_only_all()`) shows the page but
no buttons. The admin's table list (`show_only`) does not hide this page:
the codenames do. `migrate` adds the four codenames to every tenant. Without the
right codename the page answers 403 and the sidebar has no link.

Your own admin page can link to a job. `job_url` gives `None` when the user may
not see jobs, so no dead link shows up:

```rust
// `ctx` is the page's `AdminViewCtx`; `job_id` came from `enqueue`.
if let Some(url) = ctx.job_url(job_id.as_str()) {
    // show a link to `url`
}
```

If your page shows why a job failed, ask `ctx.may_view_jobs()` first. It is the
same right, as a yes or no.

The path `__jobs` belongs to this page. A model whose table is named `__jobs`
stops the admin build with a clear error. Rename that table.

### What the page never shows

- A **sealed** payload (a job with `PayloadCodec::Sealed`) is never opened.
  The page shows only "sealed", its key id and its size.
- A plain payload needs `view_payload`. Without it you see only its size.
- Of the job's context, only "queued by" is shown.

Every action writes one entry to the audit log ("Activity"). The entry keeps
the job type, queue, attempts and sizes, plus the error's length and a hash.
It never keeps the error text or the payload: an error can quote personal data,
and the audit log lives longer.

### Jobs that must stay

A job type can ask not to be cancelled or deleted from the page. Retry still
works. The schedules crate does this for its clock job:

```rust
rustango::inventory::submit! { rustango::jobs::ProtectedJob::new("app:clock") }
```

The page lists only the database queue (`DatabaseJobQueue`, `TenantJobs`).
The in-memory queue lives in one process, so no page can show it.

---

## The persistent queue (production)

`InMemoryJobQueue` is single-process and forgets on restart. For real
deployments — multiple workers, multiple replicas, jobs that must survive a
crash — use **`DatabaseJobQueue`** (the same type as `PgJobQueue`). Jobs live in
a `rustango_jobs` table; workers claim a row inside a transaction
(`FOR UPDATE SKIP LOCKED` on PostgreSQL and MySQL, a single
`UPDATE … RETURNING` on SQLite), so it's safe across processes. It's **tri-dialect**
(PostgreSQL, MySQL, SQLite). The `Job` definitions from Step 1 are unchanged.

```rust
use rustango::jobs::DatabaseJobQueue;   // = rustango::jobs::pg::PgJobQueue
use rustango::jobs::{JobQueue, JobRegistry, JobSink};
use std::sync::Arc;
use std::time::Duration;

// 1. `manage migrate` creates the job tables (each tenant's under tenancy).
//    For a pool migrate does not reach, or a worker that may start first:
DatabaseJobQueue::ensure_table(&pool).await?;

// 2. Build the queue over your pool + N workers, and start it.
let queue = Arc::new(
    DatabaseJobQueue::with_workers(pool.clone(), 4)
        .poll_interval(Duration::from_millis(50)),
);
queue.register::<WelcomeEmail>().await;
queue.start().await;

// 3. Dispatch exactly as before — now it's durable.
queue.dispatch(&WelcomeEmail { to: "ada@example.com".into() }).await?;
```

### Sealed payloads: keep a job's data secret

**Payloads are plain JSON unless the job is sealed.** `rustango_jobs` and
`rustango_jobs_failed` keep a plain job's payload as you passed it. For a job
that carries a secret, such as a reset link, seal it:

```rust,ignore
use rustango::jobs::{Job, JobError, PayloadCodec};

impl Job for SendReset {
    const NAME: &'static str = "send_reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> { /* ... */ Ok(()) }
}
```

A sealed payload is stored as `{"$rustango_sealed":1,"kid":"…","ct":"…"}`,
encrypted under `RUSTANGO_SECRET_KEY` and bound to the job's `NAME`, its queue
name and, on tenant workers, the tenant's org id. `kid` is a one-way id of the
key, never the key. The framework's email job is sealed.

- Dispatch fails when the key is not set, or is shorter than 32 bytes on prod.
  On prod, starting a queue with a sealed job and such a key fails
  (`PgJobQueue::start` panics, `TenantJobs::start` returns an error); off prod
  it logs an error. `check --deploy` reports it.
- A row moved to another job kind, queue or tenant, or edited, fails with
  `Fatal("sealed payload failed authentication")` and is dead-lettered.
- A row under a key the worker does not have (another pod mid-rotation) is
  retried, not run, so a worker with that key can take it.
- The row id is not bound, so someone who can write to the table can copy a
  sealed row and have it run again. Sealing hides the payload; it does not
  stop replays.
- `PgJobQueue` rows are not bound to a tenant. For one queue per tenant use
  `TenantJobs`.
- A plain row for a sealed job (queued by an older release) is never run: it
  is retried, so a worker of that release can still take it, and after
  `MAX_ATTEMPTS` it is dead-lettered.
- `last_error` and the dead row's `error` hold only the length and a hash of
  your handler's error, unless `HISTORY_ERRORS` is `true`: the text can quote
  the payload. The framework's own fixed texts, such as a missing key, stay. The log line of a dead job with no callback follows the same rule. `on_dead_letter` gets the full text and `{"$rustango_sealed":1}`.
  Dead rows stay sealed.
- The job name and unique key stay plain. The in-memory queue keeps payloads in
  memory and does not seal them.
- Sealing needs the `email` feature; a sealed job in a build without it does
  not compile.
- It works the same on PostgreSQL, MySQL and SQLite.

After a key rotation, set the old key as `RUSTANGO_SECRET_KEY_PREVIOUS` so
workers still open older rows, then run `manage reseal-jobs --apply` (tenancy:
`reseal-jobs` or `reseal-tenant-secrets` covers the registry and every
tenant, switched-off ones too). Under tenancy run
`reseal-tenant-secrets --apply` before you unset the old key: tenant URLs and
other secrets need it as well. `check --deploy` warns while rows still need the
old key.

**Dispatch inside a transaction.** Inside an `atomic` block on the queue's own
pool, `dispatch` joins the block: the job is rolled back with it, and no worker
wakes before the commit. Don't hold the block's `TxGuard` across the call.

**A job this process does not know.** During a deploy an old worker can meet a job
that only the new release has. It puts the job back at once, and the job loses no
attempt. The worker then leaves that job type alone, so a worker with the handler
can take it. The log names each such type once. Register the handler later and
this worker takes the type again.

**Recovering crashed workers.** If a worker dies mid-job, its row stays locked
until a sweep frees it. A started queue sweeps its own pool at `start` and then
every `min(threshold, 60s)`, unlocking rows locked longer than 5 minutes; the
threshold is raised to at least three heartbeats. Change it with
`.reclaim_stuck_after(Duration::from_secs(600))`, or turn it off with
`.no_reclaim()` and sweep yourself:

```rust
// e.g. from a scheduled task every few minutes:
let reclaimed = DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(300)).await?;
```

A worker holds a job until it has written how the job ended. If that write waits
for a locked table, the job stays held and does not run twice. The worker waits
like this for 30 minutes at most. After that it logs an error and takes new jobs,
and the next sweep gives the old job to a worker again.

**A database that goes silent.** Sometimes a database host disappears and the
connections stay open, so no answer and no error ever comes. A worker that asks for
a job waits for the pool's `acquire_timeout` plus 5 seconds, logs an error and tries
again on another connection. If the lost request had taken a job, the worker gives
it back first, with its attempt. What it cannot give back, the next sweep frees.
You do not have to restart the process.

Jobs run at least once: a reclaimed job runs again, so key the job's own
writes on `(ctx.id(), ctx.attempt())`. A queue sweeps only its own rows (its
`queue_name`, or unnamed rows for an unnamed queue), so differently named queues
sharing a table do not free each other's jobs. One exception: a job with a
[limit](#limits-over-all-processes) whose lock is older than the threshold, and at
least 5 minutes, is freed in every queue, so a dead worker of a queue you renamed
does not hold the limit for good. Unnamed queues share the unnamed
rows, so unnamed queues in several processes need the same `heartbeat_interval`.
`reclaim_stuck_jobs` sweeps every queue's rows.

A running job refreshes its lock every `heartbeat_interval` (10 s by default), so
keep the threshold well above it. Lock times come from the database's clock, so
hosts with skewed clocks agree on them. `reclaim_stuck_jobs` does not know
the heartbeat, so it does not raise its threshold; `Duration::ZERO` frees every lock.

**A reclaimed live job can run on two workers at once.** If a heartbeat stalls
(pool exhaustion, a long SQLite write lock), a sweep frees a job that is still
running, and another worker starts it. The first run's writes to the row are
dropped, but its outside effects are not. Pass `ctx.idempotency_key(..)` to
outside systems, and use `(ctx.id(), ctx.attempt())` as a fencing token: the
attempt grows on every pickup. Each pickup spends an attempt, so a job that
crashes its worker is dead-lettered once `MAX_ATTEMPTS` runs are used. A job that
panics is a `Retryable` failure; the worker keeps running.

Both the dispatch-and-run flow and `reclaim_stuck_jobs` are dogfooded
against SQLite in `jobs_sqlite_live.rs`.

### Where does my job stand?

`enqueue` gives you the job's id. Store it as text, and later ask the database
queue about it. This is how a page can say "your export is still running":

```rust
use rustango::jobs::{DatabaseJobQueue, Dispatch, JobId, JobState};

let queued = queue.enqueue(&BuildExport { user_id: user.id }, Dispatch::now()).await?;
export.job_id = queued.id().as_str().to_owned();   // save it with your row

// Later, in another request:
let id = JobId::from(export.job_id.clone());
let states = DatabaseJobQueue::states(&pool, &[id.clone()]).await?;
let text = match states.get(&id) {
    Some(JobState::Waiting { attempts: 0, .. }) => "In the queue.".to_owned(),
    Some(JobState::Waiting { attempts, .. }) => format!("Failed {attempts} times, will try again."),
    Some(JobState::Running) => "Running.".to_owned(),
    Some(JobState::Failed { .. }) => "It failed and will not run again.".to_owned(),
    Some(JobState::Finished { finished_at, .. }) => format!("Done at {finished_at}."),
    _ => "Finished or cancelled.".to_owned(),
};
```

- **No entry means the row is gone:** the job finished, was cancelled, or was
  never in this database. The queue does not keep finished jobs.
- **`Finished`** needs the [run history](#run-history-when-did-it-run-and-how-long).
  It means: the job is gone, and its last run went well. A cancelled job never
  says it. After the history deleted the run (7 days by default) there is no
  entry again, so save a result you need for longer. Does your code read "no
  entry" as "done"? Then let it accept `Finished` too.
- A tenant with its own schema that has no job tables yet gives
  `JobError::TableMissing`. Run `migrate` for that tenant.
- `Waiting` also carries `last_error`, and `Failed` carries `error`. An error can
  quote your data: show it to staff, not to the user.
- Ask for many ids in one call. It reads them in batches, not one by one.
- Pass the pool of the database the job is in. For a tenant's job that is the
  tenant's pool.
- It reads the job tables, so an `InMemoryJobQueue` has nothing to show here.

---

## Who started this job?

A background task has no request around it. Without help, an audit row written by a job would say `system`, and "who deleted this customer?" would have no answer. So the queues carry a small snapshot of the request along with the job: who triggered it (the audit source), the time zone override and the tenant's schema names. `InMemoryJobQueue` takes it at `dispatch`, the `Scheduler` at `every()`, and the Postgres queue stores it in the `context` column of `rustango_jobs`. With [telemetry](telemetry.md) the queues also store there which request sent the job.

A transaction, a CSRF token or a log label is never copied: those belong to one request. For your own `tokio::spawn`, carry the snapshot by hand:

```rust
use rustango::core::task_context::TaskContext;

let ctx = TaskContext::capture(); // still on the request here
tokio::spawn(ctx.install(async move {
    // audit rows written here name the person who started the request
}));
```

---

## Jobs under multi-tenancy

Each tenant's jobs live in its own `rustango_jobs` (its database, or its
Postgres schema) and run on its own pool. **`TenantJobs`** runs the workers for
every active tenant under one budget per process. A tenant created or
reactivated later gets workers without a restart, and a deactivated tenant's
jobs wait until it is active again.

```rust
use rustango::jobs::{JobRegistry as _, TenantJobs};
use std::num::NonZeroUsize;

let jobs = TenantJobs::new()
    .workers(NonZeroUsize::new(8).unwrap())   // jobs at once in this process
    .per_tenant(NonZeroUsize::MIN);           // jobs at once per tenant, per process
jobs.register::<WelcomeEmail>().await;
rustango::email::jobs::register_email_job(&jobs, cfg).await;   // framework jobs too

rustango::manage::Cli::new()
    .tenancy()
    .tenant_jobs(jobs)
    // .api(..) and the rest of your chain
    .run()
    .await?;
```

`tenant_jobs` starts the workers once the fleet is migrated, and stops them
after the server drains, before `on_shutdown`. `server::Builder::tenant_jobs`
does the same without `Cli`. A worker-only binary starts them itself:

```rust
let running = jobs.start(pools.clone()).await?;   // pools: Arc<TenantPools<_>>
// ... until SIGTERM:
running.shutdown().await;   // one grace period for every tenant
```

**Dispatch.** A handler takes `Extension<TenantJobs>` and dispatches on its
tenant:

```rust
use axum::{http::StatusCode, Extension, Json};
use rustango::jobs::{JobSink as _, TenantJobs};
use rustango::tenancy::extractors::TenantScope;

async fn signup(
    t: TenantScope,
    Extension(jobs): Extension<TenantJobs>,
    Json(form): Json<Signup>,
) -> Result<StatusCode, AppError> {
    jobs.on(&t).dispatch(&WelcomeEmail { to: form.email }).await?;
    Ok(StatusCode::ACCEPTED)
}
```

`on` takes a `Tenant`, a `TenantScope` or a running job's `JobTenant`. The
tenant is the one the resolver or the worker bound, never a field you can edit.
Inside an `atomic` block on the tenant's pool the job joins the block, and the
worker wakes after the commit. Code that holds an `Org`, such as a scheduled
task, uses `jobs.for_org(&org, &pools).await?`, which refuses an `Org` that was
not read from the registry.

**Inside a job.** `ctx.tenant()` names the tenant and its pool, and `ctx.enqueue`
queues a follow-up for the same tenant:

```rust
use rustango::core::Column as _;
use rustango::jobs::{Dispatch, JobCtx, JobError, JobRegistry as _};
use rustango::sql::FetcherPool as _;

jobs.register_with(|job: CloseInvoice, ctx: JobCtx| async move {
    let t = ctx.tenant().ok_or_else(|| JobError::Fatal("not a tenant job".into()))?;
    let lines = InvoiceLine::objects()
        .where_(InvoiceLine::invoice_id.eq(job.invoice_id))
        .fetch(t.pool())
        .await
        .map_err(|e| JobError::Retryable(e.to_string()))?;
    let receipt = SendReceipt { lines: lines.len() };
    ctx.enqueue(&receipt, Dispatch::now()).await?;
    Ok(())
})
.await;
```

Writes through `t.pool()` record the tenant's audit source and use its
schema-alias names, as in `with_tenant`. `JobDeadLetter::tenant` names a dead
job's tenant. Both carry the registry id with the slug, so a purged tenant and
a new one with the same slug are told apart.

### A first job for every tenant

`on_tenant_ready` runs your function (a *hook*) once the job tables of a tenant
are ready. That is the moment to queue a tenant's first job. A tenant you create
later gets it too, without a restart:

```rust
use rustango::jobs::{Dispatch, UniqueKey};

jobs.on_tenant_ready(|ready| async move {
    // The key keeps it at one waiting job, however often the hook runs.
    let once = Dispatch::now().unique(UniqueKey::new("nightly-report")?);
    ready.enqueue(&NightlyReport, once).await?;
    Ok(())
});
```

Think of it as the welcome desk of a hotel: every new guest passes it, also the
one who arrives at midnight. The rules:

- Set it before `start`. Several hooks run in the order you added them.
- It can run more than once for a tenant: in every process, after a restart, and
  when a tenant comes back or moves to another database. Make the second run
  harmless, as the unique key does above.
- If it returns an error, panics or takes longer than 10 seconds, the log says so
  and it runs again: after 1 second, then 2, 4, and so on up to 5 minutes. The
  tenant's jobs still run between the tries, and other tenants never wait.
- It gets the tenant's pool, `ready.pool()`, never the registry's. Keep it short
  and queue a job for long work.

### How workers find tenants

- An idle tenant is probed with one plain read, on its cached pool or on a
  small pool of its own (2 connections at most, closed after the probe). A
  tenant with work moves to its cached pool. A probe never evicts a request
  pool and never creates a SQLite file.
- The wait between probes of an idle tenant doubles from 1 s up to
  `idle_poll_max` (default 5 minutes), with ±10 % jitter (a small random shift,
  so tenants are not all read at the same moment). A delayed job has no jitter: its
  tenant is probed at the job's own time.
- A dispatch through `on` or `for_org` in this process wakes its tenant at
  once. A busy tenant runs a slice (8 jobs or 250 ms), then goes to the back of
  the line.
- The org list is read again when this process writes `rustango_orgs`, when
  the registry fingerprint moves (every `RUSTANGO_HOST_GEN_CHECK_SECS`, 5 s by
  default), and at least every 10 s (30 s with the poll off), so an edited
  `database_url` or schema reaches the workers too. These reads run beside the
  jobs: while the registry does not answer, the known tenants' jobs run on.

| Job dispatched by | Picked up after |
|---|---|
| this process (`on`, `for_org`) | at once |
| this process, while another queue or limit key of the tenant is full | 250 ms |
| another process, tenant busy | the current slice |
| another process, tenant idle | up to `idle_poll_max` |
| anyone, with `dispatch_at(when)` | `when` |

`idle_poll_max` is the trade-off: a shorter wait finds other processes' jobs
sooner, at one read per idle tenant per wait. With 1,000 tenants and the
default, that is about 3 reads a second in total.

### Removed and broken tenants

- A tenant that is deactivated, deleted, or parked by a failed migration
  stops: its running jobs get the stop signal and `shutdown_grace`, then are
  aborted and handed back on the pool they ran on. Its queued jobs wait and
  run when it is active again.
- A tenant without job tables is checked again with backoff (5 s to 5 minutes).
  A schema tenant never uses `public`'s job tables.
- A tenant whose login may not use its job tables, or whose schema role lacks
  its rights, is logged with the fix, `ensure-tenant-roles --tenant <slug>`.
  Workers never set up a role themselves.
- A tenant that fails to connect backs off from 1 s to 5 minutes. Each step
  takes 5 s at most. A tenant that is slow or failing is checked on slots of
  its own, so a hung database server never holds up the tenants on the others.
- To remove a tenant: deactivate it, wait 10 s (30 s with the fingerprint poll
  off) plus `shutdown_grace`, then purge its storage. Workers never create a
  tenant's storage again.

### Sizing

- `workers` (default 8) caps the jobs running at once in this process, over
  all tenants. `per_tenant` (default 1) caps one tenant per process, so with P
  processes a tenant runs up to P × `per_tenant` jobs.
- A tenant that runs jobs holds its cached pool: keep
  `max_cached_database_pools` (or `max_cached_scoped_pools`) at least `workers`
  plus the tenants your requests use at once.
- A probe of an uncached tenant resolves its URL, so cache a secrets resolver
  that calls a vault.
- Rows locked longer than `reclaim_stuck_after` (default 5 minutes, at least
  the pool acquire timeout plus three heartbeats) are unlocked when their tenant
  is probed. Workers write nothing to the registry.
- Probes run on 4 slots of their own, apart from `workers`, so a tenant that
  does not answer never holds a job's slot.
- A shutdown takes at most `shutdown_grace`, plus two seconds to hand the
  aborted jobs back and write their `lost` rows. A healthy database needs a few
  milliseconds for that.

### Named queues

Every tenant has one queue with no name. You can add more, for example a
`bulk` queue for big imports, so slow work never blocks quick emails. Think of
the lanes at a supermarket: a full cart in one lane does not stop the
"10 items or less" lane.

```rust
use std::num::NonZeroUsize;
use rustango::jobs::{JobSink as _, QueueLimits, QueueName, TenantJobs};

let bulk = QueueName::new("bulk")?;
let jobs = TenantJobs::new()
    .workers(NonZeroUsize::new(8).unwrap())
    .queue(
        QueueLimits::new(bulk.clone())
            .per_tenant(NonZeroUsize::new(2).unwrap()) // jobs per tenant, per process
            .workers(NonZeroUsize::new(4).unwrap()),   // at most 4 of the 8 workers
    );

// In a handler:
jobs.on(&t).queue(bulk).dispatch(&ImportFile { id }).await?;
```

- A queue name is 1 to 64 characters: `a-z`, `0-9`, `_`, `-`, `.` and `:`.
- `per_tenant` (default 1) caps one tenant's jobs of that queue in one process.
  `workers` caps the whole queue over all tenants; by default it may use every
  worker.
- When one queue is full, the tenant's turn takes a job from its other queues.
  It never waits for a place while it holds a worker.
- A follow-up job (`ctx.enqueue`) goes to the queue of the job that queued it.
- The unnamed queue never runs a named queue's jobs. You can dispatch to a
  queue this process does not run: another process runs it. The log warns once.

### Limits over all processes

With several pods, `per_tenant` counts per pod. Two limits count over every
pod, because they count the running rows in the tenant's own `rustango_jobs`.
No Redis and no extra database are needed.

```rust
use std::num::NonZeroU32;
use rustango::jobs::{Dispatch, JobLimit, JobSink as _, TenantJobs};

// At most 3 jobs of one tenant run at once, over all pods and queues.
let jobs = TenantJobs::new().per_tenant_cluster(NonZeroU32::new(3).unwrap());

// At most 2 jobs with this key run at once, for example per mail server.
let limit = JobLimit::new("smtp:mail.example.com", NonZeroU32::new(2).unwrap())?;
jobs.on(&t).enqueue(&SendMail { to }, Dispatch::now().limit(limit)).await?;
```

- A key covers every job type and queue of one tenant. Each waiting job is
  checked against its own maximum.
- A job with a limit is claimed through a one-row table, `rustango_job_gate`
  (a *gate*: only one worker passes at a time). `migrate` creates it, and the
  `limit_key` and `limit_max` columns, in every tenant. Without them a limited
  dispatch is refused with the fix, and workers never run a limited job
  without its limit.
- When the gate is busy, the worker gives its slot back and tries again in
  50 ms, or up to 500 ms while the gate stays busy. When a limit is full, the tenant waits 250 ms, then up to 5 s.
  A job that ends in this process wakes it sooner.
- A limited job with room takes its turn by `run_at`, so a long line of free
  jobs never pushes it to the back.
- With `reclaim_stuck_after`, a seat a dead process left locked is freed in
  every queue, also in queues this process does not run. There it waits at
  least 5 minutes, since those workers may beat slower. Give every worker on
  one database the same heartbeat and `reclaim_stuck_after`.
- Cost: a job without a limit pays nothing extra. A limited job takes about 4
  database round trips to claim on PostgreSQL instead of 1.
- `DatabaseJobQueue` and `InMemoryJobQueue` honour `Dispatch::limit` too.
- A dead limited job keeps its key in `rustango_jobs_failed`. A retry from the
  admin's Jobs page puts the limit back, so the job waits for a free seat again.

The limit holds once every worker on the table runs 0.98 with the same
settings. Update all workers before you use limits. One gap: when a reclaim
frees a job whose worker is in fact still alive (see `reclaim_stuck_after`),
that job may run beside a new one for a moment.

### Without the supervisor

A `DatabaseJobQueue` on one tenant's pool (`pools.scoped_pool(&org)`) still
works, for that tenant only. It keeps that pool, so an edited `database_url` or
`TenantPools::invalidate` never reaches it, and new tenants get no workers.
Prefer `TenantJobs`.

**What not to do.** One queue on the registry pool with an `org_id` field in
the payload puts every tenant's jobs in one shared table, and leaves each
`run()` to remember to re-scope. One forgotten re-scope is a cross-tenant
write.

**Ambient context: audit source, timezone and schema-alias names only.** `InMemoryJobQueue`
captures them at `dispatch` and the scheduler at `every()`, and each reinstalls
them around the run. `PgJobQueue` stores them in `rustango_jobs.context`,
which `ensure_table` adds to an older table; a table without the column
runs jobs as `AuditSource::System`. The alias names are the tenant's per-tenant database names under [`[tenancy.schema_aliases]`](schema-aliases.md), so a job's queries use them. A queue stores the names of the tenant whose table the job goes to, and a tenant worker's own names win over stored ones. No queue carries a session.

A source set by the tenant admin names a user of that tenant, so it is
recorded only on writes through the pool `tenancy::with_tenant` (or
`for_each_tenant`, or a tenant job's `t.pool()`) hands over for that tenant.
Other writes, including ones through another pool inside it, record `system`:

```rust
rustango::tenancy::with_tenant(&pools, &org, |pool| async move {
    note.insert(&pool).await
})
.await??;
```

`with_tenant` hands over the tenant's cached pool, or a small pool of its own
that is closed when the closure returns.

---

## Scheduled sweeps under multi-tenancy

The same "a worker is not a request" problem hits *time-based* work, and the
framework's own sweep helpers are where it bites: `MediaManager::purge_orphans`,
`orm::audit::cleanup_older_than` and `orm::prunable::prune_all` each take **one
pool**, and every table they touch is per-tenant. One pool means one tenant —
and a registry pool in schema mode means only `public`, while every tenant's
rows accumulate and the sweep still reports success.

Fan out with **`for_each_tenant`**, which resolves each active tenant's own
pool and keeps going when one tenant fails:

```rust
use rustango::tenancy::for_each_tenant;

let opts = &opts;
let sweep = for_each_tenant(&pools, move |_org, pool| async move {
    rustango::orm::prunable::prune_all(&pool, opts).await
})
.await?;

tracing::info!(ok = sweep.succeeded(), failed = sweep.failed(), "nightly prune");
for (slug, err) in sweep.errors() {
    tracing::warn!(%slug, %err, "tenant prune failed");
}
```

A broken tenant — rotated credential, unreachable database — is recorded in the
report rather than aborting the run, so it cannot starve the tenants after it.
Each tenant gets its cached pool, or a small pool of its own closed after its
step, so a sweep never evicts a request pool. Inactive orgs are skipped.
`purge_orphans` is the one sweep that reaches outside the database (it deletes
storage objects), so it has a `purge_orphans_dry_run` that runs the same query
and deletes nothing — worth a look before you wire the real thing.

`TenantJobs` unlocks stuck rows itself but does not purge
`rustango_jobs_failed`. Purge on a schedule, and reclaim with your own
threshold if you run no tenant workers:

```rust
use rustango::jobs::DatabaseJobQueue;
use std::time::Duration;

let sweep = for_each_tenant(&pools, |_org, pool| async move {
    DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(600)).await?;
    DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await
})
.await?;
```

If you guard the sweep so only one replica runs it, **scope the lock per
tenant**:

```rust
use rustango::cache::CacheScope;

let tenant = TenantSlug::of(&org).expect("a registry org");
let lock = CacheScope::for_tenant(cache.clone(), &tenant).locks();
// Tick every minute; this runs once per UTC day across replicas.
lock.once_per_period("nightly_prune", day, || prune(&org)).await;
```

Unscoped, every tenant contends for one `lock:nightly_prune`: the first tenant
wins and the rest are skipped for the whole TTL, silently — a refused acquire is
the expected outcome, so nothing is logged. This is a known gap.

---

## Scheduler shutdown

`Handle::shutdown().await` stops the task loops and waits for running jobs, up
to `Scheduler::shutdown_grace` (default 10 s). Jobs still running after that are
cancelled. It also releases their `once_per_period` locks, so await it before
`main` returns. A hard kill (SIGKILL, OOM) frees nothing: the window stays until
its TTL ends.

```rust
let handle = Scheduler::new()
    .shutdown_grace(Duration::from_secs(30))
    // .every(..) tasks
    .start();
// on SIGTERM:
handle.shutdown().await;
```

---

## Reference

**Backends**

| Backend | Use for | Survives restart? |
|---|---|---|
| `InMemoryJobQueue` | single process, dev, tests | no |
| `DatabaseJobQueue` (`PgJobQueue`) | production; multi-worker / multi-replica | yes (`rustango_jobs` table) |

**`JobError`**

| Variant | Effect |
|---|---|
| `Retryable(String)` | re-queue with exponential backoff, up to `MAX_ATTEMPTS` |
| `Fatal(String)` | skip retries → dead-letter immediately |
| `Queue(String)` | internal queue error (serialization/registration) |
| `Invalid { what, reason }` | a queue name or a limit you gave is not allowed; nothing was queued |
| `TableMissing { table }` | a job table is missing; run `ensure_table` |
| `Store(ExecError)` | the queue's own read or write failed. A job that returns it because the database was busy or away is tried again, as with `Retryable`; any other cause goes to dead-letter |

**Queue traits:** `JobRegistry` has `register::<T>()` and
`register_with::<T, _, _>(handler)`. `JobSink` has `dispatch(&payload)`,
`dispatch_at(&payload, when)`, `enqueue(&payload, Dispatch)` and `cancel(&id)`.
`JobQueue` adds `start()`, `shutdown()` and `pending_count()` (jobs waiting to
be picked up). Import the trait whose method you call. `TenantJobs` is a
`JobRegistry`, and `TenantJobs::on` returns a `JobSink`. `Job::run_with` gets a
`JobCtx` (`id`, `attempt`, `stopping`, `enqueue`, `pool`, and `tenant` on tenant
workers). `TenantJobs` also has `on_tenant_ready`. Both queues have `on_dead_letter` and
`shutdown_grace`. The `DatabaseJobQueue` adds `ensure_table`,
`with_workers`, `new`, `poll_interval`, `heartbeat_interval`,
`queue_name`, `reclaim_stuck_after`, `no_reclaim`, `reclaim_stuck_jobs`,
`purge_failed_jobs`, `purge_failed_after`, `run_history`, `runs`, `last_runs`,
`run_summary`, `purge_runs` and `forget_runs`.
`jobs::inmemory_from_settings(&settings.jobs)` builds an `InMemoryJobQueue` with
`[jobs] concurrency` workers (default 4; `0` counts as 1).

**`Job` constants**

| Constant | Default | What it does |
|---|---|---|
| `NAME` | required | Routes a row to its handler. Unique per queue. |
| `MAX_ATTEMPTS` | `5` | One run plus four retries, then dead-letter. |
| `HISTORY` | `HistoryMode::All` | Which runs the [run history](#run-history-when-did-it-run-and-how-long) keeps: `All`, `FailuresOnly` or `Never`. |
| `HISTORY_ERRORS` | `false` | `true` keeps a sealed job's error text in the history, `last_error` and the dead row. |
| `PAYLOAD` | `PayloadCodec::Plain` | `PayloadCodec::Sealed` encrypts the payload ([sealed payloads](#sealed-payloads-keep-a-jobs-data-secret)). |

**`Cli` hooks**

| Method | Feature | What it does |
|---|---|---|
| `Cli::jobs(\|init\| ..)` | `jobs` | Builds the app's queue once boot has migrated the database. Handlers get `Extension<Arc<Q>>`. |
| `Cli::scheduler(\|init\| ..)` | `jobs` + `scheduler` | Registers a `Scheduler`; started after the queue, stopped before it. |
| `Cli::mailer(m)` | `email` | The process's one mailer; else `[mail] backend` builds it. Handlers get `Extension<BoxedMailer>`. |
| `Cli::tenant_jobs(jobs)` | `tenancy` + `jobs-postgres` | Workers for every active tenant ([below](#jobs-under-multi-tenancy)). |

`JobsInit` gives the builder `pool()`, `mailer()` (`email`), `settings()`
(`config`) and `tier()`, an `env::Tier` read from `RUSTANGO_ENV` (`dev` when
unset, `production` read as `prod`). The builder returns a
`JobsInitError`: `Table(ExecError)` when the jobs table fails, or
`JobsInitError::other(e)` for anything else; either stops the boot.

| Error | When |
|---|---|
| `JobsUnderTenancy` | `Cli::jobs` with `Cli::tenancy()`. |
| `SchedulerUnderTenancy` | `Cli::scheduler` with `Cli::tenancy()`. |
| `WorkersError::NothingToRun` | `run-workers` with no queue and no scheduler registered. |
| `WorkersError::NeedsEngineV2` | `run-workers` on an engine v1 project without `[migrate] boot = "off"`. |

A mailer whose `Mailer::is_process_local()` is `true` (`ConsoleMailer`,
`InMemoryMailer`) keeps mail in the process. On the prod tier `Cli` refuses
it; elsewhere it logs a warning. A mailer you write returns `false` by
default.

---

## See also

- [Telemetry](telemetry.md#jobs-cache-files-mail-and-sign-ins) — a trace of each run, with a link to the request that queued it.
- [Scheduler](manage.md) — for *time-based* recurring work at a fixed interval
  (`Scheduler::every` + a `Duration`; there are no cron expressions), as opposed to
  on-demand jobs.
- [Schedules](schedules.md) — an add-on crate: jobs at set times (cron and time zones too),
  one start per period on many servers, changed in the admin.
- [Email](email.md) — the canonical "do it in a job" workload.
- [Caching](caching.md) — the other way to keep request handlers fast.
- [Signals](orm.md) — fire-and-forget hooks that often *dispatch* a job.
- [Tenancy commands](manage.md#tenancy-commands) — provisioning the tenants a
  `TenantJobs` runs workers for.
