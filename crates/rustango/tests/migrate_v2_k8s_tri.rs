//! Backing test for `docs/deploying-kubernetes.md`.
//!
//! Engine v2 as Kubernetes runs it: replicas of the migration lab (this
//! test binary, run again as `lab_replica`) boot together, are killed or
//! stopped at a pause point mid-batch, and wait for a migrate Job, on every
//! backend. The `_failpoints` feature builds the pause point.
//!
//! The fixture's backfill sets `score = COALESCE(score, amount) + 10` one
//! row per batch, so a batch that ran twice leaves `amount + 20`.

#![cfg(all(
    unix,
    feature = "manage",
    feature = "config",
    feature = "tenancy",
    feature = "testkit",
    feature = "_failpoints",
    feature = "postgres",
    feature = "mysql",
    feature = "sqlite"
))]

use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustango::sql::{raw_execute_pool, raw_query_pool, Pool};

#[allow(dead_code)]
#[path = "../examples/migration_v2_lab.rs"]
mod lab;

#[path = "support/scratch_db.rs"]
mod scratch_db;

/// Set in a replica: its CLI arguments, one per line.
const LAB_ARGS: &str = "RUSTANGO_TEST_K8S_LAB_ARGS";

/// A replica: the lab's `main` on the arguments in [`LAB_ARGS`].
#[test]
#[ignore = "a lab replica the scenarios start"]
fn lab_replica() {
    let Ok(args) = std::env::var(LAB_ARGS) else {
        return;
    };
    let args: Vec<String> = args.lines().map(str::to_owned).collect();
    let _log = rustango::logging::Setup::new().install();
    // The fleet nests deep: a main-sized stack, as `#[rustango::main]` gives.
    let code = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(16 << 20)
                .build()
                .unwrap()
                .block_on(lab::lab(args))
        })
        .unwrap()
        .join()
        .unwrap();
    let n = (0..=u8::MAX)
        .find(|n| std::process::ExitCode::from(*n) == code)
        .unwrap_or(1);
    std::process::exit(i32::from(n));
}

const FIXTURES: [(&str, &str); 4] = [
    (
        "0001_initial",
        include_str!("fixtures/migration_v2_lab/migrations/0001_initial.json"),
    ),
    (
        "0002_expand",
        include_str!("fixtures/migration_v2_lab/migrations/0002_expand.json"),
    ),
    (
        "0003_backfill",
        include_str!("fixtures/migration_v2_lab/migrations/0003_backfill.json"),
    ),
    (
        "0004_contract",
        include_str!("fixtures/migration_v2_lab/migrations/0004_contract.json"),
    ),
];

const LEDGER: &str = "__rustango_migrations_v2";
const EVENTS: &str = "__rustango_migrations_v2_events";

/// Bounds a whole scenario.
const SCENARIO: Duration = Duration::from_secs(600);
/// Bounds one wait inside a scenario.
const WAIT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum B {
    Pg,
    My,
    Lite,
}

/// A database of the scenario's own, dropped with it.
struct Db {
    url: String,
    _guard: Option<scratch_db::ScratchDb>,
}

/// `None` skips the arm: its server's URL is unset (and not required).
async fn database(b: B, root: &Path, name: &str) -> Option<Db> {
    let admin = match b {
        B::Pg => rustango::testkit::matrix::live_url("DATABASE_URL", "postgres")?,
        B::My => rustango::testkit::matrix::live_url("MYSQL_TEST_URL", "mysql")?,
        B::Lite => {
            let file = root.join(format!("{name}.db"));
            return Some(Db {
                url: format!("sqlite://{}?mode=rwc", file.display()),
                _guard: None,
            });
        }
    };
    let db = scratch_db::ScratchDb::create(&admin, &format!("k8s_{name}")).await;
    Some(Db {
        url: db.url().to_owned(),
        _guard: Some(db),
    })
}

/// A project directory the replicas run in, and its database.
struct Work {
    root: tempfile::TempDir,
    url: String,
    tenancy: bool,
    pause: Option<String>,
    dbs: Vec<Db>,
}

impl Work {
    fn dir(&self) -> PathBuf {
        self.root.path().join("migrations")
    }

    fn marker(&self) -> PathBuf {
        self.root.path().join("paused")
    }

    fn put(&self, ids: &[&str]) {
        std::fs::create_dir_all(self.dir()).unwrap();
        for (id, text) in FIXTURES.iter().filter(|(id, _)| ids.contains(id)) {
            std::fs::write(self.dir().join(format!("{id}.json")), text).unwrap();
        }
    }

    /// `config/default.toml`, as a deploy ships it.
    fn config(&self, toml: &str) {
        let dir = self.root.path().join("config");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("default.toml"), toml).unwrap();
    }

    fn spawn(&self, args: &[&str]) -> Proc {
        let port = free_port();
        let n = std::fs::read_dir(self.root.path()).unwrap().count();
        let log = self.root.path().join(format!("{}-{n}.log", args.join("-")));
        let out = std::fs::File::create(&log).unwrap();
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--ignored", "--exact", "lab_replica", "--nocapture"])
            .current_dir(self.root.path())
            .env(LAB_ARGS, args.join("\n"))
            .env("DATABASE_URL", &self.url)
            .env("RUSTANGO_BIND", format!("127.0.0.1:{port}"))
            .env("RUSTANGO_ENV", "dev")
            .env("RUST_LOG", "info")
            .env_remove("RUSTANGO_MV2_PAUSE")
            .env_remove("MIGRATION_V2_LAB_TENANCY")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        if self.tenancy {
            c.env("MIGRATION_V2_LAB_TENANCY", "1");
        }
        if let Some(p) = &self.pause {
            c.env("RUSTANGO_MV2_PAUSE", p)
                .env("RUSTANGO_MV2_PAUSE_FILE", self.marker());
        }
        Proc {
            child: c.spawn().unwrap(),
            port,
            log,
        }
    }

    /// Run `dbmigrate <args>` to its end: its exit code.
    async fn dbmigrate(&self, args: &[&str]) -> i32 {
        let mut all = vec!["dbmigrate"];
        all.extend_from_slice(args);
        let mut p = self.spawn(&all);
        code(&p.exit(WAIT).await, &p)
    }

    /// The pid of the process paused at the pause point.
    async fn paused(&self, procs: &mut [Proc]) -> u32 {
        let started = Instant::now();
        loop {
            if let Ok(pid) = std::fs::read_to_string(self.marker()) {
                return pid.trim().parse().unwrap();
            }
            for p in procs.iter_mut() {
                if let Some(s) = p.child.try_wait().unwrap() {
                    panic!("a replica ended ({s}) before the pause:\n{}", p.log());
                }
            }
            assert!(started.elapsed() < WAIT, "nobody reached the pause point");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn release(&self) {
        std::fs::remove_file(self.marker()).unwrap();
    }

    async fn pool(&self) -> Pool {
        Pool::connect(&self.url).await.unwrap()
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One lab process; killed on drop.
struct Proc {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Proc {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn signal(&self, sig: &str) {
        let ok = Command::new("kill")
            .args([&format!("-{sig}"), &self.pid().to_string()])
            .status()
            .unwrap()
            .success();
        assert!(ok, "kill -{sig} {}", self.pid());
    }

    async fn exit(&mut self, within: Duration) -> ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(
                started.elapsed() < within,
                "still running after {within:?}:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn http(&self, path: &str) -> Option<u16> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .ok()?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.ok()?;
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut buf))
            .await
            .ok()?
            .ok()?;
        String::from_utf8_lossy(&buf)
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    /// Bound and live: `/health` answers 200.
    async fn live(&mut self) {
        let started = Instant::now();
        while self.http("/health").await != Some(200) {
            if let Some(s) = self.child.try_wait().unwrap() {
                panic!("ended ({s}) before it served:\n{}", self.log());
            }
            assert!(started.elapsed() < WAIT, "never live:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Stop it as Kubernetes does: SIGTERM, then the exit code.
    async fn term(&mut self) -> i32 {
        self.signal("TERM");
        let s = self.exit(Duration::from_secs(60)).await;
        code(&s, self)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn code(s: &ExitStatus, p: &Proc) -> i32 {
    s.code()
        .unwrap_or_else(|| panic!("killed by signal {:?}:\n{}", s.signal(), p.log()))
}

/// Every replica's `/ready` turns 200.
async fn all_ready(procs: &mut [Proc]) {
    let started = Instant::now();
    for p in procs.iter_mut() {
        while p.http("/ready").await != Some(200) {
            if let Some(s) = p.child.try_wait().unwrap() {
                panic!("ended ({s}) before it was ready:\n{}", p.log());
            }
            assert!(started.elapsed() < WAIT, "never ready:\n{}", p.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

async fn count(pool: &Pool, sql: &str) -> i64 {
    let r: Vec<(i64,)> = raw_query_pool(sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    r[0].0
}

async fn strings(pool: &Pool, sql: &str) -> Vec<String> {
    let r: Vec<(String,)> = raw_query_pool(sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.into_iter().map(|(s,)| s).collect()
}

async fn seed(pool: &Pool, rows: i64) {
    let values: Vec<String> = (1..=rows)
        .map(|i| format!("({i}, 'label-{i}', {i}, 'keep-{i}')"))
        .collect();
    let sql = format!(
        "INSERT INTO qa_items (id, label, amount, legacy_code) VALUES {}",
        values.join(", ")
    );
    raw_execute_pool(&sql, Vec::new(), pool).await.unwrap();
}

/// The runs that committed backfill batches. Every row moved once, every
/// batch committed once, and the contract applied.
async fn moved_exactly_once(pool: &Pool, rows: i64) -> Vec<String> {
    let wrong = count(
        pool,
        "SELECT COUNT(*) FROM qa_items WHERE score IS NULL OR score <> amount + 10",
    )
    .await;
    assert_eq!(wrong, 0, "a batch ran twice or never");
    assert_eq!(count(pool, "SELECT COUNT(*) FROM qa_items").await, rows);
    let batches = strings(
        pool,
        &format!("SELECT reason FROM {EVENTS} WHERE mig = '0003_backfill' AND kind = 'batch'"),
    )
    .await;
    let mut unique = batches.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        batches.len(),
        "a batch committed twice: {batches:?}"
    );
    assert!(
        i64::try_from(batches.len()).unwrap() >= rows,
        "{rows} rows in {} batches",
        batches.len()
    );
    let applied = count(
        pool,
        &format!("SELECT COUNT(*) FROM {LEDGER} WHERE state = 'applied'"),
    )
    .await;
    assert_eq!(applied, 4, "every fixture file applied");
    let mut runs = strings(
        pool,
        &format!("SELECT run_id FROM {EVENTS} WHERE mig = '0003_backfill' AND kind = 'batch'"),
    )
    .await;
    runs.sort();
    runs.dedup();
    runs
}

/// A single database at `0002_expand` holding `rows` rows, with the
/// backfill and the contract on disk: what a release brings.
async fn single(b: B, tag: &str, rows: i64, config: &str) -> Option<Work> {
    let root = tempfile::tempdir().unwrap();
    let db = database(b, root.path(), tag).await?;
    let work = Work {
        url: db.url.clone(),
        root,
        tenancy: false,
        pause: None,
        dbs: vec![db],
    };
    work.config(config);
    work.put(&["0001_initial", "0002_expand"]);
    assert_eq!(work.dbmigrate(&["apply"]).await, 0);
    seed(&work.pool().await, rows).await;
    work.put(&["0003_backfill", "0004_contract"]);
    Some(work)
}

const MIGRATE: &str = "[migrate]\nboot = \"migrate\"\n";

/// (a) Five replicas boot at once: one migrates while the others wait,
/// live but not ready; then every one is ready.
async fn replicas_boot_together(b: B) {
    let Some(mut work) = single(b, "boot5", 8, MIGRATE).await else {
        return;
    };
    work.pause = Some("mid_batch:2".into());
    let mut procs: Vec<Proc> = (0..5).map(|_| work.spawn(&["runserver"])).collect();
    work.paused(&mut procs).await;
    for p in &mut procs {
        p.live().await;
        assert_eq!(
            p.http("/ready").await,
            Some(503),
            "{b:?}: ready mid-migrate"
        );
    }
    work.release();
    all_ready(&mut procs).await;
    let runs = moved_exactly_once(&work.pool().await, 8).await;
    assert_eq!(runs.len(), 1, "{b:?}: one replica migrated: {runs:?}");
    let ledger_runs = strings(
        &work.pool().await,
        &format!(
            "SELECT DISTINCT run_id FROM {LEDGER} WHERE id IN ('0003_backfill', '0004_contract')"
        ),
    )
    .await;
    assert_eq!(ledger_runs, runs, "{b:?}");
    for p in &mut procs {
        assert_eq!(p.term().await, 0, "{b:?}: a ready replica stops cleanly");
    }
}

/// (b) SIGKILL the holder mid-batch: a waiter takes over the run and
/// every batch commits exactly once.
async fn holder_killed_mid_batch(b: B) {
    let Some(mut work) = single(b, "kill", 8, MIGRATE).await else {
        return;
    };
    work.pause = Some("mid_batch:2".into());
    let mut procs: Vec<Proc> = (0..5).map(|_| work.spawn(&["runserver"])).collect();
    let pid = work.paused(&mut procs).await;
    let at = procs.iter().position(|p| p.pid() == pid).unwrap();
    let mut holder = procs.remove(at);
    holder.signal("KILL");
    let s = holder.exit(WAIT).await;
    assert_eq!(s.signal(), Some(9), "{b:?}");
    // The claim stays: the next holder runs through.
    work.release();
    all_ready(&mut procs).await;
    let runs = moved_exactly_once(&work.pool().await, 8).await;
    assert_eq!(
        runs.len(),
        2,
        "{b:?}: the killed run and its taker: {runs:?}"
    );
    for p in &mut procs {
        assert_eq!(p.term().await, 0, "{b:?}");
    }
}

/// (c) SIGTERM mid-batch: the holder commits the batch in flight, records
/// the run as stopped and exits 75; the next run resumes it.
async fn holder_stopped_mid_batch(b: B) {
    let Some(mut work) = single(b, "term", 8, MIGRATE).await else {
        return;
    };
    work.pause = Some("mid_batch:2".into());
    let mut procs = vec![work.spawn(&["runserver"])];
    work.paused(&mut procs).await;
    let mut holder = procs.remove(0);
    holder.signal("TERM");
    work.release();
    let s = holder.exit(WAIT).await;
    assert_eq!(code(&s, &holder), 75, "{b:?}: resumable:\n{}", holder.log());
    let pool = work.pool().await;
    let class = strings(
        &pool,
        &format!("SELECT error_class FROM {LEDGER} WHERE id = '0003_backfill'"),
    )
    .await;
    assert_eq!(class, ["stopped"], "{b:?}");
    let moved = count(
        &pool,
        "SELECT COUNT(*) FROM qa_items WHERE score IS NOT NULL",
    )
    .await;
    assert_eq!(moved, 3, "{b:?}: the batch in flight committed, no more");
    work.pause = None;
    assert_eq!(work.dbmigrate(&["apply"]).await, 0, "{b:?}: resumes");
    moved_exactly_once(&pool, 8).await;
}

/// (d) `boot = "wait"`: replicas never migrate and stay unready until a
/// separate `dbmigrate apply` finishes; a waiter stopped first exits 75.
async fn wait_mode_opens_after_the_job(b: B) {
    let Some(work) = single(b, "wait", 6, "[migrate]\nboot = \"wait\"\n").await else {
        return;
    };
    let mut procs: Vec<Proc> = (0..3).map(|_| work.spawn(&["runserver"])).collect();
    for p in &mut procs {
        p.live().await;
    }
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        for p in &procs {
            assert_eq!(
                p.http("/ready").await,
                Some(503),
                "{b:?}: ready before the Job"
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let pool = work.pool().await;
    let pending = format!("SELECT COUNT(*) FROM {LEDGER} WHERE id = '0003_backfill'");
    assert_eq!(count(&pool, &pending).await, 0, "{b:?}: a waiter migrated");
    let mut stopped = procs.pop().unwrap();
    assert_eq!(stopped.term().await, 75, "{b:?}: a stopped wait resumes");
    assert_eq!(work.dbmigrate(&["apply"]).await, 0, "{b:?}");
    all_ready(&mut procs).await;
    moved_exactly_once(&pool, 6).await;
    for p in &mut procs {
        assert_eq!(p.term().await, 0, "{b:?}");
    }
}

/// (f) What a Job's backoff reads: 65 for a refusal (fix, then rerun), 69
/// when the lock holder hung, 0 once applied.
async fn exit_codes_tell_retry_from_fix(b: B) {
    let config = "[migrate]\nboot = \"migrate\"\nboot_stale_after_secs = 3\n";
    let Some(mut work) = single(b, "exits", 4, config).await else {
        return;
    };
    assert_eq!(
        work.dbmigrate(&["apply", "no_such_migration"]).await,
        65,
        "{b:?}"
    );
    // A v2 database and no migrations dir: refused, never booted as v1.
    let away = work.root.path().join("away");
    std::fs::rename(work.dir(), &away).unwrap();
    let mut p = work.spawn(&["runserver"]);
    let s = p.exit(WAIT).await;
    assert_eq!(code(&s, &p), 65, "{b:?}:\n{}", p.log());
    std::fs::rename(&away, work.dir()).unwrap();
    // A frozen holder stops beating: a booting waiter gives up with 69.
    work.pause = Some("mid_batch:1".into());
    let mut procs = vec![work.spawn(&["runserver"])];
    work.paused(&mut procs).await;
    let mut holder = procs.remove(0);
    holder.signal("STOP");
    let mut waiter = work.spawn(&["runserver"]);
    let s = waiter.exit(WAIT).await;
    assert_eq!(code(&s, &waiter), 69, "{b:?}:\n{}", waiter.log());
    holder.signal("CONT");
    work.release();
    all_ready(std::slice::from_mut(&mut holder)).await;
    moved_exactly_once(&work.pool().await, 4).await;
    assert_eq!(holder.term().await, 0, "{b:?}");
    assert_eq!(
        work.dbmigrate(&["apply"]).await,
        0,
        "{b:?}: nothing to apply"
    );
}

const TENANTS: usize = 20;
const TENANT_ROWS: i64 = 2;

/// (e) A fleet of 20 database-mode tenants: SIGKILL the boot holder
/// mid-fleet; the next boot takes the run over and every tenant ends
/// migrated once.
async fn fleet_holder_killed_mid_fleet(b: B) {
    let root = tempfile::tempdir().unwrap();
    let Some(registry) = database(b, root.path(), "reg").await else {
        return;
    };
    let mut work = Work {
        url: registry.url.clone(),
        root,
        tenancy: true,
        pause: None,
        dbs: vec![registry],
    };
    work.config("[migrate]\nboot = \"migrate\"\n");
    work.put(&["0001_initial", "0002_expand"]);
    assert_eq!(work.dbmigrate(&["apply"]).await, 0, "{b:?}: the registry");
    let kind = match b {
        B::Pg => rustango::core::tenant::BackendKind::Postgres,
        B::My => rustango::core::tenant::BackendKind::MySql,
        B::Lite => rustango::core::tenant::BackendKind::Sqlite,
    };
    let registry = work.pool().await;
    for i in 0..TENANTS {
        let db = database(b, work.root.path(), &format!("t{i}"))
            .await
            .unwrap();
        let slug = format!("t{i}");
        let mut org = rustango::testkit::org_with(|o| {
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = rustango::core::tenant::StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(db.url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
        work.dbs.push(db);
    }
    assert_eq!(work.dbmigrate(&["apply"]).await, 0, "{b:?}: every tenant");
    for db in &work.dbs[1..] {
        seed(&Pool::connect(&db.url).await.unwrap(), TENANT_ROWS).await;
    }
    work.put(&["0003_backfill", "0004_contract"]);
    // Mid-fleet: some tenants done, the one in flight half moved.
    work.pause = Some("mid_batch:14".into());
    let mut procs = vec![work.spawn(&["runserver"])];
    work.paused(&mut procs).await;
    let mut holder = procs.remove(0);
    holder.signal("KILL");
    assert_eq!(holder.exit(WAIT).await.signal(), Some(9), "{b:?}");
    let mut done = 0;
    for db in &work.dbs[1..] {
        let pool = Pool::connect(&db.url).await.unwrap();
        let sql = format!("SELECT COUNT(*) FROM {LEDGER} WHERE id = '0004_contract'");
        done += count(&pool, &sql).await;
    }
    assert!(done < 20, "{b:?}: the kill came after the fleet");
    work.release();
    let mut next: Vec<Proc> = (0..2).map(|_| work.spawn(&["runserver"])).collect();
    all_ready(&mut next).await;
    for db in &work.dbs[1..] {
        moved_exactly_once(&Pool::connect(&db.url).await.unwrap(), TENANT_ROWS).await;
    }
    for p in &mut next {
        assert_eq!(p.term().await, 0, "{b:?}");
    }
}

macro_rules! per_backend {
    ($($name:ident),* $(,)?) => {
        $(
            mod $name {
                async fn bounded(b: super::B) {
                    tokio::time::timeout(super::SCENARIO, super::$name(b))
                        .await
                        .unwrap_or_else(|_| panic!("{b:?}: over {:?}", super::SCENARIO));
                }
                #[tokio::test]
                async fn postgres() { bounded(super::B::Pg).await }
                #[tokio::test]
                async fn mysql() { bounded(super::B::My).await }
                #[tokio::test]
                async fn sqlite() { bounded(super::B::Lite).await }
            }
        )*
    };
}

per_backend!(
    replicas_boot_together,
    holder_killed_mid_batch,
    holder_stopped_mid_batch,
    wait_mode_opens_after_the_job,
    exit_codes_tell_retry_from_fix,
    fleet_holder_killed_mid_fleet,
);
