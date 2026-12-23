//! `run-workers` as a child process, single-database (`Cli::jobs`) and
//! tenancy (`Cli::tenant_jobs`), on each backend: the queue runs a job and
//! the scheduler ticks with no listener, migrations are waited for and
//! never applied, the registry is never written, and SIGTERM stops the
//! scheduler, then the queue, then runs `on_shutdown`.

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
    DatabaseJobQueue, Job, JobCtx, JobError, JobQueue, JobRegistry, JobSink, JobsInit,
};
use rustango::manage::Cli;
use rustango::scheduler::Scheduler;
use serde::{Deserialize, Serialize};

const CHILD: &str = "RUSTANGO_TEST_CLI_WORKERS_CHILD";
const OUT: &str = "RUSTANGO_TEST_CLI_WORKERS_OUT";
const DIR: &str = "RUSTANGO_TEST_CLI_WORKERS_DIR";
const QUEUE: &str = "cli_workers_tri";
/// Mode `tenancy_cache`: the shared cache's database and table.
const CACHE: &str = "RUSTANGO_TEST_CLI_WORKERS_CACHE";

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
        // Slow, so a scheduler still ticking would show between the two lines.
        append(&self.log, "queue-stopping");
        tokio::time::sleep(Duration::from_millis(400)).await;
        self.queue.shutdown().await;
        append(&self.log, "queue-stopped");
    }
    async fn pending_count(&self) -> usize {
        self.queue.pending_count().await
    }
}

/// The single-database scheduler: a `tick` line every 100 ms.
fn tick_every(log: PathBuf) -> impl FnOnce(&JobsInit) -> Scheduler + Send + 'static {
    move |_init| {
        let s = Scheduler::new();
        s.every("tick", Duration::from_millis(100), move || {
            let log = log.clone();
            async move { append(&log, "tick") }
        });
        s
    }
}

/// `Cli::tenant_jobs` with one job that logs `tenant-job-ran`.
#[cfg(feature = "tenancy")]
async fn with_tenant_jobs(cli: Cli, log: PathBuf) -> Cli {
    let jobs = rustango::jobs::TenantJobs::new()
        .idle_poll_max(Duration::from_millis(300))
        .shutdown_grace(Duration::from_secs(1));
    jobs.register_with(move |_: Ping, _ctx: JobCtx| {
        let ran = log.clone();
        async move {
            append(&ran, "tenant-job-ran");
            Ok(())
        }
    })
    .await;
    cli.tenant_jobs(jobs)
}

/// `Cli::tenant_tasks` with one pass over the tenants: `task <slug> <queued jobs>` each.
/// A worker's bus on the registry sends nothing.
#[cfg(all(feature = "tenancy", feature = "sse"))]
async fn publish_in_the_registry(log: &Path) {
    use rustango::http::sse::BusError;
    match registry_bus().await.publish(&1, &1).await {
        Err(BusError::InRegistry) => append(log, "event refused"),
        other => append(log, &format!("event: {other:?}")),
    }
}

#[cfg(all(feature = "tenancy", feature = "sse"))]
async fn registry_bus() -> rustango::http::sse::ClusterEventBus<i64, i64> {
    use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope};
    let secret = rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![1; 32]);
    let channel = EventChannel::new(EventScope::global("app"), "all", &secret);
    let url = std::env::var("DATABASE_URL").unwrap();
    let registry = rustango::sql::Pool::connect(&url).await.unwrap();
    ClusterEventBus::table(&registry, channel).unwrap()
}

#[cfg(feature = "tenancy")]
fn with_tenant_task(cli: Cli, log: PathBuf, workers: bool) -> Cli {
    cli.tenant_tasks(move |pools| async move {
        tokio::spawn(async move {
            let log = &log;
            pools
                .for_each_tenant(|org, pool| async move {
                    if std::env::var(CHILD).as_deref() == Ok("tenancy_wait")
                        && !snapshot(&pool).await.iter().any(|l| l.contains("cw_t"))
                    {
                        append(log, "task before the migration");
                    }
                    let queue = rustango::jobs::pg::PgJobQueue::with_workers(pool, 0);
                    append(
                        log,
                        &format!("task {} {}", org.slug, queue.pending_count().await),
                    );
                    Ok::<_, std::convert::Infallible>(())
                })
                .await
                .expect("the tenant list");
            if workers {
                #[cfg(feature = "sse")]
                publish_in_the_registry(log).await;
            }
            append(log, "task done");
        });
        Ok(())
    })
}

/// What the cases below start: `CHILD` is `single`, `probed`, `tenancy`, `wait`,
/// `tenancy_wait`, `tenancy_cache`, `tenancy_events`, `v1` (all `run-workers`), `tenancy_serve`
/// (`runserver` with a tenant task only), or `apply` / `tenancy_apply` (`dbmigrate apply`).
#[tokio::test]
#[ignore = "started by the cases below as a child process"]
async fn child() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    let out = PathBuf::from(std::env::var(OUT).unwrap());
    let log = out.join("log");
    let dir = std::env::var_os(DIR).map(PathBuf::from);
    #[cfg(feature = "cache")]
    if let Ok(cache) = std::env::var(CACHE) {
        let (table, url) = cache.split_once('@').unwrap();
        let pool = rustango::sql::Pool::connect(url).await.unwrap();
        let cache = rustango::cache::DatabaseCache::new(pool, table);
        assert!(rustango::cache::configure_shared(std::sync::Arc::new(
            cache
        )));
    }
    #[cfg(all(feature = "tenancy", feature = "sse"))]
    let _bus = if mode == "tenancy_events" {
        Some(registry_bus().await)
    } else {
        None
    };
    let mut cli = Cli::new();
    if let Some(dir) = dir {
        cli = cli.migrations_dir(dir);
    }
    let applies = mode.ends_with("apply");
    // The cases that start migrated skip the wait.
    if !matches!(
        mode.as_str(),
        "wait" | "tenancy_wait" | "v1" | "apply" | "tenancy_apply"
    ) {
        cli = cli.migrate_on_boot(false);
    }
    if mode.starts_with("tenancy") {
        cli = cli.tenancy();
    }
    let serves = mode == "tenancy_serve";
    if mode.starts_with("tenancy") && !applies {
        #[cfg(feature = "tenancy")]
        {
            if !serves {
                cli = with_tenant_jobs(cli, log.clone()).await;
            }
            cli = with_tenant_task(cli, log.clone(), !serves);
        }
        #[cfg(not(feature = "tenancy"))]
        unreachable!("the tenancy modes are started only under the tenancy feature");
    } else if !applies {
        let queue_log = log.clone();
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
            .scheduler(tick_every(log.clone()));
    }
    let hook = log.clone();
    let cli = cli.on_shutdown(move || async move { append(&hook, "hook") });
    let args = if applies {
        vec!["dbmigrate".to_owned(), "apply".to_owned()]
    } else if serves {
        vec!["runserver".to_owned()]
    } else {
        vec!["run-workers".to_owned()]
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
    /// `RUSTANGO_PROBE_ADDR`'s port; mode `single` gets no such variable.
    probes: u16,
    err: PathBuf,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Run {
    fn start(url: &str, mode: &str, out: tempfile::TempDir, dir: Option<&Path>) -> Self {
        Self::start_probing(url, mode, out, dir, free_port())
    }

    /// Tenant workers with a shared `DatabaseCache` on `table` at `cache_url`.
    #[cfg(all(feature = "tenancy", feature = "cache"))]
    fn with_cache(registry_url: &str, cache_url: &str, table: &str) -> Self {
        let cache = format!("{table}@{cache_url}");
        let out = tempfile::tempdir().unwrap();
        Self::spawn(
            registry_url,
            "tenancy_cache",
            out,
            None,
            free_port(),
            Some(cache),
        )
    }

    fn start_probing(
        url: &str,
        mode: &str,
        out: tempfile::TempDir,
        dir: Option<&Path>,
        probes: u16,
    ) -> Self {
        Self::spawn(url, mode, out, dir, probes, None)
    }

    fn spawn(
        url: &str,
        mode: &str,
        out: tempfile::TempDir,
        dir: Option<&Path>,
        probes: u16,
        cache: Option<String>,
    ) -> Self {
        let port = free_port();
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
        if let Some(cache) = cache {
            cmd.env(CACHE, cache);
        }
        if mode != "single" {
            cmd.env("RUSTANGO_PROBE_ADDR", format!("127.0.0.1:{probes}"));
        }
        // Schema tenants: the child derives the fixture's tenant logins.
        #[cfg(all(feature = "postgres", feature = "tenancy"))]
        {
            use base64::Engine as _;
            let secret = base64::engine::general_purpose::STANDARD
                .encode(rustango::testkit::two_tenants::ROLE_SECRET);
            cmd.env("RUSTANGO_TENANT_ROLE_SECRET", secret);
        }
        Self {
            child: cmd.spawn().unwrap(),
            out,
            port,
            probes,
            err,
        }
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap_or_default()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.out.path().join("log")).unwrap_or_default()
    }

    /// The status `path` answers on the probe port; `None`: nothing listens.
    async fn probe(&self, path: &str) -> Option<u16> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", self.probes))
            .await
            .ok()?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.ok()?;
        let mut reply = String::new();
        s.read_to_string(&mut reply).await.ok()?;
        reply.split(' ').nth(1)?.parse().ok()
    }

    /// Up but not ready: what a pod that waits for migrations must answer.
    #[cfg(any(feature = "sqlite", feature = "tenancy"))]
    async fn assert_waiting(&self) {
        until("the probes to listen", async || self.probe("/health").await).await;
        assert_eq!(self.probe("/health").await, Some(200), "{}", self.stderr());
        assert_eq!(self.probe("/ready").await, Some(503), "{}", self.stderr());
    }

    #[cfg(any(feature = "sqlite", feature = "tenancy"))]
    async fn until_ready(&self) {
        until("/ready to answer 200", async || {
            (self.probe("/ready").await == Some(200)).then_some(())
        })
        .await;
        assert_eq!(self.probe("/health").await, Some(200));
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
    assert_eq!(
        run.probe("/health").await,
        None,
        "probes are off by default"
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
    let lines = log.lines().collect::<Vec<_>>();
    let stopping = lines.iter().position(|l| *l == "queue-stopping").unwrap();
    assert!(
        !lines[stopping..].contains(&"tick"),
        "the scheduler stops before the queue: {log}"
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

async fn case(backend: rustango::testkit::matrix::Backend) {
    let Some((url, _dir)) = url(backend).await else {
        backend.skip_arm("cli_workers_single");
        return;
    };
    workers_run_and_stop(&url, "single").await;
}

/// A registry's tables, their row counts and (Postgres) their grants.
#[cfg(feature = "tenancy")]
async fn snapshot(pool: &rustango::sql::Pool) -> Vec<String> {
    use rustango::sql::{sqlx, Pool};
    let (tables, quote): (Vec<String>, fn(&str) -> String) = match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => (
            sqlx::query_scalar(
                "SELECT format('%I.%I', table_schema, table_name) FROM information_schema.tables \
                 WHERE table_schema NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
            )
            .fetch_all(p)
            .await
            .unwrap(),
            |t| t.to_owned(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => (
            sqlx::query_scalar(
                "SELECT CAST(table_name AS CHAR) FROM information_schema.tables \
                 WHERE table_schema = DATABASE() ORDER BY 1",
            )
            .fetch_all(p)
            .await
            .unwrap(),
            |t| format!("`{t}`"),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => (
            sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY 1",
            )
            .fetch_all(p)
            .await
            .unwrap(),
            |t| format!("\"{t}\""),
        ),
        #[allow(unreachable_patterns)]
        _ => unreachable!("a backend this test build lacks"),
    };
    let mut out = Vec::new();
    for t in &tables {
        let sql = format!("SELECT COUNT(*) FROM {}", quote(t));
        let n: i64 = match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                .fetch_one(p)
                .await
                .unwrap(),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                .fetch_one(p)
                .await
                .unwrap(),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                .fetch_one(p)
                .await
                .unwrap(),
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        };
        out.push(format!("{t}: {n} rows"));
    }
    #[cfg(feature = "postgres")]
    if let Pool::Postgres(p) = pool {
        let grants: Vec<String> = sqlx::query_scalar(
            "SELECT 'db ' || coalesce(datacl::text, '') FROM pg_database \
               WHERE datname = current_database() \
             UNION ALL SELECT 'ns ' || nspname || ' ' || coalesce(nspacl::text, '') \
               FROM pg_namespace WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
             UNION ALL SELECT 'rel ' || relname || ' ' || coalesce(relacl::text, '') \
               FROM pg_class WHERE relkind = 'r' AND relnamespace IN \
               (SELECT oid FROM pg_namespace WHERE nspname NOT IN ('pg_catalog', 'information_schema')) \
             ORDER BY 1",
        )
        .fetch_all(p)
        .await
        .unwrap();
        out.extend(grants);
    }
    out
}

/// Workers over a tenancy registry: a tenant's job runs, nothing listens, and the registry (tables, rows, grants) is
/// exactly as it was.
#[cfg(feature = "tenancy")]
async fn tenancy_workers<DB: rustango::tenancy::TenantDb>(
    tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
) {
    use rustango::jobs::pg::PgJobQueue;
    use rustango::testkit::two_tenants::Side;
    PgJobQueue::with_workers(tt.pool(Side::A).await.unwrap(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&Ping)
        .await
        .unwrap();
    let registry = tt.registry();
    // Make a REVOKE on the registry visible: PUBLIC may open temp tables there.
    #[cfg(feature = "postgres")]
    if let rustango::sql::Pool::Postgres(p) = &registry {
        let _ = rustango::sql::sqlx::query(
            "DO $$ BEGIN EXECUTE format('GRANT TEMPORARY ON DATABASE %I TO PUBLIC', \
             current_database()); END $$",
        )
        .execute(p)
        .await;
    }
    // Schema tenants live in the registry database; their rows are the workers' to write.
    let tenant_schemas: Vec<String> = [Side::A, Side::B]
        .iter()
        .filter_map(|&s| tt.org(s).schema_name.as_ref().map(|n| format!("{n}.")))
        .collect();
    let registry_only = |snap: Vec<String>| -> Vec<String> {
        snap.into_iter()
            .filter(|l| !tenant_schemas.iter().any(|p| l.starts_with(p.as_str())))
            .collect()
    };
    // The server hands its task the tenants' own pools: only A has a job queued.
    let mut server = Run::start(
        tt.registry_url(),
        "tenancy_serve",
        tempfile::tempdir().unwrap(),
        None,
    );
    until("the server's tenant task", async || {
        if let Ok(Some(s)) = server.child.try_wait() {
            panic!("runserver exited with {s}: {}", server.stderr());
        }
        server.log().contains("task done").then_some(())
    })
    .await;
    let (a, b) = (&tt.org(Side::A).slug, &tt.org(Side::B).slug);
    assert_eq!(server.log(), format!("task {a} 1\ntask {b} 0\ntask done\n"));
    assert_eq!(
        server.sigterm_and_exit().await.code(),
        Some(0),
        "{}",
        server.stderr()
    );
    let before = registry_only(snapshot(&registry).await);
    let mut run = Run::start(
        tt.registry_url(),
        "tenancy",
        tempfile::tempdir().unwrap(),
        None,
    );
    let started = tokio::time::timeout(
        Duration::from_secs(25),
        until("a tenant's job", async || {
            if let Ok(Some(s)) = run.child.try_wait() {
                panic!("run-workers exited with {s}: {}", run.stderr());
            }
            let log = run.log();
            (log.contains("tenant-job-ran") && log.contains("task done")).then_some(())
        }),
    )
    .await;
    assert!(
        started.is_ok(),
        "no tenant job or task ran: {}",
        run.stderr()
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", run.port))
            .await
            .is_err(),
        "run-workers listens on {}",
        run.port
    );
    run.until_ready().await;
    let status = run.sigterm_and_exit().await;
    assert_eq!(status.code(), Some(0), "{}", run.stderr());
    let log = run.log();
    assert_eq!(log.lines().last(), Some("hook"), "{log}");
    assert!(
        log.contains(&format!("task {b} 0")),
        "run-workers runs the tenant task too: {log}"
    );
    #[cfg(feature = "sse")]
    assert!(log.contains("event refused"), "{log}");
    assert_eq!(
        registry_only(snapshot(&registry).await),
        before,
        "run-workers wrote to the registry"
    );
}

/// A shared cache in the registry's database stops the boot, also through
/// another login name or a qualified table; one elsewhere does not.
#[cfg(all(feature = "tenancy", feature = "cache"))]
async fn registry_cache<DB: rustango::tenancy::TenantDb>(
    tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    schema: bool,
) {
    use rustango::testkit::two_tenants::Side;
    let registry = tt.registry_url();
    let org = tt.org(Side::A);
    // `rustango_cache` of the registry, then one of a tenant.
    let elsewhere = match &org.schema_name {
        Some(s) => (registry.to_owned(), format!("{s}.rustango_cache")),
        None => (
            org.database_url.clone().unwrap(),
            "rustango_cache".to_owned(),
        ),
    };
    let sep = if registry.contains('?') { '&' } else { '?' };
    let alias = if schema {
        format!("{registry}{sep}application_name=other")
    } else {
        registry.to_owned()
    };
    let mut run = Run::with_cache(registry, &alias, "rustango_cache");
    assert_eq!(run.exit().await.code(), Some(3), "{}", run.stderr());
    assert!(
        run.stderr().contains("the registry's database"),
        "{}",
        run.stderr()
    );
    let mut run = Run::with_cache(registry, &elsewhere.0, &elsewhere.1);
    run.until_ready().await;
    let status = run.sigterm_and_exit().await;
    assert_eq!(status.code(), Some(0), "{}", run.stderr());
}

/// An engine v2 project with one table, for the wait cases.
/// An event bus on the registry stops the boot.
#[cfg(all(feature = "tenancy", feature = "sse"))]
async fn registry_events<DB: rustango::tenancy::TenantDb>(
    tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
) {
    let out = tempfile::tempdir().unwrap();
    let mut run = Run::start(tt.registry_url(), "tenancy_events", out, None);
    assert_eq!(run.exit().await.code(), Some(3), "{}", run.stderr());
    let err = run.stderr();
    assert!(
        err.contains("`rustango_events` in the tenant registry"),
        "{err}"
    );
}

#[cfg(any(feature = "sqlite", feature = "tenancy"))]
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
    run.assert_waiting().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    if let Ok(Some(s)) = run.child.try_wait() {
        panic!("run-workers exited with {s}: {}", run.stderr());
    }
    run.assert_waiting().await;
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
    run.until_ready().await;
    assert_eq!(
        run.sigterm_and_exit().await.code(),
        Some(0),
        "{}",
        run.stderr()
    );
}

/// A taken probe port stops the boot, before anything runs.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_a_taken_probe_port_stops_the_boot() {
    let (url, _db) = url(rustango::testkit::matrix::Backend::Sqlite)
        .await
        .unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let out = tempfile::tempdir().unwrap();
    let mut run = Run::start_probing(&url, "probed", out, None, port);
    assert_eq!(run.exit().await.code(), Some(3), "{}", run.stderr());
    assert!(run.stderr().contains("--probe-addr"), "{}", run.stderr());
    assert_eq!(run.log(), "", "the workers started");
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
        matches!(
            err.downcast_ref::<rustango::manage::WorkersError>(),
            Some(rustango::manage::WorkersError::NothingToRun { .. })
        ),
        "{err}"
    );
    let err = Cli::new()
        .run_with_args(vec!["run-workers".into(), "--bind".into()])
        .await
        .expect_err("run-workers takes no flags");
    assert!(err.to_string().contains("unknown flag"), "{err}");
}

/// A `Cli::jobs` queue would live in the registry: refused on both verbs.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn jobs_under_tenancy_is_refused_on_both_verbs() {
    for verb in ["run-workers", "runserver"] {
        let err = Cli::new()
            .tenancy()
            .jobs(|_| async { Ok(rustango::jobs::InMemoryJobQueue::new()) })
            .run_with_args(vec![verb.into()])
            .await
            .expect_err("a queue in the registry");
        assert!(
            err.downcast_ref::<rustango::manage::JobsUnderTenancy>()
                .is_some(),
            "{verb}: {err}"
        );
    }
}

/// `Cli::scheduler` would hand the registry pool to the scheduler: refused too.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn scheduler_under_tenancy_is_refused_on_both_verbs() {
    for verb in ["run-workers", "runserver"] {
        let err = Cli::new()
            .tenancy()
            .scheduler(|_| Scheduler::new())
            .run_with_args(vec![verb.into()])
            .await
            .expect_err("a scheduler on the registry pool");
        assert!(
            err.downcast_ref::<rustango::manage::SchedulerUnderTenancy>()
                .is_some(),
            "{verb}: {err}"
        );
    }
}

/// A database of this test's own: a file for SQLite, a scratch one elsewhere.
#[cfg(feature = "tenancy")]
async fn scratch(
    backend: rustango::testkit::matrix::Backend,
    name: &str,
) -> Option<(
    String,
    Option<rustango::testkit::matrix::ScratchDb>,
    Option<tempfile::TempDir>,
)> {
    use rustango::testkit::matrix::{live_url, Backend, ScratchDb};
    let admin = match backend {
        Backend::Sqlite => {
            let (url, dir) = url(backend).await?;
            return Some((url, None, dir));
        }
        Backend::Postgres => live_url("DATABASE_URL", "postgres")?,
        _ => live_url("MYSQL_TEST_URL", "mysql")?,
    };
    let db = ScratchDb::create(&admin, name).await;
    Some((db.url().to_owned(), Some(db), None))
}

/// Tenancy: the workers hold while a tenant is behind, migrate nothing
/// (neither the tenant nor the registry), and start once another process
/// has migrated the fleet.
#[cfg(feature = "tenancy")]
async fn tenancy_wait(backend: rustango::testkit::matrix::Backend, name: &str) {
    use rustango::core::tenant::{BackendKind, StorageMode};
    use rustango::jobs::pg::PgJobQueue;
    let Some((registry_url, _reg_db, _reg_dir)) = scratch(backend, &format!("{name}_reg")).await
    else {
        backend.skip_arm(name);
        return;
    };
    // MariaDB refuses engine v2, which this project uses.
    let probe = rustango::sql::Pool::connect(&registry_url).await.unwrap();
    let unmet = rustango::testkit::matrix::Needs::EngineV2
        .unmet(&probe, name)
        .await;
    probe.close().await;
    if unmet {
        return;
    }
    let (tenant_url, _tenant_db, _tenant_dir) =
        scratch(backend, &format!("{name}_tenant")).await.unwrap();
    let kind = match backend {
        rustango::testkit::matrix::Backend::Sqlite => BackendKind::Sqlite,
        rustango::testkit::matrix::Backend::Postgres => BackendKind::Postgres,
        _ => BackendKind::MySql,
    };
    let project = v2_project();
    let dir = project.path().join("migrations");
    let apply = |url: &str| {
        Run::start(
            url,
            "tenancy_apply",
            tempfile::tempdir().unwrap(),
            Some(&dir),
        )
    };
    // The registry first, then a tenant that is behind.
    let mut first = apply(&registry_url);
    assert_eq!(first.exit().await.code(), Some(0), "{}", first.stderr());
    let pool = rustango::sql::Pool::connect(&registry_url).await.unwrap();
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = "waiting".into();
        o.display_name = "waiting".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = kind;
        o.database_url = Some(tenant_url.clone());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool).await.unwrap();
    let before = snapshot(&pool).await;
    let mut run = Run::start(
        &registry_url,
        "tenancy_wait",
        tempfile::tempdir().unwrap(),
        Some(&dir),
    );
    run.assert_waiting().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    if let Ok(Some(s)) = run.child.try_wait() {
        panic!("run-workers exited with {s}: {}", run.stderr());
    }
    run.assert_waiting().await;
    assert_eq!(snapshot(&pool).await, before, "the workers migrated");
    let tenant = rustango::sql::Pool::connect(&tenant_url).await.unwrap();
    assert!(
        !snapshot(&tenant).await.iter().any(|l| l.contains("cw_t")),
        "the workers migrated the tenant"
    );
    assert_eq!(
        run.log(),
        "",
        "the workers or the tenant task ran too early"
    );
    let mut second = apply(&registry_url);
    assert_eq!(second.exit().await.code(), Some(0), "{}", second.stderr());
    // Once the fleet is current, the workers start and run a tenant job.
    PgJobQueue::with_workers(tenant.clone(), 0)
        .allow_unregistered_dispatch()
        .dispatch(&Ping)
        .await
        .unwrap();
    until("the workers to start", async || {
        run.log().contains("tenant-job-ran").then_some(())
    })
    .await;
    run.until_ready().await;
    // Workers may start as soon as the last tenant is current, so the task
    // itself says whether its tenant was.
    until("the tenant task", async || {
        run.log().contains("task waiting").then_some(())
    })
    .await;
    assert!(!run.log().contains("before the migration"), "{}", run.log());
    assert_eq!(
        run.sigterm_and_exit().await.code(),
        Some(0),
        "{}",
        run.stderr()
    );
}

#[cfg(all(feature = "sqlite", feature = "tenancy"))]
#[tokio::test]
async fn sqlite_tenancy_waits_for_the_fleet() {
    tenancy_wait(rustango::testkit::matrix::Backend::Sqlite, "wait_sqlite").await;
}

#[cfg(all(feature = "postgres", feature = "tenancy"))]
#[tokio::test]
async fn postgres_tenancy_waits_for_the_fleet() {
    tenancy_wait(rustango::testkit::matrix::Backend::Postgres, "wait_pg").await;
}

#[cfg(all(feature = "mysql", feature = "tenancy"))]
#[tokio::test]
async fn mysql_tenancy_waits_for_the_fleet() {
    tenancy_wait(rustango::testkit::matrix::Backend::MySql, "wait_mysql").await;
}

macro_rules! cases {
    ($($feature:literal, $variant:ident, $single:ident;)*) => {$(
        #[cfg(feature = $feature)]
        #[tokio::test]
        async fn $single() {
            case(rustango::testkit::matrix::Backend::$variant).await;
        }
    )*};
}

cases! {
    "sqlite", Sqlite, sqlite_single;
    "postgres", Postgres, postgres_single;
    "mysql", MySql, mysql_single;
}

macro_rules! tenancy_cases {
    ($($feature:literal, $db:ty, $ctor:ident, $name:ident;)*) => {$(
        #[cfg(all(feature = $feature, feature = "tenancy"))]
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            let _guard = rustango::testkit::matrix::live_lock().lock().await;
            let Some(tt) = rustango::testkit::two_tenants::TwoTenants::<$db>::$ctor(stringify!($name))
                .await
                .expect("two-tenant fixture")
            else {
                return;
            };
            tenancy_workers(&tt).await;
            #[cfg(feature = "sse")]
            registry_events(&tt).await;
            #[cfg(feature = "cache")]
            registry_cache(&tt, stringify!($ctor) == "schema").await;
        }
    )*};
}

tenancy_cases! {
    "sqlite", rustango::sql::sqlx::Sqlite, database, sqlite_tenancy;
    "postgres", rustango::sql::sqlx::Postgres, database, postgres_tenancy;
    // Schema tenants: workers boot without the REVOKEs on `public`.
    "postgres", rustango::sql::sqlx::Postgres, schema, postgres_schema_tenancy;
    "mysql", rustango::sql::sqlx::MySql, database, mysql_tenancy;
}
