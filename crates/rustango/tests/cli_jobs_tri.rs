//! `Cli::jobs` (single-database) or `Cli::tenant_jobs` (tenancy) and
//! `Cli::mailer` on a real `runserver`, on each backend: handlers get the
//! queue and the one mailer, a dispatch runs and mails, and SIGTERM stops
//! the queue after the drain and before `on_shutdown`. The server runs as a child process,
//! so the signal reaches it alone.

#![cfg(all(
    unix,
    feature = "manage",
    feature = "jobs-postgres",
    feature = "email",
    feature = "testkit"
))]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::{routing::get, Extension, Router};
use rustango::email::{BoxedMailer, Email, FileMailer};
#[cfg(feature = "tenancy")]
use rustango::jobs::TenantJobs;
use rustango::jobs::{
    DatabaseJobQueue, Job, JobCtx, JobError, JobQueue, JobRegistry, JobSink, JobsInit,
};
use rustango::manage::Cli;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const CHILD: &str = "RUSTANGO_TEST_CLI_JOBS_CHILD";
const OUT: &str = "RUSTANGO_TEST_CLI_JOBS_OUT";

#[derive(Serialize, Deserialize)]
struct Welcome {
    to: String,
}

impl Job for Welcome {
    const NAME: &'static str = "cli_jobs:welcome";
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

/// The database queue, logging its `shutdown` so the order can be read.
struct Logged {
    queue: DatabaseJobQueue,
    log: PathBuf,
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
    }
    async fn shutdown(&self) {
        self.queue.shutdown().await;
        append(&self.log, "queue-stopped");
    }
    async fn pending_count(&self) -> usize {
        self.queue.pending_count().await
    }
}

static GIVEN: OnceLock<BoxedMailer> = OnceLock::new();
static SEEN: OnceLock<BoxedMailer> = OnceLock::new();

async fn build(init: JobsInit, log: PathBuf) -> Result<Logged, rustango::jobs::JobsInitError> {
    let mailer = init.mailer().cloned().expect("the queue gets the mailer");
    let _ = SEEN.set(mailer.clone());
    DatabaseJobQueue::ensure_table(init.pool()).await?;
    let queue = DatabaseJobQueue::new(init.pool().clone())
        .queue_name("cli_jobs_tri")
        .poll_interval(Duration::from_millis(50));
    queue
        .register_with(move |job: Welcome, _ctx: JobCtx| {
            let mailer = mailer.clone();
            async move {
                Email::new()
                    .from("app@example.com")
                    .to(job.to)
                    .subject("Welcome")
                    .body("hello")
                    .send(&*mailer)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))
            }
        })
        .await;
    Ok(Logged { queue, log })
}

/// The server the cases below start: `CHILD` is `single` or `tenancy`.
/// Tenancy hands handlers `Extension<TenantJobs>`: `Cli::jobs` is refused there.
#[tokio::test]
#[ignore = "started by the cases below as a child process"]
async fn child() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    let out = PathBuf::from(std::env::var(OUT).unwrap());
    let log = out.join("log");
    let mailer: BoxedMailer = Arc::new(FileMailer::new(out.join("mail")));
    let _ = GIVEN.set(mailer.clone());
    let tenancy = mode == "tenancy";
    let routes = Router::new();
    #[cfg(feature = "tenancy")]
    let routes = routes.route(
        "/tenant-jobs",
        get(|Extension(_): Extension<TenantJobs>| async { "present" }),
    );
    let routes = routes
        .route(
            "/send",
            get(|Extension(q): Extension<Arc<Logged>>| async move {
                q.dispatch(&Welcome {
                    to: "ada@example.com".into(),
                })
                .await
                .map(|()| "queued")
                .map_err(|e| e.to_string())
            }),
        )
        .route(
            "/same",
            get(move |Extension(m): Extension<BoxedMailer>| async move {
                let one = Arc::ptr_eq(&m, GIVEN.get().unwrap())
                    && SEEN.get().map_or(tenancy, |s| Arc::ptr_eq(&m, s));
                if one {
                    "same"
                } else {
                    "other"
                }
            }),
        );
    let queue_log = log.clone();
    let cli = Cli::new()
        .migrate_on_boot(false)
        .mailer(mailer)
        .on_shutdown(move || async move { append(&log, "hook") });
    #[cfg(feature = "tenancy")]
    let cli = if tenancy {
        cli.tenancy()
            .tenant_jobs(TenantJobs::new())
            .unresolved_tenant(routes)
    } else {
        cli.jobs(move |init| build(init, queue_log)).api(routes)
    };
    #[cfg(not(feature = "tenancy"))]
    let cli = cli.jobs(move |init| build(init, queue_log)).api(routes);
    if let Err(e) = cli.run_with_args(vec!["runserver".into()]).await {
        eprintln!("{e}");
        std::process::exit(3);
    }
}

/// Status and body of `GET path`, or `None` while nothing listens.
async fn get_path(port: u16, path: &str) -> Option<(u16, String)> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
    Some((status, body))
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

async fn serve_and_stop(url: &str, mode: &str) {
    let out = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let err = out.path().join("stderr");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child", "--nocapture"])
        .env(CHILD, mode)
        .env(OUT, out.path())
        .env("DATABASE_URL", url)
        .env("RUSTANGO_BIND", format!("127.0.0.1:{port}"))
        .env("RUSTANGO_ENV", "dev")
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&err).unwrap())
        .spawn()
        .unwrap();
    let stderr = || std::fs::read_to_string(&err).unwrap_or_default();
    let same = until("the server", async || {
        if let Ok(Some(s)) = child.try_wait() {
            panic!("the server exited with {s}: {}", stderr());
        }
        get_path(port, "/same").await
    })
    .await;
    assert_eq!(same, (200, "same".into()), "{}", stderr());
    if mode == "tenancy" {
        let seen = get_path(port, "/tenant-jobs").await;
        assert_eq!(seen, Some((200, "present".into())), "{}", stderr());
    } else {
        let sent = get_path(port, "/send").await;
        assert_eq!(sent, Some((200, "queued".into())), "{}", stderr());
        let mail = out.path().join("mail");
        until("the job's mail", async || {
            std::fs::read_dir(&mail).ok()?.next().map(|_| ())
        })
        .await;
    }
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = until("the server to stop", async || child.try_wait().unwrap()).await;
    assert_eq!(status.code(), Some(0), "{}", stderr());
    let log = std::fs::read_to_string(out.path().join("log")).unwrap();
    let want = if mode == "tenancy" {
        "hook\n"
    } else {
        "queue-stopped\nhook\n"
    };
    assert_eq!(log, want, "the queue stops before on_shutdown");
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
        backend.skip_arm(&format!("cli_jobs_{mode}"));
        return;
    };
    // A tenancy server resolves hosts against an empty registry.
    #[cfg(feature = "tenancy")]
    if mode == "tenancy" {
        let pool = rustango::sql::Pool::connect(&url).await.unwrap();
        // Another suite's hosts reference the orgs table: drop them first.
        use rustango::core::Model as _;
        rustango::testkit::matrix::drop_table(&pool, rustango::tenancy::OrgHost::SCHEMA.table)
            .await;
        rustango::testkit::matrix::fresh_table::<rustango::core::tenant::Org>(&pool).await;
        pool.close().await;
    }
    serve_and_stop(&url, mode).await;
}

macro_rules! cases {
    ($($feature:literal, $variant:ident, $single:ident, $tenancy:ident;)*) => {$(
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
    )*};
}

cases! {
    "sqlite", Sqlite, sqlite_single, sqlite_tenancy;
    "postgres", Postgres, postgres_single, postgres_tenancy;
    "mysql", MySql, mysql_single, mysql_tenancy;
}
