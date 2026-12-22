//! The migrations the crate ships: in step with its models, and good for a
//! running clock on a database that has only them.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{at, epoch, jobs, Ping};
use rustango::jobs::{DatabaseJobQueue, Job as _, JobRegistry as _};
use rustango::manage::migrate::run_with_writer;
use rustango::sql::Pool;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use rustango::testkit::matrix::{Backend, Needs, ScratchDb};
use rustango_schedules::{sync_migrations, Draft, Home, Schedule, Schedules, Tick};

async fn dbmigrate(pool: &Pool, dir: &Path, args: &[&str]) -> Result<String, String> {
    let args = ["dbmigrate"].iter().chain(args).map(|a| (*a).to_owned());
    let mut out = Vec::new();
    let done = run_with_writer(pool, dir, args, &mut out).await;
    let out = String::from_utf8_lossy(&out).into_owned();
    done.map(|()| out.clone())
        .map_err(|e| format!("{e}\n{out}"))
}

/// A changed model needs a new migration, made with `examples/manage.rs`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_shipped_files_match_the_models() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations_v2/migrations");
    dbmigrate(&pool, &dir, &["make", "--check", "--app", "sched"])
        .await
        .unwrap();
}

/// Sync into a fresh project, migrate, and run a clock.
async fn a_synced_project_migrates_and_runs(pool: &Pool) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    let first = sync_migrations(&dir, pool).await.unwrap();
    assert!(!first.written.is_empty() && !first.marker_only, "{first:?}");
    assert!(
        sync_migrations(&dir, pool)
            .await
            .unwrap()
            .written
            .is_empty(),
        "in place"
    );
    dbmigrate(pool, &dir, &["apply"]).await.unwrap();
    a_clock_runs(pool).await;
}

/// The way on MariaDB: `schedules sync` writes no engine v2 file, and engine
/// v1 makes the tables from the crate's models.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn an_engine_v1_project_makes_the_tables(pool: &Pool) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let v1 = async |verb: &str| {
        let mut out = Vec::new();
        let done = run_with_writer(pool, &dir, [verb.to_owned()], &mut out).await;
        let out = String::from_utf8_lossy(&out).into_owned();
        done.unwrap_or_else(|e| panic!("{verb}: {e}\n{out}"));
        out
    };
    let engine_v2 = !Needs::EngineV2.unmet(pool, "the move to engine v2").await;
    if !engine_v2 {
        let synced = sync_migrations(&dir, pool).await.unwrap();
        assert!(synced.server_v1_only && synced.marker_only, "{synced:?}");
        assert!(synced.written.is_empty(), "{synced:?}");
    }
    let made = v1("makemigrations").await;
    assert!(made.contains(r#"CreateTable("sched_schedule")"#), "{made}");
    v1("migrate").await;
    a_clock_runs(pool).await;

    let synced = sync_migrations(&dir, pool).await.unwrap();
    assert!(synced.marker_only && synced.taken.len() == 3, "{synced:?}");
    assert_eq!(synced.server_v1_only, !engine_v2);
    let made = v1("makemigrations").await;
    assert!(!made.contains("sched_"), "{made}");

    if engine_v2 {
        the_project_moves_to_engine_v2(pool, &dir).await;
    }
}

/// From engine v1 to v2, as after a move away from MariaDB: the crate's
/// chain takes the tables over, with their rows.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn the_project_moves_to_engine_v2(pool: &Pool, dir: &Path) {
    dbmigrate(pool, dir, &["adopt"]).await.unwrap();
    let synced = sync_migrations(dir, pool).await.unwrap();
    assert!(
        !synced.written.is_empty() && !synced.marker_only,
        "{synced:?}"
    );
    dbmigrate(pool, dir, &["apply"]).await.unwrap();
    dbmigrate(pool, dir, &["check", "--drift"]).await.unwrap();
    dbmigrate(pool, dir, &["make", "--check"]).await.unwrap();
    let (s, home) = clock(pool).await;
    let due = at("2026-01-01T02:00:00Z");
    let ran = s.clock(&home, epoch(pool).await, due).await.unwrap();
    assert!(matches!(ran, Tick::Ran { started: 1, .. }), "{ran:?}");
    assert_eq!(jobs(pool, Ping::NAME).await, 2);
}

async fn clock(pool: &Pool) -> (Schedules, Home) {
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    let queue = DatabaseJobQueue::new(pool.clone());
    queue.register::<Ping>().await;
    let s = Schedules::new().task::<Ping>();
    s.install(&queue).await.unwrap();
    (s, Home::from(Arc::new(queue)))
}

async fn a_clock_runs(pool: &Pool) {
    let (s, home) = clock(pool).await;
    let hourly = Schedule::every(Duration::from_secs(3600));
    let draft = Draft::new("hourly", Ping::NAME, r#"{"n":1}"#, hourly);
    let now = at("2026-01-01T00:30:00Z");
    s.create(&home, draft, now).await.unwrap();
    let due = at("2026-01-01T01:00:00Z");
    let ran = s.clock(&home, epoch(pool).await, due).await.unwrap();
    assert!(matches!(ran, Tick::Ran { started: 1, .. }), "{ran:?}");
    assert_eq!(jobs(pool, Ping::NAME).await, 1);

    // A dump needs no table of the framework's that this app never made.
    let mut out = Vec::new();
    let args = ["dumpdata".to_owned()];
    run_with_writer(pool, Path::new("migrations"), args, &mut out)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out).contains(r#""sched.ScheduleRow""#));
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_synced_project_migrates_and_runs_on_sqlite() {
    let file = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}?mode=rwc", file.path().join("app.db").display());
    a_synced_project_migrates_and_runs(&Pool::connect(&url).await.unwrap()).await;
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn on_a_server(backend: Backend) {
    let Some(url) = backend.admin_url("a_synced_project_migrates_and_runs") else {
        return;
    };
    let db = ScratchDb::create(&url, "sched_chain").await;
    let pool = Pool::connect(db.url()).await.unwrap();
    // The shipped files are engine v2's, which MariaDB refuses.
    if !Needs::EngineV2
        .unmet(&pool, "a_synced_project_migrates_and_runs")
        .await
    {
        a_synced_project_migrates_and_runs(&pool).await;
    }
    pool.close().await;
    let db = ScratchDb::create(&url, "sched_chain_v1").await;
    let pool = Pool::connect(db.url()).await.unwrap();
    an_engine_v1_project_makes_the_tables(&pool).await;
    pool.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_synced_project_migrates_and_runs_on_postgres() {
    on_a_server(Backend::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_synced_project_migrates_and_runs_on_mysql() {
    on_a_server(Backend::MySql).await;
}
