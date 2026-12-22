# Background jobs

A job is work that runs after the request has answered: send a mail, build an export, call a slow API. Cargo features: `jobs` for the in-memory queue, `jobs-postgres` for the queue in your database (all three databases, despite the name); other names: queue, worker, async task, delayed job, named queues, rate-limited jobs, run history, job duration.

## When to use

- Use it for work that is slow, may fail, or must be tried again.
- Don't use `tokio::spawn` for it: a restart loses that work, and nothing repeats it.
- For work at a fixed time see [schedules](schedules.md).

## Cargo feature

`jobs`, `jobs-postgres` (both in `batteries`).

## Example

```rust
use std::sync::Arc;

use rustango::jobs::{DatabaseJobQueue, Dispatch, Job, JobError, UniqueKey};
use rustango::jobs::{JobQueue as _, JobRegistry as _, JobSink as _};
use rustango::sql::Pool;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Welcome { pub to: String }

impl Job for Welcome {
    const NAME: &'static str = "welcome"; // never change it: queued rows use it
    const MAX_ATTEMPTS: u32 = 3;

    async fn run(&self) -> Result<(), JobError> {
        // JobError::Retryable = try again, JobError::Fatal = give up.
        Ok(println!("mail to {}", self.to))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    DatabaseJobQueue::ensure_table(&pool).await?; // an app migrates instead
    let queue = Arc::new(DatabaseJobQueue::with_workers(pool, 4));
    queue.register::<Welcome>().await; // before start
    queue.start().await;

    let job = Welcome { to: "ada@example.com".into() };
    queue.dispatch(&job).await?; // now
    let later = chrono::Utc::now() + chrono::Duration::days(1); // at most one per key
    let once = Dispatch::at(later).unique(UniqueKey::new("welcome:7")?);
    let queued = queue.enqueue(&job, once).await?;
    assert!(queue.cancel(queued.id()).await?);

    queue.shutdown().await;
    Ok(())
}
```

In an app: `Cli::new().jobs(|init| async move { .. })` builds the queue, and handlers take `Extension<Arc<DatabaseJobQueue>>`.

## Options

- `const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;` encrypts the payload. It needs `RUSTANGO_SECRET_KEY`.
- `Dispatch::now().limit(JobLimit::new("smtp", n)?)`: at most `n` with this key at once, over all servers.
- `.run_history(RunHistory::new())` on the queue keeps one row per run: started, finished, how long, result. Off by default. Read it with `DatabaseJobQueue::runs(&pool, &RunFilter::new())`, `run_summary` or the Jobs page.
- `DatabaseJobQueue::states(&pool, &ids)`: waiting, running, failed, or finished (needs the run history). `register_with(..)`: a handler that holds a mailer or a pool.
- Many tenants: `TenantJobs::new().workers(n)`, `Cli::tenant_jobs(jobs)`, then `jobs.on(&t).dispatch(..)`; named queues with `.queue(QueueLimits::new(..))`.

## Errors

- `JobError::TableMissing`: migrate, or call `ensure_table`. A job that used all its tries is in `rustango_jobs_failed`: retry it on the admin's Jobs page (`/__jobs`, permissions `rustango_jobs.view` and `.manage`).

## Traps

- A job can run twice. Make it safe to repeat; use `ctx.idempotency_key(..)` for payments. `InMemoryJobQueue` loses its jobs at a restart.
- Inside `atomic` the job waits for the commit, and a rollback removes it.
- Under tenancy use `TenantJobs`. One shared queue with an `org_id` in the payload mixes tenants.

## Full guide

[Jobs](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md)
