//! `manage` with only the `DB_*` vars set, and app / crate commands with
//! `--tenant <slug>` or `--all-tenants`, on every registry backend.
//! Backing test for `docs/manage.md` — the "Custom subcommands" section.
//!
//! The scenarios rewrite `DATABASE_URL` and `DB_*`; the matrix's
//! suite-wide `live_lock` runs them one at a time.

#![cfg(all(
    feature = "manage",
    feature = "tenancy",
    feature = "testkit",
    feature = "sqlite"
))]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rustango::core::tenant::{Org, StorageMode};
use rustango::manage::{Cli, CommandContext};
use rustango::sql::Pool;
use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
use rustango::tenancy::TenantPools;
use rustango::tri_dialect_test;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

/// What the crate-registered command saw: dialect and arguments.
static REGISTERED: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());

rustango::register_command!(
    "tri-registered",
    "A command another crate registered",
    |ctx: CommandContext, args: Vec<String>| async move {
        rustango::sql::raw_execute_pool("SELECT 1", Vec::new(), ctx.pool()).await?;
        let dialect = ctx.pool().dialect().name().to_owned();
        REGISTERED.lock().unwrap().push((dialect, args));
        Ok(())
    },
);

macro_rules! typed {
    ($pool:expr, $p:ident => $body:expr) => {
        match $pool.clone() {
            #[cfg(feature = "postgres")]
            Pool::Postgres(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            Pool::Sqlite(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            _ => unreachable!("unhandled variant"),
        }
    };
}

async fn setup(_: &Pool) {}

const DB_VARS: &[&str] = &[
    "DATABASE_URL",
    "DB_DRIVER",
    "DB_HOST",
    "DB_PORT",
    "DB_USER",
    "DB_PASSWORD",
    "DB_PASSWORD_FILE",
    "DB_NAME",
    "DB_PARAMS",
];

/// Puts `DATABASE_URL` and `DB_*` back as they were.
struct EnvRestore(Vec<(&'static str, Option<String>)>);

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (name, prev) in &self.0 {
            match prev {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

struct Env {
    url: String,
    registry: Pool,
    tmp: tempfile::TempDir,
    #[allow(dead_code)]
    guards: Vec<Box<dyn std::any::Any>>,
}

impl Env {
    async fn new(backend: &Pool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(unused_mut))]
        let mut guards: Vec<Box<dyn std::any::Any>> = Vec::new();
        let url = match backend {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => scratch(&mut guards, "DATABASE_URL").await,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => scratch(&mut guards, "MYSQL_TEST_URL").await,
            Pool::Sqlite(_) => format!("sqlite:{}", tmp.path().join("reg.db").display()),
            _ => unreachable!("unhandled variant"),
        };
        let registry = Pool::connect(&url).await.expect("registry");
        Self {
            url,
            registry,
            tmp,
            guards,
        }
    }

    fn dir(&self) -> PathBuf {
        let dir = self.tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Unset `DATABASE_URL` and describe the registry with `DB_*` alone.
    /// The Postgres password goes through `DB_PASSWORD_FILE`.
    fn only_db_vars(&self) -> EnvRestore {
        let restore = EnvRestore(
            DB_VARS
                .iter()
                .map(|n| (*n, std::env::var(n).ok()))
                .collect(),
        );
        for n in DB_VARS {
            std::env::remove_var(n);
        }
        if let Some(path) = self.url.strip_prefix("sqlite:") {
            std::env::set_var("DB_DRIVER", "sqlite");
            std::env::set_var("DB_NAME", path);
            return restore;
        }
        let (scheme, rest) = self.url.split_once("://").unwrap();
        let (userinfo, hostpath) = rest.rsplit_once('@').unwrap();
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (hostport, db) = hostpath.split_once('/').unwrap();
        let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, ""));
        let (db, params) = db.split_once('?').unwrap_or((db, ""));
        std::env::set_var("DB_DRIVER", scheme);
        std::env::set_var("DB_HOST", host);
        std::env::set_var("DB_USER", user);
        std::env::set_var("DB_NAME", db);
        if !port.is_empty() {
            std::env::set_var("DB_PORT", port);
        }
        if !params.is_empty() {
            std::env::set_var("DB_PARAMS", params);
        }
        if !password.is_empty() {
            if scheme.starts_with("postgres") {
                let file = self.tmp.path().join("db_password");
                std::fs::write(&file, format!("{password}\n")).unwrap();
                std::env::set_var("DB_PASSWORD_FILE", file);
            } else {
                std::env::set_var("DB_PASSWORD", password);
            }
        }
        restore
    }

    /// A tenant with its own storage, holding a `cmd_marker` table the
    /// registry does not have.
    async fn tenant(&mut self, slug: &str, mode: StorageMode) -> Org {
        let opts = match mode {
            StorageMode::Schema => CreateTenantOpts::default()
                .with_mode(mode)
                .with_schema_name(Some(slug.replace('-', "_")))
                .with_no_migrate(true),
            _ => CreateTenantOpts::default()
                .with_mode(mode)
                .with_database_url(Some(self.tenant_db_url(slug).await))
                .with_no_migrate(true),
        };
        let dir = self.dir();
        let org = typed!(self.registry, p => create_tenant(&p, &self.url, &dir, slug, rustango::testkit::routed_opts(slug, opts)).await)
            .expect("create tenant");
        let pool = typed!(self.registry, p => p.ddl_pool(&org).await.expect("tenant DDL pool"));
        rustango::sql::raw_execute_pool("CREATE TABLE cmd_marker (id INT)", Vec::new(), &pool)
            .await
            .expect("marker table");
        org
    }

    async fn tenant_db_url(&mut self, slug: &str) -> String {
        match &self.registry {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => scratch(&mut self.guards, "DATABASE_URL").await,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => scratch(&mut self.guards, "MYSQL_TEST_URL").await,
            Pool::Sqlite(_) => format!(
                "sqlite://{}?mode=rwc",
                self.tmp.path().join(format!("{slug}.db")).display()
            ),
            _ => unreachable!("unhandled variant"),
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn scratch(guards: &mut Vec<Box<dyn std::any::Any>>, var: &str) -> String {
    let db = scratch_db::ScratchDb::create(&std::env::var(var).unwrap(), "rustango_mc").await;
    let url = db.url().to_owned();
    guards.push(Box::new(db));
    url
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// Built-in verbs and a registered command reach the database the
/// `DB_*` vars describe, with no `DATABASE_URL`.
async fn manage_connects_with_only_the_db_vars(backend: &Pool) {
    let env = Env::new(backend).await;
    let dialect = env.registry.dialect().name().to_owned();
    let _restore = env.only_db_vars();
    assert!(std::env::var("DATABASE_URL").is_err());

    Cli::new()
        .migrations_dir(env.dir())
        .run_with_args(args(&["migrate"]))
        .await
        .expect("migrate with DB_* only");

    REGISTERED.lock().unwrap().clear();
    Cli::new()
        .migrations_dir(env.dir())
        .run_with_args(args(&["tri-registered", "a", "b"]))
        .await
        .expect("registered command with DB_* only");
    assert_eq!(
        REGISTERED.lock().unwrap().as_slice(),
        &[(dialect, args(&["a", "b"]))]
    );

    // The same database: a table the app command makes is in the registry.
    Cli::new()
        .migrations_dir(env.dir())
        .command("tri-make", "", |ctx: CommandContext, _| async move {
            let sql = "CREATE TABLE cmd_made (id INT)";
            rustango::sql::raw_execute_pool(sql, Vec::new(), ctx.pool()).await?;
            Ok(())
        })
        .run_with_args(args(&["tri-make"]))
        .await
        .expect("app command");
    rustango::sql::raw_execute_pool("SELECT COUNT(*) FROM cmd_made", Vec::new(), &env.registry)
        .await
        .expect("the command wrote to the DB_* database");
}

/// The separate variables win over a `DATABASE_URL` for another database;
/// a stray `DB_HOST` or `DB_USER` leaves `DATABASE_URL` in use.
async fn the_chosen_style_is_the_one_migrated(backend: &Pool) {
    let mut env = Env::new(backend).await;
    let other_url = env.tenant_db_url("other").await;
    let other = Pool::connect(&other_url).await.expect("other database");
    let _restore = env.only_db_vars();
    let mark = |table: &'static str| {
        Cli::new()
            .migrations_dir(env.dir())
            .command("tri-mark", "", move |ctx: CommandContext, _| async move {
                let sql = format!("CREATE TABLE {table} (id INT)");
                rustango::sql::raw_execute_pool(&sql, Vec::new(), ctx.pool()).await?;
                Ok(())
            })
            .run_with_args(args(&["tri-mark"]))
    };
    let count = |table: &'static str| format!("SELECT COUNT(*) FROM {table}");

    std::env::set_var("DATABASE_URL", &other_url);
    mark("by_parts").await.expect("both styles set");
    rustango::sql::raw_execute_pool(&count("by_parts"), Vec::new(), &env.registry)
        .await
        .expect("the separate variables won");

    for n in DB_VARS.iter().filter(|n| **n != "DATABASE_URL") {
        std::env::remove_var(n);
    }
    std::env::set_var("DB_HOST", "stray.invalid");
    std::env::set_var("DB_USER", "stray");
    mark("by_url").await.expect("stray variables");
    rustango::sql::raw_execute_pool(&count("by_url"), Vec::new(), &other)
        .await
        .expect("DATABASE_URL stayed in use");
}

fn code(e: &(dyn std::error::Error + 'static)) -> String {
    format!("{:?}", rustango::manage::exit_code(e))
}

/// `ExitCode` compares only by its debug form.
fn code_of(n: u8) -> String {
    format!("{:?}", std::process::ExitCode::from(n))
}

/// The page's `remind` command, its values read and its typos refused.
async fn the_docs_remind_command_reads_its_arguments(backend: &Pool) {
    use rustango::manage::ArgSpec;
    let env = Env::new(backend).await;
    let _restore = env.only_db_vars();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let run = |argv: &[&str]| {
        let log = Arc::clone(&seen);
        Cli::new()
            .migrations_dir(env.dir())
            .command("remind", "Mail a reminder", move |_ctx, args| {
                let log = Arc::clone(&log);
                async move {
                    let a = ArgSpec::new("remind <user> [--days <n>] [--tag <t>]... [--dry-run]")
                        .positionals(1)
                        .option("--days")
                        .option("--tag")
                        .switch("--dry-run")
                        .parse(&args)?;

                    let user = a.required(0)?;
                    let days: u32 = a.value("--days")?.unwrap_or("7").parse()?;
                    let tags = a.values("--tag");
                    let dry = a.has("--dry-run");
                    log.lock()
                        .unwrap()
                        .push(format!("{user} {days} {tags:?} {dry}"));
                    Ok(())
                }
            })
            .run_with_args(args(argv))
    };
    run(&[
        "remind",
        "alice",
        "--days",
        "3",
        "--tag",
        "vip",
        "--tag=new",
        "--dry-run",
    ])
    .await
    .expect("the page's command line");
    run(&["remind", "bob"]).await.expect("defaults");
    run(&["remind", "--help"]).await.expect("help exits 0");
    for (argv, why) in [
        (&["remind", "alice", "--dry-rnu"][..], "unknown flag"),
        (&["remind", "alice", "bob"], "does not take `bob`"),
        (&["remind", "alice", "--days"], "requires a value"),
        (&["remind", "alice", "--days", "x"], "invalid digit"),
        (&["remind"], "usage: remind <user>"),
    ] {
        let e = run(argv).await.expect_err("refused");
        // A value the command parsed itself is its own, plain error.
        let want = if why == "invalid digit" { 1 } else { 65 };
        assert_eq!(code(&*e), code_of(want), "{argv:?}");
        let e = e.to_string();
        assert!(e.contains(why), "{argv:?}: {e}");
    }
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["alice 3 [\"vip\", \"new\"] true", "bob 7 [] false"]
    );
}

/// An app model, so `makemigrations` has a project table to write.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "mc_check_item")]
#[allow(dead_code)]
pub struct CheckItem {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
    #[rustango(max_length = 32, default = "'new'")]
    pub state: String,
}

async fn manage_out(pool: &Pool, dir: &std::path::Path, argv: &[&str]) -> String {
    let mut out = Vec::new();
    rustango::manage::migrate::run_with_writer(pool, dir, args(argv), &mut out)
        .await
        .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
    String::from_utf8(out).unwrap()
}

/// `check` reports migrations the ledger has not applied, and model
/// changes no migration holds; once migrated it reports neither.
async fn check_reports_unapplied_and_unmade_migrations(backend: &Pool) {
    let env = Env::new(backend).await;
    let dir = env.dir();
    manage_out(&env.registry, &dir, &["makemigrations"]).await;
    let out = manage_out(&env.registry, &dir, &["check"]).await;
    assert!(out.contains("not applied — run `manage migrate`"), "{out}");
    assert!(!out.contains("models have changes"), "{out}");

    manage_out(&env.registry, &dir, &["migrate"]).await;
    let out = manage_out(&env.registry, &dir, &["check"]).await;
    assert!(!out.contains("not applied"), "{out}");
    assert!(!out.contains("models have changes"), "{out}");

    // A framework step the system ledger lacks is reported too.
    let system = env.tmp.path().join("system").join("migrations");
    let mut step = rustango::migrate::file::list_dir(&system)
        .expect("system chain")
        .into_iter()
        .filter(|m| m.scope == rustango::migrate::MigrationScope::Tenant)
        .last()
        .expect("a generated step");
    step.prev = Some(step.name.clone());
    step.name = "0099_late_step".into();
    step.replaces.clear();
    step.forward = Vec::new();
    rustango::migrate::file::write(&system.join("0099_late_step.json"), &step).unwrap();
    let out = manage_out(&env.registry, &dir, &["check"]).await;
    assert!(
        out.contains(
            "1 system migration(s) not applied — run `manage migrate`: system/0099_late_step"
        ),
        "{out}"
    );
    manage_out(&env.registry, &dir, &["migrate"]).await;
    let out = manage_out(&env.registry, &dir, &["check"]).await;
    assert!(!out.contains("not applied"), "{out}");

    // Only an empty file: every model is a change no migration holds.
    let bare = env.tmp.path().join("bare").join("migrations");
    std::fs::create_dir_all(&bare).unwrap();
    manage_out(
        &env.registry,
        &bare,
        &["makemigrations", "--empty", "start"],
    )
    .await;
    let out = manage_out(&env.registry, &bare, &["check"]).await;
    assert!(
        out.contains("models have changes no migration holds"),
        "{out}"
    );
}

/// `migrate <target>` says which way each file went, and CLI errors carry
/// no "invalid migration" prefix or stale version.
async fn migrate_target_names_each_direction(backend: &Pool) {
    let env = Env::new(backend).await;
    let dir = env.tmp.path().join("steps").join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    manage_out(&env.registry, &dir, &["makemigrations", "--empty", "a"]).await;
    manage_out(&env.registry, &dir, &["makemigrations", "--empty", "b"]).await;
    manage_out(&env.registry, &dir, &["migrate"]).await;

    let out = manage_out(&env.registry, &dir, &["migrate", "0001_a"]).await;
    assert_eq!(out.trim(), "unapplied 0002_b", "{out}");
    let out = manage_out(&env.registry, &dir, &["migrate", "0002_b"]).await;
    assert_eq!(out.trim(), "applied 0002_b", "{out}");

    // A merged branch: an unapplied target sorts before an applied file.
    let mut side = rustango::migrate::file::load(&dir.join("0002_b.json")).unwrap();
    side.name = "0001_z".into();
    side.prev = Some("0001_a".into());
    rustango::migrate::file::write(&dir.join("0001_z.json"), &side).unwrap();
    let out = manage_out(&env.registry, &dir, &["migrate", "0001_z"]).await;
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    assert_eq!(lines, ["unapplied 0002_b", "applied 0001_z"], "{out}");

    let err = |argv: &'static [&'static str]| {
        let (pool, dir) = (env.registry.clone(), dir.clone());
        async move {
            let mut out = Vec::new();
            rustango::manage::migrate::run_with_writer(&pool, &dir, args(argv), &mut out)
                .await
                .expect_err("refused")
                .to_string()
        }
    };
    let e = err(&["createsuperuser"]).await;
    assert!(
        e.starts_with("unknown subcommand: `createsuperuser`"),
        "{e}"
    );
    let e = err(&["migrate", "0001_a", "--dry-run"]).await;
    assert!(
        !e.contains("invalid migration") && !e.contains("v0."),
        "{e}"
    );
}

/// A non-atomic file that fails at its second op is not run again: the
/// next `migrate` refuses it, and `migrate --fake` records it.
async fn unfinished_migration_is_refused_until_faked(backend: &Pool) {
    use rustango::migrate::{DataOp, Migration, Operation};
    let env = Env::new(backend).await;
    let dir = env.tmp.path().join("unfinished").join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let data = |sql: &str| {
        Operation::Data(DataOp {
            sql: sql.into(),
            reverse_sql: None,
            reversible: false,
        })
    };
    let mig = |name: &str, prev: Option<&str>, atomic: bool, forward| Migration {
        name: name.into(),
        created_at: "2026-12-11T00:00:00Z".into(),
        prev: prev.map(Into::into),
        atomic,
        scope: rustango::migrate::MigrationScope::default(),
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: Default::default(),
        forward,
    };
    let files = [
        mig(
            "0001_t",
            None,
            true,
            vec![data("CREATE TABLE mc_unf_t (n INTEGER NOT NULL)")],
        ),
        mig(
            "0002_fill",
            Some("0001_t"),
            false,
            vec![
                data("INSERT INTO mc_unf_t (n) VALUES (1)"),
                data("INSERT INTO mc_unf_missing (n) VALUES (1)"),
            ],
        ),
    ];
    for m in &files {
        rustango::migrate::file::write(&dir.join(format!("{}.json", m.name)), m).unwrap();
    }
    let run = |argv: &'static [&'static str]| {
        let (pool, dir) = (env.registry.clone(), dir.clone());
        async move {
            let mut out = Vec::new();
            rustango::manage::migrate::run_with_writer(&pool, &dir, args(argv), &mut out).await
        }
    };
    let rows = || async {
        rustango::sql::raw_query_pool::<(i64,)>(
            "SELECT COUNT(*) FROM mc_unf_t",
            Vec::new(),
            &env.registry,
        )
        .await
        .unwrap()[0]
            .0
    };
    let d = backend.dialect().name();
    // Typed through the CLI, though the system chain ran first.
    let e = run(&["migrate"]).await.expect_err("op 2 fails");
    assert!(
        matches!(
            &e,
            rustango::migrate::MigrateError::PartiallyApplied { migration, applied: 1, total: 2, .. }
                if migration == "0002_fill"
        ),
        "{d}: {e:?}"
    );
    assert_eq!(rows().await, 1, "{d}");
    let e = run(&["migrate"]).await.expect_err("refused");
    assert!(
        matches!(
            &e,
            rustango::migrate::MigrateError::Unfinished { migration, applied: 1, total: 2, .. }
                if migration == "0002_fill"
        ),
        "{d}: {e:?}"
    );
    assert!(
        e.to_string()
            .contains("`0002_fill` stopped after 1 of 2 operations on an earlier run"),
        "{d}: {e}"
    );
    assert_eq!(rows().await, 1, "op 1 ran again on {d}");

    let out = manage_out(&env.registry, &dir, &["migrate", "--fake", "0002_fill"]).await;
    assert!(out.contains("faked 0002_fill"), "{out}");
    let out = manage_out(&env.registry, &dir, &["migrate"]).await;
    assert!(out.contains("nothing to migrate"), "{d}: {out}");
    assert_eq!(rows().await, 1, "{d}");
    let applied = rustango::migrate::applied_set(&env.registry).await.unwrap();
    assert!(applied.contains("0002_fill"), "{applied:?}");
    let e = run(&["migrate", "--fake", "0009_none"])
        .await
        .expect_err("an unknown name is refused");
    assert!(
        e.to_string().contains("no migration named `0009_none`"),
        "{e}"
    );
}

/// `--tenant <slug>` opens that tenant's pool, schema or database mode,
/// and stays out of the command's arguments.
async fn tenant_flag_opens_the_tenant_pool(backend: &Pool) {
    let mut env = Env::new(backend).await;
    rustango::testkit::migrate_framework(&env.registry)
        .await
        .expect("framework tables");
    let pid = std::process::id();
    let mut slugs = vec![
        env.tenant(&format!("mcd{pid}"), StorageMode::Database)
            .await
            .slug,
    ];
    // Schema mode is Postgres only.
    if env.registry.dialect().kind() == rustango::sql::DialectKind::Postgres {
        slugs.push(
            env.tenant(&format!("mcs{pid}"), StorageMode::Schema)
                .await
                .slug,
        );
    }
    let _restore = env.only_db_vars();

    for slug in slugs {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        Cli::new()
            .tenancy()
            .migrations_dir(env.dir())
            .command(
                "tri-tenant",
                "",
                move |ctx: CommandContext, rest: Vec<String>| {
                    let log = Arc::clone(&log);
                    async move {
                        let sql = "SELECT COUNT(*) FROM cmd_marker";
                        let tenant = ctx.tenant_pool().ok_or("no tenant pool")?;
                        rustango::sql::raw_execute_pool(sql, Vec::new(), tenant).await?;
                        let on_registry =
                            rustango::sql::raw_execute_pool(sql, Vec::new(), ctx.pool()).await;
                        let mut log = log.lock().unwrap();
                        log.push(ctx.tenant().map(|o| o.slug.clone()).unwrap_or_default());
                        log.push(format!("registry has marker: {}", on_registry.is_ok()));
                        log.extend(rest);
                        Ok(())
                    }
                },
            )
            .run_with_args(args(&["tri-tenant", "--tenant", &slug, "x"]))
            .await
            .unwrap_or_else(|e| panic!("{slug}: {e}"));
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[
                slug.clone(),
                "registry has marker: false".into(),
                "x".into()
            ],
        );

        let err = Cli::new()
            .tenancy()
            .migrations_dir(env.dir())
            .run_with_args(args(&["tri-registered", "--tenant", "no-such-tenant"]))
            .await
            .expect_err("unknown tenant");
        assert!(err.to_string().contains("no-such-tenant"), "{err}");
    }
}

/// `--all-tenants` calls the command once on each active tenant's own pool.
/// The failing one comes first and stops no other; the error names only it.
async fn all_tenants_runs_every_tenant_past_a_failure(backend: &Pool) {
    let mut env = Env::new(backend).await;
    rustango::testkit::migrate_framework(&env.registry)
        .await
        .expect("framework tables");
    let pid = std::process::id();
    let mut slugs = Vec::new();
    for n in ["a", "b", "c"] {
        let slug = format!("mca{n}{pid}");
        slugs.push(env.tenant(&slug, StorageMode::Database).await.slug);
    }
    if env.registry.dialect().kind() == rustango::sql::DialectKind::Postgres {
        let slug = format!("mcz{pid}");
        slugs.push(env.tenant(&slug, StorageMode::Schema).await.slug);
    }
    // An inactive tenant is left out.
    let off = env
        .tenant(&format!("mcoff{pid}"), StorageMode::Database)
        .await;
    {
        use rustango::core::Column as _;
        use rustango::sql::UpdaterPool as _;
        Org::objects()
            .where_(Org::slug.eq(off.slug.clone()))
            .update()
            .set("active", false)
            .execute(&env.registry)
            .await
            .expect("deactivate");
    }
    let _restore = env.only_db_vars();

    let run = |broken: Option<String>, argv: Vec<String>| {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let cli = Cli::new().tenancy().migrations_dir(env.dir()).command(
            "tri-each",
            "",
            move |ctx: CommandContext, rest| {
                let (log, broken) = (Arc::clone(&log), broken.clone());
                async move {
                    let slug = ctx.tenant().ok_or("no tenant")?.slug.clone();
                    let pool = ctx.tenant_pool().ok_or("no tenant pool")?;
                    let sql = "SELECT COUNT(*) FROM cmd_marker";
                    rustango::sql::raw_execute_pool(sql, Vec::new(), pool).await?;
                    log.lock()
                        .unwrap()
                        .push(format!("{slug} {}", rest.join(" ")));
                    if rest.iter().any(|a| a == "--typo") {
                        rustango::manage::ArgSpec::new("tri-each <x>").parse(&rest)?;
                    }
                    if broken.as_deref() == Some(slug.as_str()) {
                        return Err("boom".into());
                    }
                    Ok(())
                }
            },
        );
        async move {
            let out = cli
                .run_with_args(argv)
                .await
                .map_err(|e| format!("{} [{}]", e, code(&*e)));
            let mut seen = seen.lock().unwrap().clone();
            seen.sort();
            (out, seen)
        }
    };
    let every: Vec<String> = slugs.iter().map(|s| format!("{s} x")).collect();
    let all = || args(&["tri-each", "--all-tenants", "x"]);

    let (out, seen) = run(None, all()).await;
    out.expect("every tenant works");
    assert_eq!(seen, every);

    for broken in &slugs {
        let (out, seen) = run(Some(broken.clone()), all()).await;
        let e = out.expect_err("one tenant failed");
        assert_eq!(seen, every, "a failure stopped the others");
        let head = format!("tri-each failed for 1 of {} tenant(s):", slugs.len());
        assert!(e.starts_with(&head) && e.contains("boom"), "{e}");
        assert!(e.ends_with(&format!("[{}]", code_of(1))), "{e}");
        for slug in &slugs {
            assert_eq!(e.contains(slug.as_str()), slug == broken, "{e}");
        }
    }

    // Wrong arguments: said once for all tenants, with the usage code.
    let usage = format!("[{}]", code_of(65));
    let (out, _) = run(None, args(&["tri-each", "--all-tenants", "--typo"])).await;
    let e = out.unwrap_err();
    assert!(e.starts_with("tri-each: unknown flag `--typo`"), "{e}");
    assert!(e.ends_with(&usage), "{e}");

    let both = args(&["tri-each", "--all-tenants", "--tenant", &slugs[0]]);
    let (out, seen) = run(None, both).await;
    let e = out.unwrap_err();
    assert!(e.contains("pick one") && e.ends_with(&usage), "{e}");
    assert!(seen.is_empty());
}

/// Run a cache verb on `table`; its output.
async fn cache_verb(pool: &Pool, verb: &str, table: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let mut out = Vec::new();
    rustango::manage::migrate::run_with_writer(
        pool,
        dir.path(),
        args(&[verb, "--table", table]),
        &mut out,
    )
    .await
    .unwrap_or_else(|e| panic!("{verb}: {e}"));
    String::from_utf8(out).unwrap()
}

/// One cache row of `table` that expired long ago.
async fn seed_expired(pool: &Pool, table: &str) {
    let sql = format!(
        "INSERT INTO {} (cache_key, value, expires) VALUES ('old', 'v', 1)",
        pool.dialect().quote_ident(table)
    );
    rustango::sql::raw_execute_pool(&sql, Vec::new(), pool)
        .await
        .unwrap();
}

fn cache_table(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}_{n}")
}

/// `createeventstable` makes the table a bus publishes to, and may run twice.
#[cfg(feature = "sse")]
async fn createeventstable_makes_the_table(pool: &Pool) {
    use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope};
    let _ = rustango::sql::raw_execute_pool("DROP TABLE rustango_events", Vec::new(), pool).await;
    let secret = rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![1; 32]);
    let channel = EventChannel::new(EventScope::global("app"), "made", &secret);
    let bus: ClusterEventBus<i64, String> = ClusterEventBus::table(pool, channel).unwrap();
    let e = bus.publish(&1, &"x".to_owned()).await.unwrap_err();
    assert!(matches!(e, rustango::http::sse::BusError::Db(_)), "{e}");
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        rustango::manage::migrate::run_with_writer(
            pool,
            dir.path(),
            args(&["createeventstable"]),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        bus.publish(&1, &"x".to_owned()).await.unwrap();
    }
    rustango::sql::raw_execute_pool("DROP TABLE rustango_events", Vec::new(), pool)
        .await
        .unwrap();
}

#[cfg(not(feature = "sse"))]
async fn createeventstable_makes_the_table(_: &Pool) {}

/// `clearsessions` before `createcachetable` has nothing to clear, and says so.
async fn clearsessions_without_a_cache_table_has_nothing_to_clear(pool: &Pool) {
    let table = cache_table("cc_missing");
    let out = cache_verb(pool, "clearsessions", &table).await;
    assert!(
        out.contains("nothing to clear") && out.contains("createcachetable"),
        "{out}"
    );
    cache_verb(pool, "createcachetable", &table).await;
    seed_expired(pool, &table).await;
    let out = cache_verb(pool, "clearsessions", &table).await;
    assert!(
        out.contains("clearsessions: purged 1 expired row(s)"),
        "{out}"
    );
    rustango::sql::raw_execute_pool(&format!("DROP TABLE {table}"), Vec::new(), pool)
        .await
        .unwrap();
}

/// On a PG pool whose search path ends in `public`, a cache table in `public`
/// is purged, as the cache itself finds it there. Other backends have no search path.
async fn clearsessions_finds_the_cache_table_through_the_search_path(pool: &Pool) {
    #[cfg(not(feature = "postgres"))]
    let _ = pool;
    #[cfg(feature = "postgres")]
    if let Pool::Postgres(pg) = pool {
        let table = cache_table("cc_public");
        let schema = cache_table("cc_tenant");
        cache_verb(pool, "createcachetable", &table).await;
        seed_expired(pool, &table).await;
        // Not a tenant schema: a plain session path, to test the cache-table lookup.
        rustango::testkit::sql::query(&format!("CREATE SCHEMA {schema}"))
            .execute(pg)
            .await
            .unwrap();
        let opts = (*pg.connect_options())
            .clone()
            .options([("search_path", format!("{schema},public"))]);
        let scoped = Pool::Postgres(
            rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .unwrap(),
        );
        let out = cache_verb(&scoped, "clearsessions", &table).await;
        assert!(out.contains("purged 1 expired row(s)"), "{out}");
        for sql in [
            format!("DROP SCHEMA {schema}"),
            format!("DROP TABLE {table}"),
        ] {
            rustango::testkit::sql::query(&sql)
                .execute(pg)
                .await
                .unwrap();
        }
    }
}

/// `clearsessions --table schema.table` finds and purges that table.
async fn clearsessions_on_a_schema_qualified_table(pool: &Pool) {
    let schema = match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => "public".to_owned(),
        rustango::sql::DialectKind::Sqlite => "main".to_owned(),
        rustango::sql::DialectKind::Mysql => {
            let rows: Vec<(String,)> =
                rustango::sql::raw_query_pool("SELECT DATABASE()", Vec::new(), pool)
                    .await
                    .unwrap();
            rows[0].0.clone()
        }
        _ => unreachable!("unhandled variant"),
    };
    let table = cache_table("cc_qualified");
    let name = format!("{schema}.{table}");
    cache_verb(pool, "createcachetable", &name).await;
    seed_expired(pool, &table).await;
    let out = cache_verb(pool, "clearsessions", &name).await;
    assert!(out.contains("purged 1 expired row(s)"), "{out}");
    // A schema that does not exist has no table, on every backend.
    let out = cache_verb(pool, "clearsessions", &format!("cc_no_schema.{table}")).await;
    assert!(out.contains("nothing to clear"), "{out}");
    rustango::sql::raw_execute_pool(&format!("DROP TABLE {table}"), Vec::new(), pool)
        .await
        .unwrap();
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        manage_connects_with_only_the_db_vars,
        the_chosen_style_is_the_one_migrated,
        tenant_flag_opens_the_tenant_pool,
        all_tenants_runs_every_tenant_past_a_failure,
        the_docs_remind_command_reads_its_arguments,
        check_reports_unapplied_and_unmade_migrations,
        migrate_target_names_each_direction,
        unfinished_migration_is_refused_until_faked,
        createeventstable_makes_the_table,
        clearsessions_without_a_cache_table_has_nothing_to_clear,
        clearsessions_finds_the_cache_table_through_the_search_path,
        clearsessions_on_a_schema_qualified_table,
    ],
}
