//! `[server] runtime`, `max_connections` and the two connection timeouts,
//! from a real `config/default.toml` to a real `runserver`, single-database
//! and tenancy. The server runs as a child process: its settings, pool size
//! and environment are process-wide.

#![cfg(all(
    unix,
    feature = "manage",
    feature = "config",
    feature = "sqlite",
    feature = "testkit"
))]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axum::{routing::get, Router};
use rustango::manage::Cli;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// The app the child runs: `single` or `tenancy`.
const APP: &str = "RUSTANGO_TEST_SERVE_SETTINGS_APP";
/// The command the child runs, `check --deploy` for example.
const ARGS: &str = "RUSTANGO_TEST_SERVE_SETTINGS_ARGS";

/// Two worker threads, so a pool splits from 2 × (2 + 1) = 6 connections on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "started by the cases below as a child process"]
async fn child() {
    let Ok(app) = std::env::var(APP) else {
        return;
    };
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    // Names the thread that ran the handler.
    let routes = Router::new().route(
        "/thread",
        get(|| async { std::thread::current().name().unwrap_or_default().to_owned() }),
    );
    let cli = Cli::new().migrate_on_boot(false).with_settings_from_env();
    #[cfg(feature = "tenancy")]
    let cli = if app == "tenancy" {
        cli.tenancy().unresolved_tenant(routes)
    } else {
        cli.api(routes)
    };
    #[cfg(not(feature = "tenancy"))]
    let cli = {
        assert_eq!(app, "single");
        cli.api(routes)
    };
    let args = std::env::var(ARGS).unwrap();
    let args = args.split(' ').map(str::to_owned).collect();
    if let Err(e) = cli.run_with_args(args).await {
        eprintln!("{e}");
        std::process::exit(3);
    }
}

/// A project folder with one settings file and an SQLite database.
struct Project {
    dir: tempfile::TempDir,
    app: &'static str,
}

impl Project {
    async fn new(app: &'static str, settings: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/default.toml"), settings).unwrap();
        let project = Self { dir, app };
        // A tenancy server resolves hosts against an empty registry.
        #[cfg(feature = "tenancy")]
        if app == "tenancy" {
            let pool = rustango::sql::Pool::connect(&project.url()).await.unwrap();
            rustango::testkit::matrix::fresh_table::<rustango::core::tenant::Org>(&pool).await;
            pool.close().await;
        }
        project
    }

    fn url(&self) -> String {
        format!("sqlite:{}?mode=rwc", self.path("app.db").display())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, args: &str, env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", "child", "--nocapture"])
            .current_dir(self.dir.path())
            .env(APP, self.app)
            .env(ARGS, args)
            .env("DATABASE_URL", self.url())
            .env("RUSTANGO_ENV", "dev");
        for name in [
            "RUSTANGO_SERVE_RUNTIME",
            "RUSTANGO_MAX_CONNECTIONS",
            "RUSTANGO_HEADER_READ_TIMEOUT_SECS",
            "RUSTANGO_KEEP_ALIVE_TIMEOUT_SECS",
            "RUSTANGO_DB_MAX_CONNECTIONS",
        ] {
            cmd.env_remove(name);
        }
        cmd.envs(env.iter().copied());
        cmd
    }

    async fn serve(self, env: &[(&str, &str)]) -> Server {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = self
            .run("runserver", env)
            .env("RUSTANGO_BIND", format!("127.0.0.1:{port}"))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.path("log")).unwrap())
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            port,
            project: self,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            if let Some(status) = server.child.try_wait().unwrap() {
                panic!("the server exited with {status}: {}", server.log());
            }
            assert!(Instant::now() < deadline, "no server: {}", server.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server
    }
}

struct Server {
    child: std::process::Child,
    port: u16,
    project: Project,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn log(&self) -> String {
        std::fs::read_to_string(self.project.path("log")).unwrap()
    }

    async fn connect(&self) -> TcpStream {
        TcpStream::connect(("127.0.0.1", self.port)).await.unwrap()
    }

    /// The thread that ran the handler.
    async fn thread(&self) -> String {
        let mut client = self.connect().await;
        ask(&mut client, "Connection: close\r\n").await;
        let answer = until_closed(&mut client).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        answer.split("\r\n\r\n").nth(1).unwrap().to_owned()
    }

    /// How often the start warned about a pool it cannot split.
    fn pool_warnings(&self) -> usize {
        self.log().matches("needs a bigger database pool").count()
    }
}

async fn ask(client: &mut TcpStream, headers: &str) {
    let request = format!("GET /thread HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}\r\n");
    client.write_all(request.as_bytes()).await.unwrap();
}

/// All the server sends until it closes. Every limit under test is far below 20 s,
/// every default of a timeout is above.
async fn until_closed(client: &mut TcpStream) -> String {
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), client.read_to_end(&mut got))
        .await
        .expect("the server did not close the connection")
        .unwrap();
    String::from_utf8_lossy(&got).into_owned()
}

const APPS: &[&str] = if cfg!(feature = "tenancy") {
    &["single", "tenancy"]
} else {
    &["single"]
};

/// One line in the file switches the mode, and removing it switches back.
/// A pool the cores cannot split is one warning, with the size to set.
#[tokio::test]
async fn the_runtime_and_its_pool_come_from_the_settings_file() {
    for app in APPS {
        let small = "[server]\nruntime = \"per-core\"\n[database]\npool_max_size = 5\n";
        let server = Project::new(app, small).await.serve(&[]).await;
        let thread = server.thread().await;
        assert!(thread.starts_with("rustango-core-"), "{app}: {thread}");
        let log = server.log();
        assert!(log.contains("serving on the per-core runtime"), "{log}");
        assert_eq!(server.pool_warnings(), 1, "{app}: {log}");
        for part in ["5 connections", "2 cores", "at least 6"] {
            assert!(log.contains(part), "{app}: {part}: {log}");
        }

        let big = small.replace("= 5", "= 6");
        let server = Project::new(app, &big).await.serve(&[]).await;
        assert!(server.thread().await.starts_with("rustango-core-"));
        assert!(server.log().contains("serving on the per-core runtime"));
        assert_eq!(server.pool_warnings(), 0, "{app}: {}", server.log());

        let back = small.replace("runtime", "# runtime");
        let server = Project::new(app, &back).await.serve(&[]).await;
        let thread = server.thread().await;
        assert!(!thread.starts_with("rustango-core-"), "{app}: {thread}");
        assert!(server.log().contains("serving on the shared runtime"));
        assert_eq!(server.pool_warnings(), 0, "{app}: {}", server.log());
    }
}

/// The variable beats the file, in both directions.
#[tokio::test]
async fn the_environment_beats_the_runtime_in_the_file() {
    for (file, env) in [("per-core", "shared"), ("shared", "per-core")] {
        let settings = format!("[server]\nruntime = \"{file}\"\n");
        let project = Project::new("single", &settings).await;
        let server = project.serve(&[("RUSTANGO_SERVE_RUNTIME", env)]).await;
        let on_core = server.thread().await.starts_with("rustango-core-");
        assert_eq!(on_core, env == "per-core", "{file} in the file, {env} set");
    }
}

/// A typo stops the start, before the database is opened.
#[tokio::test]
async fn a_typo_in_the_file_stops_the_start() {
    let project = Project::new("single", "[server]\nruntime = \"percore\"\n").await;
    // A start that gets past the typo must end too.
    let env = [("RUSTANGO_BIND", "not-an-address")];
    let out = project.run("runserver", &env).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    assert!(said.contains("server.runtime"), "{said}");
    assert!(said.contains("`shared` or `per-core`"), "{said}");
    assert!(!project.path("app.db").exists());
}

/// The connection cap and both timeouts of the file hold in the server.
#[tokio::test]
async fn the_connection_limits_come_from_the_settings_file() {
    for app in APPS {
        let settings = "[server]\nmax_connections = 1\n\
                        header_read_timeout_secs = 2\nkeep_alive_timeout_secs = 1\n";
        let server = Project::new(app, settings).await.serve(&[]).await;
        // The probe that waited for the listener is gone first.
        server.thread().await;
        let mut silent = server.connect().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut second = server.connect().await;
        ask(&mut second, "").await;
        let early = tokio::time::timeout(Duration::from_millis(500), second.readable()).await;
        assert!(early.is_err(), "{app}: a second client got in");
        // `header_read_timeout_secs` ends the silent one, which lets the second in.
        assert_eq!(until_closed(&mut silent).await, "");
        // It asked for no close: `keep_alive_timeout_secs` ends it.
        let answer = until_closed(&mut second).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{app}: {answer}");
    }
}

/// `check --deploy` says before the deploy what the start would warn about.
#[tokio::test]
async fn check_deploy_reports_a_small_pool() {
    let check = async |settings: &str, env: &[(&str, &str)]| {
        let project = Project::new("single", settings).await;
        let out = project.run("check --deploy", env).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(said.contains("database reachable"), "{said}");
        said
    };
    let small = "[server]\nruntime = \"per-core\"\n[database]\npool_max_size = 5\n";
    let said = check(small, &[]).await;
    assert!(said.contains("needs a bigger database pool"), "{said}");
    assert!(said.contains("at least 6"), "{said}");
    for (settings, env) in [
        (small.replace("= 5", "= 6"), &[][..]),
        (small.to_owned(), &[("RUSTANGO_SERVE_RUNTIME", "shared")]),
    ] {
        let said = check(&settings, env).await;
        assert!(!said.contains("needs a bigger database pool"), "{said}");
    }
}
