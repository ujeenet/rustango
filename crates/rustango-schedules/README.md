# rustango-schedules

Start [rustango](https://github.com/ujeenet/rustango) jobs at set times: every 15 minutes, every night at 3, every Monday.
The times live in your database, so people can see and change them in the admin without a new release.

Your code says **what** may run. The stored rows say **when**. However many servers you have, each run starts once.

- Intervals and cron expressions, with time zones and correct behaviour when the clocks change
- Admin pages: what runs when, what failed and why, run now, switch off, edit, history
- A separate permission for each action, and one audit row for each change
- One database, or one set of schedules for every tenant
- PostgreSQL, MySQL and SQLite

## Start

```toml
[dependencies]
rustango-schedules = { version = "0.2", features = ["sqlite", "admin-staff"] }
```

Choose your database: `postgres`, `mysql` or `sqlite`. Other features: `admin` (the pages), `admin-staff` (the pages, with
logins for staff) and `tenancy`.

List the jobs a schedule may start, and declare the first schedules:

```rust
fn schedules() -> Schedules {
    Schedules::new()
        // What may run: the admin offers these two jobs and no others.
        .task::<SendDigest>()
        .task::<CleanUp>()
        // When it runs, until someone changes it in the admin.
        .seed(
            "morning-digest",
            Schedule::cron("0 7 * * 1-5").zone("Europe/Berlin"),
            &SendDigest {
                to: "team@example.com".into(),
                top: 10,
            },
        )
        .seed(
            "clean-up",
            Schedule::every(Duration::from_secs(15 * 60)),
            &CleanUp {
                older_than_days: 30,
            },
        )
}
```

Install them on the job queue that `Cli::jobs` builds:

```rust
async fn queue(init: JobsInit) -> Result<DatabaseJobQueue, JobsInitError> {
    // Keeps when each job ran, so the schedule's page can show it.
    let queue = DatabaseJobQueue::new(init.pool().clone()).run_history(RunHistory::new());
    queue.register::<SendDigest>().await;
    queue.register::<CleanUp>().await;
    schedules()
        .install(&queue)
        .await
        .map_err(JobsInitError::other)?;
    Ok(queue)
}
```

Create the tables. The crate brings its own migrations, for migrations engine v2:

```bash
cargo run -- schedules sync     # writes them to sched/migrations; commit them
cargo run -- dbmigrate apply
```

On MariaDB, run `makemigrations` and `migrate` instead: engine v2 does not run there. The
[guide](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md#6-create-the-tables) also shows how to move
to MySQL or PostgreSQL later.

## More

- [The guide](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md): time zones, missed runs, rights, tenants
  and every error, also in German, Spanish and French
- [The example app](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules/examples/app): runs with one
  SQLite file
- [Changelog](https://github.com/ujeenet/rustango/blob/main/crates/rustango-schedules/CHANGELOG.md)

## License

MIT or Apache-2.0, as you prefer.
