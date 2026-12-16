//! `run-workers` as a child process, single-database and tenancy, on each
//! backend: the queue runs a job and the scheduler ticks with no listener,
//! migrations are waited for and never applied, and SIGTERM stops the
//! scheduler and queue before `on_shutdown`.

#![cfg(all(
    unix,
    feature = "manage",
    feature = "jobs-postgres",
    feature = "scheduler",
    feature = "testkit"
))]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustango::jobs::{
    DatabaseJobQueue, Job, JobCtx, JobError, JobQueue, JobRegistry, JobSink, TenantJobs,
};
use rustango::manage::Cli;
use rustango::scheduler::Scheduler;
use serde::{Deserialize, Serialize};

const CHILD: &str = "RUSTANGO_TEST_CLI_WORKERS_CHILD";
const OUT: &str = "RUSTANGO_TEST_CLI_WORKERS_OUT";
const DIR: &str = "RUSTANGO_TEST_CLI_WORKERS_DIR";
const QUEUE: &str = "cli_workers_tri";

#[derive(Serialize, Deserialize)]
struct Ping;

impl Job for Ping {
    const NAME: &'static str = "cli_workers:ping";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

fn append(log: &Path, line: &str) {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

/// The database queue, logging its `shutdown` so the order can be read.
struct Logged {
    queue: DatabaseJobQueue,
    log: PathBuf,
}

impl JobRegistry for Logged {
    async fn register<T: Job>(&self) {
        self.queue.register::<T>().await;
    }
}

impl JobSink for Logged {
    async fn dispatch<T: Job>(&self, payload: &T) -> Result<(), JobError> {
        self.queue.dispatch(payload).await
    }
}

impl JobQueue for Logged {
    async fn start(&self) {
        self.queue.start().await;
        append(&self.log, "queue-started");
    }
    async fn shutdown(&self) {
        self.queue.shutdown().await;
        append(&self.log, "queue-stopped");
    }
    async fn pending_count(&self) -> usize {
        self.queue.pending_count().await
    }
}

/// What the cases below start: `CHILD` is `single`, `tenancy`, `tenant_jobs`,
/// `wait`, `v1` (all `run-workers`) or `apply` (`dbmigrate apply`).
#[tokio::test]
#[ignore = "started by the cases below as a child process"]
async fn child() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    let out = PathBuf::from(std::env::var(OUT).unwrap());
    let log = out.join("log");
    let dir = std::env::var_os(DIR).map(PathBuf::from);
    let mut cli = Cli::new();
    if let Some(dir) = dir {
        cli = cli.migrations_dir(dir);
    }
    let verb = if mode == "apply" {
        "dbmigrate"
    } else {
        "run-workers"
    };
    if mode != "wait" && mode != "v1" && mode != "apply" {
        cli = cli.migrate_on_boot(false);
    }
    if mode == "tenant_jobs" {
        cli = cli.tenancy().tenant_jobs(TenantJobs::new());
    } else if mode != "apply" {
        let queue_log = log.clone();
        let tick_log = log.clone();
        cli = cli
            .jobs(move |init| async move {
                DatabaseJobQueue::ensure_table(init.pool()).await?;
                let queue = DatabaseJobQueue::new(init.pool().clone())
                    .queue_name(QUEUE)
                    .poll_interval(Duration::from_millis(50));
                let ran = queue_log.clone();
                queue
                    .register_with(move |_: Ping, _ctx: JobCtx| {
                        let ran = ran.clone();
                        async move {
                            append(&ran, "job-ran");
                            Ok(())
                        }
                    })
                    .await;
                Ok(Logged {
                    queue,
                    log: queue_log,
                })
            })
            .scheduler(move |_init| {
                let s = Scheduler::new();
                s.every("tick", Duration::from_millis(100), move || {
                    let log = tick_log.clone();
                    async move { append(&log, "tick") }
                });
                s
            });
        if mode == "tenancy" {
            cli = cli.tenancy();
        }
    }
    let hook = log.clone();
    let cli = cli.on_shutdown(move || async move { append(&hook, "hook") });
    let args = if mode == "apply" {
        vec![verb.to_owned(), "apply".to_owned()]
    } else {
        vec![verb.to_owned()]
    };
    if let Err(e) = cli.run_with_args(args).await {
        eprintln!("{e}");
        std::process::exit(3);
    }
}

async fn until<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(v) = probe().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct Run {
    child: std::process::Child,
    out: tempfile::TempDir,
    port: u16,
    err: PathBuf,
}

impl Run {
    fn start(url: &str, mode: &str, out: tempfile::TempDir, dir: Option<&Path>) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = out.path().join("stderr");
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", "child", "--nocapture"])
            .env(CHILD, mode)
            .env(OUT, out.path())
            .env("DATABASE_URL", url)
            .env("RUSTANGO_BIND", format!("127.0.0.1:{port}"))
            .env("RUSTANGO_ENV", "dev")
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&err).unwrap());
        if let Some(dir) = dir {
            cmd.env(DIR, dir);
        }
        Self {
            child: cmd.spawn().unwrap(),
            out,
            port,
            err,
        }
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap_or_default()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.out.path().join("log")).unwrap_or_default()
    }

    async fn exit(&mut self) -> std::process::ExitStatus {
        until("the child to exit", async || self.child.try_wait().unwrap()).await
    }

    async fn sigterm_and_exit(&mut self) -> std::process::ExitStatus {
        let killed = std::process::Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
        self.exit().await
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// A job for the child's queue, put in the table before it starts.
async fn dispatch_ping(url: &str) {
    let pool = rustango::sql::Pool::connect(url).await.unwrap();
    DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    DatabaseJobQueue::new(pool.clone())
        .queue_name(QUEUE)
        .allow_unregistered_dispatch()
        .dispatch(&Ping)
        .await
        .unwrap();
    pool.close().await;
}

async fn workers_run_and_stop(url: &str, mode: &str) {
    dispatch_ping(url).await;
    let mut run = Run::start(url, mode, tempfile::tempdir().unwrap(), None);
    until("the job and a scheduler tick", async || {
        if let Ok(Some(s)) = run.child.try_wait() {
            panic!("run-workers exited with {s}: {}", run.stderr());
        }
        let log = run.log();
        (log.contains("job-ran") && log.contains("tick")).then_some(())
    })
    .await;
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", run.port))
            .await
            .is_err(),
        "run-workers listens on {}",
        run.port
    );
    let status = run.sigterm_and_exit().await;
    assert_eq!(status.code(), Some(0), "{}", run.stderr());
    let log = run.log();
    let tail = log.lines().rev().take(2).collect::<Vec<_>>();
    assert_eq!(
        tail,
        ["hook", "queue-stopped"],
        "the queue stops before on_shutdown: {log}"
    );
}

/// A fresh database URL for `backend`, or `None` when it is not configured.
async fn url(
    backend: rustango::testkit::matrix::Backend,
) -> Option<(String, Option<tempfile::TempDir>)> {
    use rustango::testkit::matrix::Backend;
    if backend == Backend::Sqlite {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("app.db").display());
        return Some((url, Some(dir)));
    }
    let pool = backend.pool().await?;
    pool.close().await;
    Some((backend.url()?, None))
}

async fn case(backend: rustango::testkit::matrix::Backend, mode: &str) {
    let Some((url, _dir)) = url(backend).await else {
        backend.skip_arm(&format!("cli_workers_{mode}"));
        return;
    };
    // A tenancy app reads its registry's orgs.
    if mode == "tenancy" || mode == "tenant_jobs" {
        let pool = rustango::sql::Pool::connect(&url).await.unwrap();
        rustango::testkit::matrix::fresh_table::<rustango::core::tenant::Org>(&pool).await;
        pool.close().await;
    }
    if mode == "tenant_jobs" {
        let mut run = Run::start(&url, mode, tempfile::tempdir().unwrap(), None);
        tokio::time::sleep(Duration::from_secs(2)).await;
        if let Ok(Some(s)) = run.child.try_wait() {
            panic!("run-workers exited with {s}: {}", run.stderr());
        }
        let status = run.sigterm_and_exit().await;
        assert_eq!(status.code(), Some(0), "{}", run.stderr());
        assert_eq!(run.log(), "hook\n");
    } else {
        workers_run_and_stop(&url, mode).await;
    }
}

/// An engine v2 project with one table, for the wait cases.
fn v2_project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let file = serde_json::json!({"engine": 2, "format": 1, "id": "0001_t", "app": "project",
        "parents": [], "target": "tenant", "operations": [{"op": "create_table", "v": 1,
        "table": {"name": "cw_t", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
    std::fs::write(dir.join("0001_t.json"), file.to_string()).unwrap();
    tmp
}

/// The workers hold while the database is behind, apply nothing, and
/// start once another process has migrated.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_waits_for_migrations_and_never_applies_them() {
    let (url, _db) = url(rustango::testkit::matrix::Backend::Sqlite)
        .await
        .unwrap();
    dispatch_ping(&url).await;
    let project = v2_project();
    let dir = project.path().join("migrations");
    let mut run = Run::start(&url, "wait", tempfile::tempdir().unwrap(), Some(&dir));
    tokio::time::sleep(Duration::from_secs(3)).await;
    if let Ok(Some(s)) = run.child.try_wait() {
        panic!("run-workers exited with {s}: {}", run.stderr());
    }
    assert_eq!(
        run.log(),
        "",
        "the workers started on a database that is behind"
    );
    let mut apply = Run::start(&url, "apply", tempfile::tempdir().unwrap(), Some(&dir));
    assert_eq!(apply.exit().await.code(), Some(0), "{}", apply.stderr());
    until("the workers to start", async || {
        run.log().contains("job-ran").then_some(())
    })
    .await;
    assert_eq!(
        run.sigterm_and_exit().await.code(),
        Some(0),
        "{}",
        run.stderr()
    );
}

/// Without a ledger there is nothing to wait on: refused, and
/// `[migrate] boot = "off"` is the way out (the other cases use it).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_refuses_an_engine_v1_project() {
    let (url, _db) = url(rustango::testkit::matrix::Backend::Sqlite)
        .await
        .unwrap();
    let empty = tempfile::tempdir().unwrap();
    let mut run = Run::start(&url, "v1", tempfile::tempdir().unwrap(), Some(empty.path()));
    let status = run.exit().await;
    assert_eq!(status.code(), Some(3), "{}", run.stderr());
    assert!(run.stderr().contains("engine v2"), "{}", run.stderr());
}

/// A binary that registered no queue and no scheduler has nothing to run.
#[tokio::test]
async fn nothing_to_run_is_an_error() {
    let err = Cli::new()
        .run_with_args(vec!["run-workers".into()])
        .await
        .expect_err("nothing to run");
    assert!(
        err.downcast_ref::<rustango::manage::WorkersError>()
            .is_some(),
        "{err}"
    );
    let err = Cli::new()
        .run_with_args(vec!["run-workers".into(), "--bind".into()])
        .await
        .expect_err("run-workers takes no flags");
    assert!(err.to_string().contains("unknown argument"), "{err}");
}

macro_rules! cases {
    ($($feature:literal, $variant:ident, $single:ident, $tenancy:ident, $tenant_jobs:ident;)*) => {$(
        #[cfg(feature = $feature)]
        #[tokio::test]
        async fn $single() {
            case(rustango::testkit::matrix::Backend::$variant, "single").await;
        }

        #[cfg(all(feature = $feature, feature = "tenancy"))]
        #[tokio::test]
        async fn $tenancy() {
            case(rustango::testkit::matrix::Backend::$variant, "tenancy").await;
        }

        #[cfg(all(feature = $feature, feature = "tenancy"))]
        #[tokio::test]
        async fn $tenant_jobs() {
            case(rustango::testkit::matrix::Backend::$variant, "tenant_jobs").await;
        }
    )*};
}

cases! {
    "sqlite", Sqlite, sqlite_single, sqlite_tenancy, sqlite_tenant_jobs;
    "postgres", Postgres, postgres_single, postgres_tenancy, postgres_tenant_jobs;
    "mysql", MySql, mysql_single, mysql_tenancy, mysql_tenant_jobs;
}
