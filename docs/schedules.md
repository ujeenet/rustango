# Schedules

Some work has to happen at set times: a report every morning, a clean-up every 15 minutes, an invoice on the first day
of the month. A **schedule** is a row in your database that says "start this job at these times". The add-on crate
`rustango-schedules` reads those rows and starts the jobs. It also gives you admin pages to look at them and change them.

Think of an alarm clock. The **job** is what you do when it rings. The **worker** is the person who gets up. The
**schedule** is the time on the dial. This crate is the clock. (There is no snooze button. We checked.)

> **New to a term here?** *cron expression*, *time zone*, *payload*, *job queue*, *worker* — see the
> [glossary](glossary.md).

> **Source:** the crate [`rustango-schedules`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules)
> (`Schedules`, `Schedule`, `Draft`, `Error`).
>
> **Runnable version:** the code below comes from the
> [example app](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules/examples/app). It needs no
> database server: it makes one SQLite file.

## Table of contents

- [Four words first](#four-words-first)
- [When to use it, and when not](#when-to-use-it-and-when-not)
- [Set it up](#set-it-up)
- [Try the example app](#try-the-example-app)
- [Choose a time](#choose-a-time)
- [Time zones and clock changes](#time-zones-and-clock-changes)
- [Who owns what: the code and the admin](#who-owns-what-the-code-and-the-admin)
- [The admin pages](#the-admin-pages)
- [When did it run?](#when-did-it-run)
- [Run now](#run-now)
- [Missed runs](#missed-runs)
- [Rights](#rights)
- [The audit log](#the-audit-log)
- [Web servers and workers](#web-servers-and-workers)
- [Several tenants](#several-tenants)
- [Change schedules from your own code](#change-schedules-from-your-own-code)
- [Options](#options)
- [Errors and what to do](#errors-and-what-to-do)

---

## Four words first

- **Task** — a job that a schedule may start. It is a normal rustango [job](jobs.md). Your code lists the tasks, so
  nobody can start anything else from the admin.
- **Payload** — the input of the job, written as JSON. For example `{"to": "team@example.com", "top": 10}`.
- **Cron expression** — five small fields that describe a repeating time. `0 7 * * 1-5` means "07:00, Monday to
  Friday". You do not have to learn it: the admin has simple choices too.
- **Time zone** — the name of a place whose clock you mean, such as `Europe/Berlin`. "07:00" means nothing until you say
  where.

---

## When to use it, and when not

**Use it when**

- a job must run again and again: every 15 minutes, every night, every Monday;
- you run several servers, and each run must start only once;
- people should see, pause or change the times without a new release.

**Use something else when**

| You want | Use |
|---|---|
| To run a job once, now or later | `dispatch` or `dispatch_at` on the [job queue](jobs.md#delayed-cancellable-and-unique-jobs) |
| To run something more often than once a minute | A loop of your own: the shortest schedule is 60 seconds |
| A start on the exact second | Nothing here. A job starts when a worker is free, so a little after its time |
| A chore inside every server, such as emptying a cache in memory | `Cli::scheduler`, see [jobs](jobs.md#running-the-workers-cli--production) |

Schedules need the job queue that lives in the database (`DatabaseJobQueue`). The in-memory queue does not work.

---

## Set it up

### 1. Add the crate

```toml
[dependencies]
rustango-schedules = { version = "0.2", features = ["sqlite", "admin-staff"] }
```

Pick the database your app uses, and the pages you want:

| Feature | What it adds |
|---|---|
| `postgres`, `mysql`, `sqlite` | The database. Choose the same one as your app |
| `admin` | The pages in the admin |
| `admin-staff` | The pages, plus logins for staff who are not superusers |
| `tenancy` | Schedules for every tenant |

No feature is on by default.

### 2. Write the jobs

A job is a struct with the input, and a `run` function with the work:

```rust
#[derive(Serialize, Deserialize)]
struct SendDigest {
    to: String,
    top: u32,
}

impl Job for SendDigest {
    const NAME: &'static str = "send_digest";

    async fn run(&self) -> Result<(), JobError> {
        println!("digest: the top {} posts go to {}", self.top, self.to);
        Ok(())
    }
}
```

### 3. Say what may run, and when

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

`task` puts a job on the list of allowed jobs. `seed` declares one schedule: a **key** (its fixed name), a time, and the
payload. You need no seeds: you can list tasks only and make every schedule in the admin.

### 4. Install them on the queue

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

Register each job on the queue **and** list it with `task`. The queue knows how to run it; the list says that a schedule
may start it.

Do you put the queue into a type of your own? Give `install` the queue inside, for example `.install(queue.inner())`.
[Telemetry](telemetry.md) needs no such type. With a wrapped queue, "Run now" waits for the worker's next look at the table (one second, if you
did not change it), and a job that no worker knows is stored and waits. Without a wrapper it starts at once, and an unknown job is
refused.

### 5. Give the function to your app

```rust
Cli::new()
    .migrations_dir(MIGRATIONS)
    .jobs(queue)
    .nest_with("/admin", admin)
    .run()
    .await
```

A normal project leaves out `migrations_dir`: the default folder is `migrations`. `admin` builds the
[admin](admin.md#mount-it) as always. The schedule pages appear in it by themselves.

### 6. Create the tables

```bash
cargo run -- schedules sync     # writes the crate's migrations to sched/migrations
cargo run -- dbmigrate apply    # creates the tables
```

Commit the new files. Run `schedules sync` again each time you update the crate. If your migrations are not in
`migrations`, name the folder: `schedules sync path/to/migrations`.

These files are for [migrations engine v2](migrations-v2.md). On an engine v1 project the command tells you to
run `dbmigrate adopt` first.

**On MariaDB**, use engine v1. Engine v2 does not run there, but engine v1 makes the same tables from the crate's
models:

```bash
cargo run -- makemigrations     # writes the migration; commit it
cargo run -- migrate            # creates the tables
```

Run both again each time you update the crate. If you run `schedules sync` by mistake, nothing breaks: it sees the
MariaDB server, writes no migration, and tells you to run these two commands. The one small file it leaves,
`sched/migrations/library.marker`, is harmless.

**Moving from MariaDB to MySQL or PostgreSQL later?** Your schedules can come along:

```bash
# 1. Still on MariaDB, with the app stopped: save the schedules and their runs to a file.
cargo run -- dumpdata --model sched.ScheduleRow --model sched.ScheduleRun --output schedules.json

# 2. Point DB_* (or DATABASE_URL) at the new, empty database. Make the tables, load the rows.
cargo run -- migrate
cargo run -- loaddata schedules.json

# 3. Switch the project to engine v2.
cargo run -- schedules sync     # leaves a note: these tables belong to the crate
cargo run -- dbmigrate adopt    # turns your engine v1 files into engine v2 files
cargo run -- schedules sync     # now writes the crate's migrations
cargo run -- dbmigrate apply    # checks the tables it finds; does not make them again
```

This moves the schedules only; plan how to move the rest of your app's data too. Commit the files after step 3.
Read [switching from engine v1](migrations-v2-switch.md) first: `adopt` is one way.

---

## Try the example app

Get the rustango source, then:

```bash
cd crates/rustango-schedules
cargo run --example app --features sqlite,admin-staff -- dbmigrate apply
cargo run --example app --features sqlite,admin-staff -- create-admin root --superuser
cargo run --example app --features sqlite,admin-staff -- runserver
```

Open <http://localhost:8080/admin>, sign in as `root` and click **Schedules**. Press **Run now** on `clean-up` and look
at the terminal: the job prints one line.
`create-admin` asks for the password in a terminal. In a script, set `RUSTANGO_PASSWORD` instead.

For PostgreSQL or MySQL, change the feature and say where the database is:

```bash
export DB_HOST=localhost DB_USER=user DB_PASSWORD=password DB_NAME=demo
cargo run --example app --features postgres,admin-staff -- dbmigrate apply
```

---

## Choose a time

There are two kinds of time.

**An interval** repeats after a fixed length: `Schedule::every(Duration::from_secs(15 * 60))`. It follows a fixed grid, not
the moment you started the app. Every 15 minutes means :00, :15, :30 and :45. The grid starts at 1970-01-01 00:00 UTC, so
"every 24 hours" means midnight UTC. An interval is 60 seconds to 366 days long.

**A cron expression** names the times: `Schedule::cron("0 7 * * 1-5")`. Read its five fields from left to right:

```text
┌───────── minute        0-59
│ ┌─────── hour          0-23
│ │ ┌───── day of month  1-31
│ │ │ ┌─── month         1-12
│ │ │ │ ┌─ day of week   0-6, 0 is Sunday (7 is Sunday too)
0 7 * * 1-5
```

`*` means "every". `1-5` is a range, `1,15` is a list, and `*/10` means "every tenth".

| Expression | When |
|---|---|
| `0 3 * * *` | Every day at 03:00 |
| `*/10 * * * *` | Every 10 minutes |
| `0 7 * * 1-5` | Monday to Friday at 07:00 |
| `30 9 1 * *` | The first day of each month at 09:30 |
| `0 0 1 1 *` | 1 January at midnight |
| `0 3 31 * *` | The 31st at 03:00. Months without a 31st are skipped |

**A trap:** if you set both a day of the month and a day of the week, the schedule runs when **either** fits.
`0 3 1 * 1` runs on the 1st and on every Monday.

**In the admin** you pick one of five choices and fill in the rest. The page writes the expression for you:

| Choice | You fill in |
|---|---|
| Every so often | A number, and minutes, hours or days |
| Every day | Time, time zone |
| Every week | Day, time, time zone |
| Every month | Day 1 to 31, time, time zone |
| Cron expression | The five fields, time zone |

The **Preview** button shows the next five runs before you save. Use it. It is cheaper than waiting until 3 a.m.

---

## Time zones and clock changes

A cron expression is read in UTC unless you name a zone: `.zone("Europe/Berlin")`. Use names like `Europe/Berlin` or
`America/New_York`. The admin shows each time in the schedule's zone, with UTC next to it. An interval has no zone,
because 15 minutes are 15 minutes everywhere.

Many places move their clocks twice a year. On one night an hour is missing. On another night an hour happens twice.
This is what your schedule does, with Berlin in 2026 as the example:

| Schedule | The missing hour (29 March, 02:00 to 03:00) | The double hour (25 October, 02:00 to 03:00) |
|---|---|---|
| Names its hours: `30 2 * * *` | Runs at 03:00, the next minute that exists | Runs once, the first time |
| `*` as the hour: `*/30 * * * *` | Follows real time: every 30 minutes, no gap | Follows real time: every 30 minutes |
| An interval | Follows real time | Follows real time |

So a nightly job runs once each night, also on these two nights.

---

## Who owns what: the code and the admin

| | Code | Admin |
|---|---|---|
| Which jobs may run | yes | no, it picks from the list |
| What a job does | yes | no |
| Time, zone, name, payload of a seed | the first version | yes |
| On or off | no, a seed starts switched on | yes |
| Schedules that are not in the code | with `Schedules::create` | yes |
| The key | yes, for a seed | only when you create it, then it is fixed |

A seed follows the code: change it, deploy, and its row changes too. That stops when someone edits the schedule in the
admin. From then on the admin wins, and the page shows **Differs from code**. **Reset to code** brings the code's
version back. Switching a schedule on or off is not an edit, so the next deploy leaves the switch alone.

**To rename a key**, keep the old one next to it. Without this you get a second schedule:

```rust
let renamed = Schedules::new()
    .task::<SendDigest>()
    .seed("weekly-digest", Schedule::cron("0 7 * * 1"), &digest)
    .renamed_from("digest");
```

**To remove a seed**, delete it from the code, deploy, then delete the schedule in the admin. Removing the code alone does
not stop it: the row stays and still runs. While the code declares a schedule the admin refuses to delete it, because the
next start would only bring it back.

---

## The admin pages

[![The list of schedules: name, state, how often it runs, the next run and the last run](img/schedules-list.png)](img/schedules-list.png)

The list shows every schedule with one state:

| State | What it means | What to do |
|---|---|---|
| **On** | It runs as planned | Nothing |
| **Off** | Someone switched it off | Switch it on when you need it |
| **Late** | Its time passed more than 5 minutes ago and nothing started it | Check that the workers run |
| **Failed** | Its last job failed for good, or its payload or time cannot be read | Open it and read the error |
| **Task missing** | The code does not list its job | List the job with `task`, or delete the schedule |

Open a schedule to see why it has this state, its last 20 runs, its next five runs, its last job, its payload and its history.
The last job is a link to the admin's [Jobs page](jobs.md#the-jobs-page-in-the-admin) for a user who holds `rustango_jobs.view`.

[![One schedule: its state, the next five runs, the job with its payload, and the history](img/schedules-detail.png)](img/schedules-detail.png)

---

## When did it run?

The page of a schedule has a table **Last runs**. Every due time gets one line, and so does every **Run now**:

| Column | What it says |
|---|---|
| **Due** | When it should start. "by hand" means someone pressed **Run now** |
| **Result** | How it went |
| **Started**, **Finished** | When a worker really began and ended the job |
| **Execution time** | How long the job worked |
| **Error** | Why it failed, if you may see errors |

A run that never became a job is there too: "Skipped: too late", "Task missing", "Payload not read". So a gap in the
night does not vanish when the morning run goes well.

**The start, the end and the time need the job history.** It is one line on your queue, and the example app has it:
`.run_history(RunHistory::new())`. Without it the table says "Not recorded" and how to turn it on. Read more in
[Run history](jobs.md#run-history-when-did-it-run-and-how-long).

If the job tried more than once, the line shows the last try. A job that your job starts itself is not in this table: it is
a new job, and you find it on the Jobs page.

**The line lives longer than the times.** The job history forgets a good run after 7 days (`keep_ok`), and with
`HistoryMode::FailuresOnly` it never writes one. The line then says "Not recorded". That is no bad news. A job that
tried more than once can say "Ended, result not recorded": an old failed try is still there, the good one is not.
While a job runs, the times are empty: they come when it ends.

The lines stay 90 days. The clock deletes older ones. You can choose another age:

```rust
let schedules = schedules().keep_runs(Duration::from_secs(30 * 86_400));
```

---

## Run now

**Run now** starts the job once, right away. It also works while the schedule is off. The next planned run stays where it
is.

A double click starts one job. The page remembers how many jobs it has seen, so a second click is refused with "This
schedule started since you looked".

The new job waits in the queue like every other job. If no worker runs, it waits.

---

## Missed runs

Your servers were down for a while. What happens to the runs in between?

- **Late by less than one period:** the job still starts, as soon as a worker is back. A daily 03:00 job starts at 03:40
  if the server was away for 40 minutes.
- **Late by more than one period** (the run after the missed one has passed too): all missed runs are skipped, also the
  newest, even when it is only seconds late. A job every minute, with the servers away for 4 minutes, starts nothing
  until the next full minute. After three days off, yesterday's report helps nobody. The next run happens at its normal
  time.
- **With `catch_up(true)`:** it starts **once** as soon as it can, then continues as normal. It never starts one job for
  each missed run. In the admin this is **Run once when late**.

**Two more things to know:**

- A schedule does not wait for its last job to end. If a job takes 20 minutes and starts every 15, two run at the same
  time.
- Each period *starts* one job. The queue can run that job again after an error or a crash, as it does for every
  [job](jobs.md#retries-and-backoff). Write jobs so that a second run does no harm.

---

## Rights

A superuser may do everything. Other people need these permissions, which you give through a role. The name before the dot
is the table:

| Permission | What it allows |
|---|---|
| `sched_schedule.view` | See the list and each schedule, with the times and results of its runs. Needed for every page |
| `sched_schedule.view_payload` | See the payload |
| `rustango_jobs.view` | See the error text of a job that failed, and open the job |
| `rustango_jobs.view` **and** `view_payload` | See why nothing started: this text can quote the payload |
| `sched_schedule.change` | Change name and time, switch on and off |
| `sched_schedule.edit_task` | Change the job and its payload |
| `sched_schedule.run` | Run now |
| `sched_schedule.delete` | Delete a schedule the code does not declare |
| `sched_schedule.add` **and** `edit_task` | Add a schedule |
| `change` **and** `edit_task` | Reset to code |

`edit_task` is separate on purpose. Someone who may move a report from 7:00 to 8:00 should not also decide who gets it.

With the `admin-staff` feature you can make a role like this:

```bash
cargo run -- create-admin-role operators --perm auth.access_admin \
  --perm sched_schedule.view --perm sched_schedule.run
cargo run -- create-admin alice --role operators
```

A user without `view` does not see the pages at all. In a [read-only admin](admin.md#staff-access) nobody can change or
run anything here.

**The payload is stored as plain text.** Do not put a password or a key in it. A
[sealed job](jobs.md#the-persistent-queue-production) (one with an encrypted payload) cannot be a task: your app does not
compile.

---

## The audit log

Each action writes one row to the [audit log](admin.md#audit-trail), in the same transaction as the change. So there is
no change without a row, and no row without a change.

| Action | Row |
|---|---|
| Add, delete | `create`, `delete`, with the values |
| Edit, switch on or off | `update`, with what changed |
| Reset to code | an action named `reset_to_code` |
| Run now | an action named `run_now`, with the id of the job |

The payload is hidden in the log. Seeds write no row, because no person did it. The schedule's page shows its last 10 rows
to people who may read the audit log.

Rows that the *jobs* write have a source too: `schedule:morning-digest` when the clock started the job, and the person when
someone pressed **Run now**.

---

## Web servers and workers

There is no extra process to run. `runserver` starts the workers, and one of them carries the clock: a small waiting job
that starts what is due and then queues the next clock. The database makes sure that only one clock is live, so ten servers
still start each run once. The Jobs page shows this clock job too, but refuses to cancel or delete it.

You can also move the work to its own process:

```bash
cargo run -- run-workers    # jobs and schedules, no web pages
```

See [`run-workers`](jobs.md#run-workers-the-same-binary-no-http). Update all servers soon after each other. If an older
server does not know a new job yet, its turn is missed and the page shows **Task missing** until the next run.

**If a server dies while it starts the due jobs** (a kill, a power cut, the database connection lost), the clock stops
until the queue frees its job. That takes the queue's `reclaim_stuck_after`: 5 minutes by default, plus up to one minute
until the next sweep. In our tests (PostgreSQL and MySQL, a `kill -9` in that moment) schedules started again after 5 to 6 minutes.
The runs in the gap are **skipped**, see [Missed runs](#missed-runs): a schedule that runs every
minute loses 5 or 6 runs, a nightly one loses nothing unless the gap crosses its time. A server that dies at any other
time costs nothing: the clock is only a waiting row then, and another server carries it.

To make the gap shorter, set the queue's `reclaim_stuck_after` where you build it. It is at least three heartbeats (30
seconds):

```rust
let queue =
    DatabaseJobQueue::new(init.pool().clone()).reclaim_stuck_after(Duration::from_secs(60));
```

With 30 seconds the clock came back 38 seconds after the kill, and the run that was due then still started. The setting
is for the whole queue: it also frees every other job that a dead worker left locked, so keep it well above the
heartbeat. See [Recovering crashed workers](jobs.md#the-persistent-queue-production).

---

## Several tenants

With [tenancy](tenancy.md), each tenant has its own schedules, its own clock and its own pages in its own admin. Nothing is
shared, and nothing is written to the registry. Use `install_tenant` and turn on the `tenancy` feature:

```rust
let jobs = TenantJobs::new();
jobs.register::<SendDigest>().await;
jobs.register::<CleanUp>().await;
schedules().install_tenant(&jobs).await?;

Cli::new().tenancy().tenant_jobs(jobs).run().await
```

Every tenant gets the seeds, also a tenant you create next month. Rights come from the
[tenant's own roles](auth-backends.md#permissions-require_perm).

**A thousand tenants at 03:00** means a thousand jobs at 03:00. Spread them out:

```rust
let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
```

Each tenant now has its own fixed moment between 03:00 and 04:00. It is the same moment every night.

A quiet tenant is looked at less often. A change made on another server can take up to 5 minutes to count. See
[how workers find tenants](jobs.md#how-workers-find-tenants).

---

## Change schedules from your own code

The admin pages use functions that you can call too. `Home` says which database you mean. Inside a handler, take the queue
from `Extension<Arc<DatabaseJobQueue>>`:

```rust
async fn pause_all(queue: Arc<DatabaseJobQueue>) -> Result<(), rustango_schedules::Error> {
    let home = Home::from(queue);
    let rows = ScheduleRow::objects().fetch(home.pool()).await?;
    for row in rows {
        let id = *row.id.get().expect("a stored row has an id");
        schedules()
            .set_enabled(&home, id, false, Utc::now())
            .await?;
    }
    Ok(())
}
```

There are `create`, `update`, `set_enabled`, `reset`, `delete` and `run_now`. Each writes its audit row. They do not ask
for permissions: your handler must do that. Do not write to the table yourself, because the clock would not notice.

---

## Options

**On a schedule:**

| Call | Default | What it does |
|---|---|---|
| `Schedule::every(duration)` | | An interval, 60 seconds to 366 days, whole seconds |
| `Schedule::cron(text)` | | A five-field cron expression |
| `.zone(name)` | `UTC` | The time zone of a cron expression |
| `.catch_up(true)` | `false` | Start once when more than one period late |
| `.spread(duration)` | none | Tenants start at their own moment within this time, at most 366 days. No effect without tenants |

**On `Schedules`:**

| Call | What it does |
|---|---|
| `.task::<T>()` | A schedule may start job `T` |
| `.seed(key, schedule, &payload)` | Declare a schedule |
| `.renamed_from(old_key)` | The last seed had this key before |
| `.keep_runs(duration)` | How long the lines under **Last runs** stay. Default: 90 days |
| `.install(&queue)` | Use them on the app's one database |
| `.install_tenant(&jobs)` | Use them for every tenant. Call it before the workers start |

A key has 1 to 100 characters: `a-z`, `0-9`, `.`, `_` and `-`.

---

## Errors and what to do

**When the app starts, or from your own code** (`rustango_schedules::Error`):

| Error | Why | What to do |
|---|---|---|
| `NoDatabase` | The queue is the in-memory one | Use `DatabaseJobQueue` |
| `Schedule(…)` | The time is wrong | See the next table |
| `UnknownTask` | The job is not on the list | Add `.task::<YourJob>()` |
| `Payload` | The JSON does not fit the job's struct | Fix the field the message names |
| `Key` | The key has other characters, or is too long | Use `a-z`, `0-9`, `.`, `_`, `-`, at most 100 |
| `Taken` | Another schedule has this key | Choose another key |
| `NotFound` | The schedule was deleted | Go back to the list |
| `Seeded` | The code declares it, so it cannot be deleted | Switch it off, or remove the seed first |
| `NotSeeded` | "Reset to code", but the code has no such seed | Edit the schedule by hand |
| `AlreadyStarted` | Another start came first: a double click, or the clock | Look at the page again, then decide |
| `Refused` | The queue does not know the job | Add `queue.register::<YourJob>()` |
| `Setup` | A mistake in the declarations, such as two seeds with one key; or the schedules are not installed in this database | Read the message: it names the seed or the missing step |
| `Store` | The database said no. Often the tables are missing | Run `schedules sync`, then `dbmigrate apply` |

**A wrong time** (`ScheduleError`):

| Error | Why | What to do |
|---|---|---|
| `Interval` | Shorter than 60 seconds or longer than 366 days | Choose a length in between |
| `Fraction` | Part of a second, such as 90.5 seconds | Use whole seconds |
| `Spread` | Longer than 366 days, or part of a second | Use a shorter, whole number |
| `Cron` | The expression cannot be read | Check that it has five fields; the message names the problem |
| `Zone` | No such time zone | Use a name like `Europe/Berlin` |
| `Never` | The date does not exist, such as `0 0 30 2 *` (30 February) | Choose a real date |

**On the pages:**

| You see | Why | What to do |
|---|---|---|
| "You need the permission …" (403) | Your role does not have it | Ask an admin for the named permission |
| "This server runs no schedules for this database" (503) | The app never called `install`, or `install_tenant` with tenants. Or your queue is wrapped, and the admin's pool has another database address than the queue | Do step 4 of [Set it up](#set-it-up). With a wrapped queue use one address for both |
| "Run now" worked, but no job runs | The workers are stopped. Or your queue is wrapped, and no worker knows the job | Add `queue.register::<YourJob>()` and start the workers. Their log names a job without a handler |
| "The database refused this" (500) | Often the tables are missing | Read the log; run `schedules sync`, then `dbmigrate apply` |
| "The stored payload does not fit …" | The job's struct changed after the schedule was saved | Edit the payload, or give the new field a default with `#[serde(default)]` |
| A yellow box, "1 schedule is late" | Nothing started what was due | Start the workers: `runserver` or `run-workers` |

## See also

- [Background jobs](jobs.md): how a job runs, retries and fails
- [The admin](admin.md): logins, staff and the audit log
- [Recommended add-on crates](addon-crates.md)
