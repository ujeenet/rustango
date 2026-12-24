# Schedules and cron

This runs work again and again: every few minutes in the process, or at cron times that staff can change in the admin. Cargo feature: `scheduler` for the timer; the extra crate `rustango-schedules` adds cron, admin pages and "run now"; other names: cron job, periodic task, recurring job, timer.

## When to use

- `scheduler`: a small sweep every N minutes, fixed in code.
- `rustango-schedules`: real cron times and time zones, several servers, or people who change the plan.
- For one delayed run use `dispatch_at`, see [jobs](jobs.md).

## Cargo feature

`scheduler` (in `batteries`). The crate:

```toml
rustango-schedules = { version = "0.2", features = ["postgres", "admin"] }
```

## Example

```rust
use std::time::Duration;

use rustango::scheduler::Scheduler;

#[tokio::main]
async fn main() {
    let scheduler = Scheduler::new();
    scheduler.every("clean-up", Duration::from_secs(300), || async {
        println!("clean up"); // log your errors here: nothing is returned
    });
    let running = scheduler.start();
    // In an app `Cli::scheduler(..)` starts and stops it for you.
    running.shutdown().await;
}
```

With the crate you list what may run, declare the times, and install them on the job queue:

```text
Schedules::new()
    .task::<SendDigest>()
    .seed("morning-digest", Schedule::cron("0 7 * * 1-5").zone("Europe/Berlin"), &payload)
    .install(&queue).await?;
```

## Options

- Crate: `Schedule::every(Duration)` (60 seconds or more), `Schedule::cron("m h day month weekday")`, `.zone(..)` (default UTC), `.catch_up(true)`, `.spread(..)`; `install_tenant(&jobs)` for every tenant.
- A schedule's admin page lists its last runs. The start, end and time need `.run_history(RunHistory::new())` on the queue. `.keep_runs(..)`: how long the list goes back (default 90 days).

## Errors

- `NoDatabase`: the crate needs `DatabaseJobQueue`. `UnknownTask`: add `.task::<Job>()`. `Refused`: also call `queue.register::<Job>()`.

## Traps

- A wrapped queue, such as `traced_queue(..)`: call `.install(queue.inner())`. Then the admin and the queue need one database address.
- `Scheduler` runs in **every** server process. With several servers take a lock first, see [locks](locks.md), or use the crate: it starts each run once.
- A cron line with a day of the month and a weekday runs when either fits.
- The crate's admin pages show the schedules but start nothing. Workers must run: `runserver` or `run-workers`.

## Full guide

[Schedules](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md) · [Sweeps under tenancy](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md#scheduled-sweeps-under-multi-tenancy)
