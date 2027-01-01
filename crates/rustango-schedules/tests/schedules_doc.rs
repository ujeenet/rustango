//! Backing test for `docs/schedules.md`, its translations and the crate's
//! README: each Rust block is code that compiles here or in `examples/app`, and
//! the tables of times and errors say what the crate does.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rustango_schedules::schedule::next_after;
use rustango_schedules::Schedule;

const PAGES: &[&str] = &[
    "docs/schedules.md",
    "docs/de/schedules.md",
    "docs/es/schedules.md",
    "docs/fr/schedules.md",
];

/// The page's blocks that the example app does not have.
#[cfg(feature = "tenancy")]
#[allow(dead_code)]
mod blocks {
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::Utc;
    use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry as _, TenantJobs};
    use rustango::manage::Cli;
    use rustango::sql::FetcherPool as _;
    use rustango_schedules::{Home, Schedule, ScheduleRow, Schedules};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    struct SendDigest;
    impl Job for SendDigest {
        const NAME: &'static str = "send_digest";
        async fn run(&self) -> Result<(), JobError> {
            Ok(())
        }
    }
    #[derive(Serialize, Deserialize)]
    struct CleanUp;
    impl Job for CleanUp {
        const NAME: &'static str = "clean_up";
        async fn run(&self) -> Result<(), JobError> {
            Ok(())
        }
    }
    fn schedules() -> Schedules {
        Schedules::new().task::<SendDigest>().task::<CleanUp>()
    }

    async fn tenants() -> Result<(), Box<dyn std::error::Error>> {
        let jobs = TenantJobs::new();
        jobs.register::<SendDigest>().await;
        jobs.register::<CleanUp>().await;
        schedules().install_tenant(&jobs).await?;

        Cli::new().tenancy().tenant_jobs(jobs).run().await
    }

    fn renamed() -> Schedules {
        let digest = SendDigest;
        let renamed = Schedules::new()
            .task::<SendDigest>()
            .seed("weekly-digest", Schedule::cron("0 7 * * 1"), &digest)
            .renamed_from("digest");
        renamed
    }

    fn shorter_history() -> Schedules {
        let schedules = schedules().keep_runs(Duration::from_secs(30 * 86_400));
        schedules
    }

    fn shorter_gap(init: rustango::jobs::JobsInit) -> DatabaseJobQueue {
        let queue =
            DatabaseJobQueue::new(init.pool().clone()).reclaim_stuck_after(Duration::from_secs(60));
        queue
    }

    fn spread() -> Schedule {
        let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
        nightly
    }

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
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The lines that count, without their indent.
fn lines(code: &str) -> Vec<&str> {
    code.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect()
}

fn rust_blocks(page: &str) -> Vec<Vec<&str>> {
    let mut parts = page.split("\n```");
    parts.next();
    parts
        .step_by(2)
        .filter_map(|block| block.strip_prefix("rust\n").map(lines))
        .collect()
}

#[test]
fn every_rust_block_is_code_that_compiles() {
    let sources = [
        read("crates/rustango-schedules/examples/app/main.rs"),
        read("crates/rustango-schedules/tests/schedules_doc.rs"),
    ];
    let sources: Vec<Vec<&str>> = sources.iter().map(|s| lines(s)).collect();
    let pages = PAGES
        .iter()
        .chain(&["crates/rustango-schedules/README.md"])
        .map(|p| (*p, read(p)));
    for (name, page) in pages {
        let blocks = rust_blocks(&page);
        assert!(!blocks.is_empty(), "{name}");
        for block in blocks {
            let found = |s: &Vec<&str>| s.windows(block.len()).any(|w| w == block);
            assert!(sources.iter().any(found), "{name}: {}", block.join("\n"));
        }
    }
}

/// The variants of the `pub enum` named `name`.
fn variants(source: &str, name: &str) -> Vec<String> {
    let body = source
        .split(&format!("pub enum {name} {{\n"))
        .nth(1)
        .unwrap()
        .split("\n}")
        .next()
        .unwrap();
    body.lines()
        .filter_map(|l| l.strip_prefix("    "))
        .filter(|l| l.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(|l| {
            l.split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn every_error_is_on_the_page() {
    let mut names = variants(&read("crates/rustango-schedules/src/error.rs"), "Error");
    let times = read("crates/rustango-schedules/src/schedule.rs");
    names.extend(variants(&times, "ScheduleError"));
    assert!(names.len() > 15, "{names:?}");
    for page in PAGES {
        let text = read(page);
        for name in &names {
            let row = text
                .lines()
                .any(|l| l.starts_with(&format!("| `{name}")) && l.matches('|').count() == 4);
            assert!(row, "{page} has no row for `{name}`");
        }
    }
}

/// The next `n` due times after `from`, in UTC.
fn due(schedule: &Schedule, from: &str, n: usize) -> Vec<String> {
    let mut now: DateTime<Utc> = from.parse().unwrap();
    let mut out = Vec::new();
    for _ in 0..n {
        now = next_after(schedule, now).unwrap();
        out.push(now.format("%Y-%m-%d %H:%M").to_string());
    }
    out
}

/// The page's table of expressions. 2026-01-01 is a Thursday.
#[test]
fn the_expressions_mean_what_the_page_says() {
    let from = "2026-01-01T12:00:00Z";
    for (cron, want) in [
        ("0 3 * * *", ["2026-01-02 03:00", "2026-01-03 03:00"]),
        ("*/10 * * * *", ["2026-01-01 12:10", "2026-01-01 12:20"]),
        ("0 7 * * 1-5", ["2026-01-02 07:00", "2026-01-05 07:00"]),
        ("30 9 1 * *", ["2026-02-01 09:30", "2026-03-01 09:30"]),
        ("0 0 1 1 *", ["2027-01-01 00:00", "2028-01-01 00:00"]),
        ("0 3 31 * *", ["2026-01-31 03:00", "2026-03-31 03:00"]),
        // Either day: a Monday, then later the 1st, a Sunday.
        ("0 3 1 * 1", ["2026-01-05 03:00", "2026-01-12 03:00"]),
    ] {
        assert_eq!(due(&Schedule::cron(cron), from, 2), want, "{cron}");
        for page in PAGES {
            assert!(read(page).contains(&format!("`{cron}`")), "{page}: {cron}");
        }
    }
    let either = Schedule::cron("0 3 1 * 1");
    assert_eq!(
        due(&either, "2026-01-26T12:00:00Z", 2),
        ["2026-02-01 03:00", "2026-02-02 03:00"]
    );
    let sunday = |day| due(&Schedule::cron(format!("0 3 * * {day}")), from, 1);
    assert_eq!(sunday(0), ["2026-01-04 03:00"]);
    assert_eq!(sunday(0), sunday(7));
    let day = Schedule::every(std::time::Duration::from_secs(86_400));
    assert_eq!(due(&day, from, 1), ["2026-01-02 00:00"]);
}

/// The page's table of clock changes: Berlin, 29 March and 25 October 2026.
#[test]
fn the_clock_changes_are_as_the_page_says() {
    let berlin = |cron: &str| Schedule::cron(cron).zone("Europe/Berlin");
    let nightly = berlin("30 2 * * *");
    assert_eq!(
        due(&nightly, "2026-03-28T12:00:00Z", 2),
        ["2026-03-29 01:00", "2026-03-30 00:30"]
    );
    assert_eq!(
        due(&nightly, "2026-10-24T12:00:00Z", 2),
        ["2026-10-25 00:30", "2026-10-26 01:30"]
    );
    let half_hours = berlin("*/30 * * * *");
    for from in ["2026-03-29T00:40:00Z", "2026-10-25T00:40:00Z"] {
        let day = &from[..10];
        let want = ["01:00", "01:30", "02:00"].map(|t| format!("{day} {t}"));
        assert_eq!(due(&half_hours, from, 3), want);
    }
}

/// The example is a project that ran `schedules sync`, and it is up to date.
#[test]
fn the_example_has_the_crates_migrations() {
    let project = root().join("crates/rustango-schedules/examples/app");
    for (id, shipped) in rustango_schedules::MIGRATIONS {
        let path = project.join(format!("sched/migrations/{id}.json"));
        let here = fs::read_to_string(&path).unwrap();
        assert_eq!(here.trim(), shipped.trim(), "{}", path.display());
    }
}
