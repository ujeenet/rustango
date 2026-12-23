//! The schedule engine on every backend: one start per period, edits beside a
//! clock, crashes, lost clocks, seeds and run now. The time is passed in.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::{at, clocks_of, epoch, jobs, make_clocks_due, row, run_sql, until, Ping, CLOCK};
use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobQueue as _, JobRegistry as _};
use rustango::orm::audit::{current_source, with_source, AuditSource};
use rustango::sql::{atomic, sqlx, ExecError, FetcherPool as _, Pool};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::tri_dialect_test;
use rustango_schedules::{
    ClockRow, Draft, Error, Home, Outcome, Schedule, ScheduleRow, ScheduleRun, Schedules, Tick,
};
use serde::{Deserialize, Serialize};

const HOUR: Duration = Duration::from_secs(3600);

async fn setup(pool: &Pool) {
    for table in ["rustango_jobs", "rustango_jobs_failed", "rustango_job_runs"] {
        drop_table(pool, table).await;
    }
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    rustango::orm::audit::ensure_table(pool).await.unwrap();
    fresh_table::<ScheduleRow>(pool).await;
    fresh_table::<ClockRow>(pool).await;
    fresh_table::<ScheduleRun>(pool).await;
}

/// Records the audit source it ran with.
#[derive(Serialize, Deserialize)]
struct Whoami;

impl Job for Whoami {
    const NAME: &'static str = "sched_test:whoami";
    async fn run(&self) -> Result<(), JobError> {
        unreachable!("registered with a closure")
    }
}

/// A queue, not started, that knows `Ping` and the clock.
async fn home(pool: &Pool, schedules: &Schedules) -> (Arc<DatabaseJobQueue>, Home) {
    let queue =
        DatabaseJobQueue::with_workers(pool.clone(), 2).poll_interval(Duration::from_millis(25));
    queue.register::<Ping>().await;
    schedules.install(&queue).await.unwrap();
    let queue = Arc::new(queue);
    (Arc::clone(&queue), Home::from(queue))
}

fn pings() -> Schedules {
    Schedules::new().task::<Ping>()
}

fn hourly(key: &str) -> Draft {
    Draft::new(key, Ping::NAME, r#"{"n":1}"#, Schedule::every(HOUR))
}

fn id(row: &ScheduleRow) -> i64 {
    *row.id.get().unwrap()
}

fn started(tick: Tick) -> usize {
    match tick {
        Tick::Ran { started, .. } => started,
        other => panic!("the clock did not run: {other:?}"),
    }
}

/// Run the live clock at `now`.
async fn tick(s: &Schedules, home: &Home, now: DateTime<Utc>) -> Tick {
    s.clock(home, epoch(home.pool()).await, now).await.unwrap()
}

/// The design's main promise, through the workers: each clock queues the next.
async fn three_periods_run_through_a_real_worker(pool: &Pool) {
    let s = pings().seed("hourly", Schedule::every(HOUR), &Ping { n: 1 });
    let (queue, _) = home(pool, &s).await;
    let first = row(pool, "hourly").await.next_run_at.unwrap();
    queue.start().await;
    for period in 1..=3 {
        make_clocks_due(pool).await;
        until("the next period", || async {
            row(pool, "hourly").await.run_count == period
        })
        .await;
        let r = row(pool, "hourly").await;
        let due = first + chrono::Duration::hours(period - 1);
        assert_eq!(r.last_due_at, Some(due), "period {period}");
        assert_eq!(r.next_run_at, Some(due + chrono::Duration::hours(1)));
        until("the next clock", || async {
            clocks_of(pool, epoch(pool).await).await == 1
        })
        .await;
    }
    until("the jobs ran", || async {
        jobs(pool, Ping::NAME).await == 0
    })
    .await;
    queue.shutdown().await;
    assert_eq!(jobs(pool, CLOCK).await, 1, "one clock waits");
}

/// Two servers run the same clock at once: one starts the period.
async fn racing_clocks_start_a_period_once(pool: &Pool) {
    let s = pings();
    let (_a, one) = home(pool, &s).await;
    let (_b, two) = home(pool, &s).await;
    let mut now = at("2026-01-01T00:30:00Z");
    s.create(&one, hourly("race"), now).await.unwrap();
    for round in 1..=50 {
        now = row(pool, "race").await.next_run_at.unwrap();
        let e = epoch(pool).await;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let run = |home: Home| {
            let (s, gate) = (s.clone(), Arc::clone(&gate));
            tokio::spawn(async move {
                gate.wait().await;
                s.clock(&home, e, now).await
            })
        };
        let (x, y) = (run(one.clone()), run(two.clone()));
        let ticks = [x.await.unwrap().unwrap(), y.await.unwrap().unwrap()];
        let ran = ticks.iter().filter(|t| **t != Tick::Stale).count();
        assert_eq!(ran, 1, "round {round}: {ticks:?}");
        assert_eq!(row(pool, "race").await.run_count, round);
        assert_eq!(jobs(pool, Ping::NAME).await, round, "round {round}");
        assert_eq!(epoch(pool).await, e + 1);
    }
}

/// A clock that runs again after its commit finds another epoch.
async fn a_clock_runs_once(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    s.create(&home, hourly("once"), at("2026-01-01T00:30:00Z"))
        .await
        .unwrap();
    let e = epoch(pool).await;
    let now = at("2026-01-01T01:00:00Z");
    assert_eq!(started(s.clock(&home, e, now).await.unwrap()), 1);
    assert_eq!(s.clock(&home, e, now).await.unwrap(), Tick::Stale);
    assert_eq!(jobs(pool, Ping::NAME).await, 1);
}

/// What a clock can leave behind: epoch, schedule row, jobs.
async fn state(pool: &Pool, key: &str) -> (i64, i64, Option<DateTime<Utc>>, i64) {
    let r = row(pool, key).await;
    let pings = jobs(pool, Ping::NAME).await;
    (epoch(pool).await, r.run_count, r.next_run_at, pings)
}

/// A failure at each step leaves nothing, and the clock still works after it.
async fn a_failed_clock_leaves_nothing(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    s.create(&home, hourly("crash"), at("2026-01-01T00:30:00Z"))
        .await
        .unwrap();
    let before = state(pool, "crash").await;
    let due = at("2026-01-01T01:00:00Z");
    let early = at("2026-01-01T00:45:00Z");
    let rename = |from: &str, to: &str| format!("ALTER TABLE {from} RENAME TO {to}");

    // Queueing the job (something is due), then queueing the next clock (nothing is).
    for now in [due, early] {
        run_sql(pool, &rename("rustango_jobs", "rustango_jobs_away")).await;
        let failed = s.clock(&home, before.0, now).await;
        run_sql(pool, &rename("rustango_jobs_away", "rustango_jobs")).await;
        assert!(matches!(failed, Err(Error::Store(_))), "{failed:?}");
        assert_eq!(state(pool, "crash").await, before, "at {now}");
    }
    // Reading the schedules, with the epoch already raised.
    run_sql(pool, &rename("sched_schedule", "sched_away")).await;
    let failed = s.clock(&home, before.0, due).await;
    run_sql(pool, &rename("sched_away", "sched_schedule")).await;
    assert!(matches!(failed, Err(Error::Store(_))), "{failed:?}");
    assert_eq!(state(pool, "crash").await, before);
    // Everything done, then no commit.
    let (again, on) = (s.clone(), home.clone());
    let dropped: Result<(), ExecError> = atomic(pool, move |_tx| {
        Box::pin(async move {
            let ran = again.clock(&on, before.0, due).await.unwrap();
            assert_eq!(started(ran), 1);
            Err(ExecError::Driver(sqlx::Error::Protocol("no commit".into())))
        })
    })
    .await;
    assert!(dropped.is_err());
    assert_eq!(state(pool, "crash").await, before);

    assert_eq!(started(s.clock(&home, before.0, due).await.unwrap()), 1);
}

/// The database refuses one task's job, then takes it again: the slot waits
/// for the next clock and starts once, never "Task missing".
async fn a_store_error_starting_a_task_keeps_the_slot(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    s.create(&home, hourly("flaky"), at("2026-01-01T00:30:00Z"))
        .await
        .unwrap();
    let before = state(pool, "flaky").await;
    let due = at("2026-01-01T01:00:00Z");
    let (refuse, allow) = match pool.dialect().kind() {
        rustango::sql::DialectKind::Sqlite => (
            format!(
                "CREATE TRIGGER sched_flaky BEFORE INSERT ON rustango_jobs \
                 WHEN NEW.name = '{}' BEGIN SELECT RAISE(ABORT, 'refused'); END",
                Ping::NAME
            ),
            "DROP TRIGGER sched_flaky".to_owned(),
        ),
        _ => (
            format!(
                "ALTER TABLE rustango_jobs ADD CONSTRAINT sched_flaky CHECK (name <> '{}')",
                Ping::NAME
            ),
            "ALTER TABLE rustango_jobs DROP CONSTRAINT sched_flaky".to_owned(),
        ),
    };
    run_sql(pool, &refuse).await;
    let failed = s.clock(&home, before.0, due).await;
    run_sql(pool, &allow).await;
    assert!(matches!(failed, Err(Error::Store(_))), "{failed:?}");
    assert_eq!(state(pool, "flaky").await, before, "the slot is kept");
    assert_eq!(row(pool, "flaky").await.last_outcome, None);

    assert_eq!(started(s.clock(&home, before.0, due).await.unwrap()), 1);
    let r = row(pool, "flaky").await;
    assert_eq!(
        (r.last_outcome, r.last_due_at),
        (Some(Outcome::Started), Some(due))
    );
    assert_eq!(jobs(pool, Ping::NAME).await, 1);
}

/// An edit, a switch and a delete each retire the waiting clock.
async fn a_change_retires_the_waiting_clock(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    let now = at("2026-01-01T00:30:00Z");
    let r = s.create(&home, hourly("edit"), now).await.unwrap();
    let due = at("2026-01-01T01:00:00Z");
    assert_eq!(r.next_run_at, Some(due));

    let old = epoch(pool).await;
    let mut draft = hourly("ignored");
    draft.schedule = Schedule::cron("0 5 * * *");
    let r = s.update(&home, id(&r), draft, now).await.unwrap();
    assert_eq!(
        (r.key.as_str(), r.edited),
        ("edit", true),
        "the key is fixed"
    );
    assert_eq!(r.next_run_at, Some(at("2026-01-01T05:00:00Z")));
    assert_eq!(s.clock(&home, old, due).await.unwrap(), Tick::Stale);
    assert_eq!(clocks_of(pool, epoch(pool).await).await, 1, "a new clock");

    // A new name alone does not move a run that is due.
    let late = at("2026-01-01T05:00:01Z");
    let mut draft = hourly("x");
    draft.schedule = Schedule::cron("0 5 * * *");
    draft.name = "Renamed".into();
    let r = s.update(&home, id(&r), draft, late).await.unwrap();
    assert_eq!(r.next_run_at, Some(at("2026-01-01T05:00:00Z")));

    let r = s.set_enabled(&home, id(&r), false, late).await.unwrap();
    assert_eq!(r.next_run_at, None);
    assert_eq!(started(tick(&s, &home, late).await), 0, "it is off");
    let r = s.set_enabled(&home, id(&r), true, late).await.unwrap();
    assert_eq!(
        r.next_run_at,
        Some(at("2026-01-02T05:00:00Z")),
        "no old run"
    );

    s.delete(&home, id(&r), late).await.unwrap();
    assert_eq!(
        started(tick(&s, &home, at("2026-01-02T05:00:00Z")).await),
        0
    );
    assert_eq!(jobs(pool, Ping::NAME).await, 0);
    let gone = s.delete(&home, id(&r), late).await;
    assert!(matches!(gone, Err(Error::NotFound)), "{gone:?}");
}

/// Edits while a clock runs: whoever is second, one clock of the live epoch
/// waits, and the edit is kept.
async fn a_change_beside_a_running_clock_is_kept(pool: &Pool) {
    let s = pings();
    let (_a, one) = home(pool, &s).await;
    let (_b, two) = home(pool, &s).await;
    let mut now = at("2026-01-01T00:30:00Z");
    let sid = id(&s.create(&one, hourly("beside"), now).await.unwrap());
    for round in 0..20 {
        now = row(pool, "beside").await.next_run_at.unwrap();
        let e = epoch(pool).await;
        let mut draft = hourly("beside");
        draft.name = format!("round {round}");
        let (ticked, edited) = tokio::join!(s.clock(&one, e, now), s.update(&two, sid, draft, now));
        edited.unwrap();
        if ticked.unwrap() == Tick::Stale {
            assert_eq!(started(tick(&s, &one, now).await), 1, "round {round}");
        }
        let r = row(pool, "beside").await;
        assert_eq!(r.name, format!("round {round}"));
        assert_eq!(r.run_count, round + 1, "round {round}");
        assert_eq!(clocks_of(pool, epoch(pool).await).await, 1, "round {round}");
    }
}

async fn a_lost_clock_is_repaired_once(pool: &Pool) {
    let s = pings().seed("lost", Schedule::every(HOUR), &Ping { n: 1 });
    let (_q, home) = home(pool, &s).await;
    assert_eq!(jobs(pool, CLOCK).await, 1);
    run_sql(pool, "DELETE FROM rustango_jobs").await;
    for _ in 0..2 {
        s.repair(&home, Utc::now()).await.unwrap();
        assert_eq!(jobs(pool, CLOCK).await, 1);
        assert_eq!(clocks_of(pool, epoch(pool).await).await, 1);
    }
}

/// After downtime: nothing by default, one run with `catch_up`, and one
/// either way when it is at most a period late.
async fn after_downtime_at_most_one_run(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    let now = at("2026-01-01T00:30:00Z");
    s.create(&home, hourly("skips"), now).await.unwrap();
    let mut draft = hourly("catches");
    draft.schedule = Schedule::every(HOUR).catch_up(true);
    s.create(&home, draft, now).await.unwrap();

    let back = at("2026-01-03T10:20:00Z");
    assert_eq!(started(tick(&s, &home, back).await), 1);
    let next = Some(at("2026-01-03T11:00:00Z"));
    let skipped = row(pool, "skips").await;
    assert_eq!((skipped.run_count, skipped.next_run_at), (0, next));
    assert_eq!(skipped.last_outcome, Some(Outcome::SkippedLate));
    let caught = row(pool, "catches").await;
    assert_eq!((caught.run_count, caught.next_run_at), (1, next));
    assert_eq!(caught.last_outcome, Some(Outcome::Started));

    assert_eq!(
        started(tick(&s, &home, at("2026-01-03T11:59:00Z")).await),
        2
    );
}

/// A server's clock that went back does not start a period again.
async fn a_clock_that_went_back_repeats_nothing(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    s.create(&home, hourly("back"), at("2026-01-01T00:30:00Z"))
        .await
        .unwrap();
    let due = at("2026-01-01T01:00:00Z");
    assert_eq!(started(tick(&s, &home, due).await), 1);
    let early = at("2026-01-01T00:59:59Z");
    let next = match tick(&s, &home, early).await {
        Tick::Ran { started: 0, next } => next,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        next,
        early + chrono::Duration::hours(1),
        "at most an hour ahead"
    );
    let r = row(pool, "back").await;
    assert_eq!(r.next_run_at, Some(at("2026-01-01T02:00:00Z")));
}

/// A schedule that cannot start says why, and holds up no other.
async fn a_broken_schedule_holds_up_no_other(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    let now = at("2026-01-01T00:30:00Z");
    for key in ["a-task", "b-payload", "c-time", "d-good"] {
        s.create(&home, hourly(key), now).await.unwrap();
    }
    run_sql(
        pool,
        "UPDATE sched_schedule SET task = 'gone' WHERE name = 'a-task'",
    )
    .await;
    run_sql(
        pool,
        "UPDATE sched_schedule SET payload = 'x' WHERE name = 'b-payload'",
    )
    .await;
    run_sql(
        pool,
        "UPDATE sched_schedule SET every_secs = 5 WHERE name = 'c-time'",
    )
    .await;
    assert_eq!(
        started(tick(&s, &home, at("2026-01-01T01:00:00Z")).await),
        1
    );
    let next = Some(at("2026-01-01T02:00:00Z"));
    for (key, outcome, next) in [
        ("a-task", Outcome::TaskMissing, next),
        ("b-payload", Outcome::BadPayload, next),
        ("c-time", Outcome::BadSchedule, None),
        ("d-good", Outcome::Started, next),
    ] {
        let r = row(pool, key).await;
        assert_eq!(
            (r.last_outcome, r.next_run_at),
            (Some(outcome), next),
            "{key}"
        );
        let said = r.last_error.is_some();
        let has_text = matches!(outcome, Outcome::BadPayload | Outcome::BadSchedule);
        assert_eq!(said, has_text, "{key}: {:?}", r.last_error);
    }
    // The task is back, such as after a rolling deploy.
    run_sql(
        pool,
        "UPDATE sched_schedule SET task = 'sched_test:ping' WHERE name = 'a-task'",
    )
    .await;
    tick(&s, &home, at("2026-01-01T02:00:00Z")).await;
    assert_eq!(
        row(pool, "a-task").await.last_outcome,
        Some(Outcome::Started)
    );
}

/// More than one batch is due: the next clock is due at once, and all start.
async fn a_long_list_takes_more_clocks(pool: &Pool) {
    let mut s = pings();
    for n in 0..130 {
        s = s.seed(format!("many-{n}"), Schedule::every(HOUR), &Ping { n });
    }
    let (_q, home) = home(pool, &s).await;
    let due = row(pool, "many-0").await.next_run_at.unwrap();
    let Tick::Ran {
        started: first,
        next,
    } = tick(&s, &home, due).await
    else {
        panic!("stale");
    };
    assert_eq!((first, next), (100, due));
    assert_eq!(started(tick(&s, &home, due).await), 30);
    assert_eq!(jobs(pool, Ping::NAME).await, 130);
}

async fn run_now_starts_one_job_per_click(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    let now = at("2026-01-01T00:30:00Z");
    let r = s.create(&home, hourly("click"), now).await.unwrap();
    let r = s.set_enabled(&home, id(&r), false, now).await.unwrap();
    let (a, b) = tokio::join!(
        s.run_now(&home, id(&r), 0, now),
        s.run_now(&home, id(&r), 0, now)
    );
    let twice = [a, b];
    assert_eq!(twice.iter().filter(|r| r.is_ok()).count(), 1, "{twice:?}");
    assert!(
        twice
            .iter()
            .any(|r| matches!(r, Err(Error::AlreadyStarted))),
        "{twice:?}"
    );
    let r = row(pool, "click").await;
    assert_eq!((r.run_count, r.next_run_at, r.last_due_at), (1, None, None));
    assert_eq!(jobs(pool, Ping::NAME).await, 1);

    let r = s.set_enabled(&home, id(&r), true, now).await.unwrap();
    s.run_now(&home, id(&r), 1, now).await.unwrap();
    assert_eq!(row(pool, "click").await.next_run_at, r.next_run_at);
}

/// The clock's jobs are the schedule's, a run by hand is its person's.
async fn jobs_carry_who_started_them(pool: &Pool) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Schedules::new().task::<Whoami>();
    let queue =
        DatabaseJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(25));
    let log = Arc::clone(&seen);
    queue
        .register_with(move |_: Whoami, _ctx| {
            log.lock().unwrap().push(current_source().as_token());
            async { Ok(()) }
        })
        .await;
    s.install(&queue).await.unwrap();
    let queue = Arc::new(queue);
    let home = Home::from(Arc::clone(&queue));
    let now = at("2026-01-01T00:30:00Z");
    let draft = Draft::new("who", Whoami::NAME, "null", Schedule::every(HOUR));
    let editor = AuditSource::Custom("user:7".into());
    let r = with_source(editor.clone(), s.create(&home, draft, now))
        .await
        .unwrap();
    tick(&s, &home, at("2026-01-01T01:00:00Z")).await;
    with_source(editor, s.run_now(&home, id(&r), 1, now))
        .await
        .unwrap();
    queue.start().await;
    until("both ran", || async { seen.lock().unwrap().len() == 2 }).await;
    queue.shutdown().await;
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen, ["schedule:who", "user:7"]);
}

/// A seeded row follows the code until someone edits it.
async fn a_seed_follows_the_code_until_edited(pool: &Pool) {
    let at_three = pings().seed("digest", Schedule::cron("0 3 * * *"), &Ping { n: 1 });
    let (_q, home) = home(pool, &at_three).await;
    let now = at("2026-01-01T00:30:00Z");
    let e = epoch(pool).await;
    at_three.sync(&home, now).await.unwrap();
    assert_eq!(epoch(pool).await, e, "nothing new writes nothing");

    let first = row(pool, "digest").await;
    let off = at_three
        .set_enabled(&home, id(&first), false, now)
        .await
        .unwrap();
    assert!(off.seeded && !off.edited);
    let at_four = pings().seed("digest", Schedule::cron("0 4 * * *"), &Ping { n: 2 });
    at_four.sync(&home, now).await.unwrap();
    let r = row(pool, "digest").await;
    assert_eq!(r.cron.as_deref(), Some("0 4 * * *"));
    assert_eq!(r.payload, r#"{"n":2}"#);
    assert!(!r.enabled, "still off");
    at_four.set_enabled(&home, id(&r), true, now).await.unwrap();

    let mut draft = Draft::new("x", Ping::NAME, r#"{"n":9}"#, Schedule::cron("0 9 * * *"));
    draft.name = "Mine".into();
    at_four.update(&home, id(&r), draft, now).await.unwrap();
    at_three.sync(&home, now).await.unwrap();
    assert_eq!(row(pool, "digest").await.cron.as_deref(), Some("0 9 * * *"));

    let refused = at_three.delete(&home, id(&r), now).await;
    assert!(matches!(refused, Err(Error::Seeded)), "{refused:?}");
    let r = at_three.reset(&home, id(&r), now).await.unwrap();
    assert_eq!((r.cron.as_deref(), r.edited), (Some("0 3 * * *"), false));

    let renamed = pings()
        .seed("morning", Schedule::cron("0 3 * * *"), &Ping { n: 1 })
        .renamed_from("digest");
    renamed.sync(&home, now).await.unwrap();
    assert_eq!(id(&row(pool, "morning").await), id(&first), "the same row");
}

/// The runs of `schedule`, oldest first.
async fn runs(pool: &Pool, schedule: i64) -> Vec<ScheduleRun> {
    ScheduleRun::objects()
        .filter("schedule_id", schedule)
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .unwrap()
}

/// Each due time leaves one record, a skipped one too, and no good run hides
/// it. "Run now" is there; a renamed key keeps them all.
async fn each_due_time_leaves_a_record(pool: &Pool) {
    let s = pings().seed("old-key", Schedule::every(HOUR), &Ping { n: 1 });
    let (_q, home) = home(pool, &s).await;
    let r = row(pool, "old-key").await;
    let due = r.next_run_at.unwrap();
    let late = due + chrono::Duration::hours(5) + chrono::Duration::minutes(7);
    assert_eq!(started(tick(&s, &home, late).await), 0);
    let next = row(pool, "old-key").await.next_run_at.unwrap();
    assert_eq!(started(tick(&s, &home, next).await), 1);
    let hand = next + chrono::Duration::minutes(3);
    let job = s.run_now(&home, id(&r), 1, hand).await.unwrap();

    pings()
        .seed("new-key", Schedule::every(HOUR), &Ping { n: 1 })
        .renamed_from("old-key")
        .sync(&home, hand)
        .await
        .unwrap();
    let got = runs(pool, id(&row(pool, "new-key").await)).await;
    let said: Vec<_> = got
        .iter()
        .map(|r| (r.outcome, r.due_at, r.queued_at, r.by_hand))
        .collect();
    let want = [
        (Outcome::SkippedLate, due, late, false),
        (Outcome::Started, next, next, false),
        (Outcome::Started, hand, hand, true),
    ];
    assert_eq!(said, want);
    assert_eq!(got[0].job_id, None);
    assert!(got[1].job_id.is_some());
    assert_eq!(got[2].job_id.as_deref(), Some(job.as_str()));
}

/// Queues one more job, which is no run of the schedule.
#[derive(Serialize, Deserialize)]
struct Chain;

impl Job for Chain {
    const NAME: &'static str = "sched_test:chain";
    async fn run(&self) -> Result<(), JobError> {
        unreachable!("registered with a closure")
    }
}

/// A run's job has its three times in the job history; a follow-up job has
/// its own run there, and none on the schedule.
async fn a_run_leads_to_its_jobs_times(pool: &Pool) {
    use rustango::jobs::{Dispatch, JobId, RunFilter, RunHistory, RunOutcome};
    let s = Schedules::new().task::<Chain>().task::<Ping>();
    let queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
        .poll_interval(Duration::from_millis(25))
        .run_history(RunHistory::new());
    queue.register::<Ping>().await;
    queue
        .register_with(|_: Chain, ctx| async move {
            let next = ctx.enqueue(&Ping { n: 2 }, Dispatch::now()).await;
            next.map(drop)
        })
        .await;
    s.install(&queue).await.unwrap();
    let queue = Arc::new(queue);
    let home = Home::from(Arc::clone(&queue));
    let draft = Draft::new("chain", Chain::NAME, "null", Schedule::every(HOUR));
    let now = Utc::now();
    let r = s.create(&home, draft, now).await.unwrap();
    let due = r.next_run_at.unwrap();
    tick(&s, &home, due).await;
    // The next clock runs too, with nothing to start.
    run_sql(pool, "UPDATE sched_schedule SET enabled = (1 = 0)").await;
    make_clocks_due(pool).await;
    let clock = epoch(pool).await;
    queue.start().await;
    until("both jobs and the clock ran", || async {
        let page = DatabaseJobQueue::runs(pool, &RunFilter::new()).await;
        page.unwrap().runs.len() >= 2 && epoch(pool).await > clock
    })
    .await;
    queue.shutdown().await;

    let got = runs(pool, id(&r)).await;
    assert_eq!(got.len(), 1, "a follow-up job is no run: {got:?}");
    assert_eq!(got[0].due_at, due);
    let job = JobId::from(got[0].job_id.clone().unwrap());
    let last = DatabaseJobQueue::last_runs(pool, &[job.clone()]).await;
    let run = &last.unwrap()[&job];
    assert_eq!(
        (run.outcome, run.name.as_str()),
        (RunOutcome::Ok, Chain::NAME)
    );
    assert!(run.started_at <= run.finished_at);
    // The clock ran too, and well: that is not worth a row.
    let clocks = RunFilter::new().job_type(CLOCK);
    let clocks = DatabaseJobQueue::runs(pool, &clocks).await.unwrap();
    assert!(clocks.runs.is_empty(), "{clocks:?}");
}

/// The clock deletes what is older than `keep_runs`, in more than one batch.
async fn the_clock_deletes_old_runs(pool: &Pool) {
    let s = pings()
        .seed("kept", Schedule::every(HOUR), &Ping { n: 1 })
        .keep_runs(Duration::from_secs(30 * 86_400));
    let (_q, home) = home(pool, &s).await;
    let r = row(pool, "kept").await;
    let due = r.next_run_at.unwrap();
    let old = |days: i64| ScheduleRun::at(id(&r), due - chrono::Duration::days(days));
    for _ in 0..1100 {
        old(31).insert(pool).await.unwrap();
    }
    old(29).insert(pool).await.unwrap();
    assert_eq!(started(tick(&s, &home, due).await), 1);
    let left = runs(pool, id(&r)).await;
    assert_eq!(left.len(), 2, "the new run and the one of 29 days ago");
}

async fn a_bad_schedule_is_refused(pool: &Pool) {
    let s = pings();
    let (_q, home) = home(pool, &s).await;
    let now = at("2026-01-01T00:30:00Z");
    let e = epoch(pool).await;
    let with = |f: &dyn Fn(&mut Draft)| {
        let mut d = hourly("fine");
        f(&mut d);
        d
    };
    for (draft, want) in [
        (
            with(&|d| d.task = "nope".into()),
            "not a job a schedule may start",
        ),
        (
            with(&|d| d.payload = "{}".into()),
            "the payload does not fit",
        ),
        (with(&|d| d.key = "Not OK".into()), "is not a schedule key"),
        (
            with(&|d| d.schedule = Schedule::cron("nope")),
            "cron expression",
        ),
    ] {
        let err = s.create(&home, draft, now).await.unwrap_err().to_string();
        assert!(err.contains(want), "{err}");
    }
    s.create(&home, hourly("fine"), now).await.unwrap();
    let again = s.create(&home, hourly("fine"), now).await;
    assert!(matches!(again, Err(Error::Taken(_))), "{again:?}");
    assert_eq!(epoch(pool).await, e + 1, "only the good one counts");

    for (bad, want) in [
        (
            pings().seed("x", Schedule::cron("nope"), &Ping { n: 1 }),
            "cron",
        ),
        (
            Schedules::new().seed("x", Schedule::every(HOUR), &Ping { n: 1 }),
            "not a job",
        ),
        (pings().renamed_from("x"), "after the seed"),
    ] {
        let queue = DatabaseJobQueue::new(pool.clone());
        let err = bad.install(&queue).await.unwrap_err().to_string();
        assert!(err.contains(want), "{err}");
    }
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        three_periods_run_through_a_real_worker,
        racing_clocks_start_a_period_once,
        a_clock_runs_once,
        a_failed_clock_leaves_nothing,
        a_store_error_starting_a_task_keeps_the_slot,
        a_change_retires_the_waiting_clock,
        a_change_beside_a_running_clock_is_kept,
        a_lost_clock_is_repaired_once,
        after_downtime_at_most_one_run,
        a_clock_that_went_back_repeats_nothing,
        a_broken_schedule_holds_up_no_other,
        a_long_list_takes_more_clocks,
        run_now_starts_one_job_per_click,
        jobs_carry_who_started_them,
        a_seed_follows_the_code_until_edited,
        each_due_time_leaves_a_record,
        a_run_leads_to_its_jobs_times,
        the_clock_deletes_old_runs,
        a_bad_schedule_is_refused,
    ],
}
