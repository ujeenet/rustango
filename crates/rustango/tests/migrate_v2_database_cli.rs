//! The v2 CLI's database selection, against independent SQLite files.

#![cfg(all(feature = "sqlite", feature = "manage"))]

use std::path::Path;

use rustango::migrate::MigrateError;
use rustango::orm::databases;
use rustango::sql::{sqlx, Pool};
use serde_json::{json, Value};

/// The alias registry is process-global.
fn aliases() -> &'static tokio::sync::Mutex<()> {
    static M: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn sqlite(root: &Path, name: &str) -> rustango::sql::SqlitePool {
    let url = format!("sqlite:{}?mode=rwc", root.join(name).display());
    rustango::sql::SqlitePool::connect(&url).await.unwrap()
}

async fn cli(pool: &Pool, dir: &Path, args: &[&str]) -> Result<String, MigrateError> {
    let args = std::iter::once("dbmigrate")
        .chain(args.iter().copied())
        .map(str::to_owned);
    let mut out = Vec::new();
    rustango::manage::migrate::run_with_writer(pool, dir, args, &mut out).await?;
    Ok(String::from_utf8(out).unwrap())
}

fn write_migration(dir: &Path, migration: Value) {
    let id = migration["id"].as_str().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{id}.json")), migration.to_string()).unwrap();
}

fn initial(app: &str, id: &str, table: &str, database: Option<&str>) -> Value {
    let target = if database.is_some() {
        "database"
    } else {
        "tenant"
    };
    let mut migration = json!({
        "engine": 2, "format": 1, "app": app, "id": id, "target": target,
        "operations": [{"op": "create_table", "v": 1, "table": {
            "name": table, "scope": target, "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                {"column": "label", "ty": "string", "max_length": 40, "nullable": false}
            ]
        }}]
    });
    if let Some(alias) = database {
        migration["database"] = json!(alias);
    }
    migration
}

async fn catalog(db: &rustango::sql::SqlitePool) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as("SELECT type, name, sql FROM sqlite_schema ORDER BY type, name")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn applied(db: &rustango::sql::SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT app || ':' || id FROM __rustango_migrations_v2 WHERE state = 'applied' ORDER BY seq")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn entries(db: &rustango::sql::SqlitePool) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT id, label FROM entries ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn entry_columns(db: &rustango::sql::SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info('entries') ORDER BY cid")
        .fetch_all(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn explicit_database_cli_targets_leave_other_databases_untouched() {
    let _aliases = aliases().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("migrations");
    let reports_dir = root.join("reports/migrations");
    write_migration(
        &dir,
        initial("project", "0001_primary", "primary_items", None),
    );
    write_migration(
        &reports_dir,
        initial("reports", "0001_entries", "entries", Some("reports")),
    );
    write_migration(
        &root.join("archive/migrations"),
        initial("archive", "0001_entries", "entries", Some("archive")),
    );
    write_migration(
        &reports_dir,
        json!({
            "engine": 2, "format": 1, "app": "reports", "id": "0002_reviewed",
            "target": "database", "database": "reports", "parents": ["0001_entries"],
            "operations": [{"op": "add_column", "v": 1, "table": "entries",
                "column": {"column": "reviewed", "ty": "i32", "nullable": true}}]
        }),
    );

    let primary = sqlite(root, "primary.db").await;
    let reports = sqlite(root, "reports.db").await;
    let archive = sqlite(root, "archive.db").await;
    let pool = primary.clone().into();
    databases::register("reports", reports.clone());
    databases::register("archive", archive.clone());

    let plan = cli(
        &pool,
        &dir,
        &[
            "apply",
            "reports:0001_entries",
            "--database",
            "reports",
            "--plan",
        ],
    )
    .await
    .unwrap();
    assert!(
        plan.contains("CREATE TABLE") && plan.contains("entries"),
        "{plan}"
    );
    assert!(!plan.contains("reviewed"), "{plan}");
    let typo = cli(&pool, &dir, &["apply", "--database", "repots"])
        .await
        .expect_err("an unregistered database alias");
    assert!(
        typo.to_string()
            .contains("database `repots` is not configured"),
        "{typo}"
    );
    assert!(catalog(&primary).await.is_empty());
    assert!(catalog(&reports).await.is_empty());
    assert!(catalog(&archive).await.is_empty());

    cli(&pool, &dir, &["apply", "project:0001_primary"])
        .await
        .unwrap();
    cli(
        &pool,
        &dir,
        &["apply", "archive:0001_entries", "--database", "archive"],
    )
    .await
    .unwrap();
    cli(
        &pool,
        &dir,
        &["apply", "reports:0001_entries", "--database", "reports"],
    )
    .await
    .unwrap();

    assert_eq!(applied(&primary).await, ["project:0001_primary"]);
    assert_eq!(applied(&archive).await, ["archive:0001_entries"]);
    assert_eq!(applied(&reports).await, ["reports:0001_entries"]);
    assert_eq!(
        cli(&pool, &dir, &["status", "--database", "reports"])
            .await
            .unwrap(),
        "[X] reports:0001_entries\n[ ] reports:0002_reviewed\n"
    );
    let primary_schema = catalog(&primary).await;
    let archive_schema = catalog(&archive).await;
    let reports_schema = catalog(&reports).await;

    for (db, label) in [(&reports, "reports-only"), (&archive, "archive-only")] {
        sqlx::query("INSERT INTO entries (id, label) VALUES (1, ?)")
            .bind(label)
            .execute(db)
            .await
            .unwrap();
    }

    let ambiguous = cli(
        &pool,
        &dir,
        &["apply", "0001_entries", "--database", "reports"],
    )
    .await
    .expect_err("a bare id shared by two apps");
    let error = ambiguous.to_string();
    assert!(
        error.contains("archive:0001_entries") && error.contains("reports:0001_entries"),
        "{error}"
    );

    for args in [
        &[
            "apply",
            "archive:0001_entries",
            "--database",
            "reports",
            "--plan",
        ][..],
        &["apply", "archive:0001_entries", "--database", "reports"],
    ] {
        let wrong = cli(&pool, &dir, args)
            .await
            .expect_err("a migration from another database");
        let error = wrong.to_string();
        assert!(
            error.contains("`archive:0001_entries`")
                && error.contains("database `reports`")
                && error.contains("nothing ran"),
            "{error}"
        );
        assert_eq!(catalog(&reports).await, reports_schema);
        assert_eq!(catalog(&archive).await, archive_schema);
        assert_eq!(catalog(&primary).await, primary_schema);
        assert_eq!(
            cli(&pool, &dir, &["status", "--database", "reports"])
                .await
                .unwrap(),
            "[X] reports:0001_entries\n[ ] reports:0002_reviewed\n"
        );
        assert_eq!(entries(&reports).await, [(1, "reports-only".to_owned())]);
        assert_eq!(entries(&archive).await, [(1, "archive-only".to_owned())]);
    }

    cli(&pool, &dir, &["apply", "--database", "reports"])
        .await
        .unwrap();
    assert_eq!(
        applied(&reports).await,
        ["reports:0001_entries", "reports:0002_reviewed"]
    );
    assert_eq!(entry_columns(&reports).await, ["id", "label", "reviewed"]);

    // An alias target reads its own ledger, `--database` or not.
    for database in [&[][..], &["--database", "reports"]] {
        let back = cli(
            &pool,
            &dir,
            &[&["apply", "reports:0001_entries"][..], database].concat(),
        )
        .await
        .expect_err("an applied target with later rows");
        assert!(
            back.to_string().contains("--allow-rollback")
                && back.to_string().contains("reports:0002_reviewed"),
            "{back}"
        );
        assert_eq!(
            cli(
                &pool,
                &dir,
                &[&["apply", "reports:0002_reviewed"][..], database].concat()
            )
            .await
            .unwrap(),
            "Nothing to apply.\n"
        );
    }
    assert_eq!(
        applied(&reports).await,
        ["reports:0001_entries", "reports:0002_reviewed"]
    );
    assert_eq!(entry_columns(&reports).await, ["id", "label", "reviewed"]);

    let plan = cli(
        &pool,
        &dir,
        &[
            "down",
            "--database",
            "reports",
            "--to",
            "reports:0001_entries",
            "--plan",
        ],
    )
    .await
    .unwrap();
    assert!(
        plan.contains("DROP COLUMN") && plan.contains("reviewed"),
        "{plan}"
    );
    assert_eq!(
        applied(&reports).await,
        ["reports:0001_entries", "reports:0002_reviewed"]
    );
    assert_eq!(entry_columns(&reports).await, ["id", "label", "reviewed"]);
    let down = cli(
        &pool,
        &dir,
        &[
            "down",
            "--database",
            "reports",
            "--to",
            "reports:0001_entries",
        ],
    )
    .await
    .unwrap();
    assert_eq!(down, "Rolled back 0002_reviewed\n");
    assert_eq!(entry_columns(&reports).await, ["id", "label"]);
    assert_eq!(applied(&reports).await, ["reports:0001_entries"]);
    cli(&pool, &dir, &["apply", "--database", "reports"])
        .await
        .unwrap();
    assert_eq!(
        applied(&reports).await,
        ["reports:0001_entries", "reports:0002_reviewed"]
    );

    assert_eq!(entries(&reports).await, [(1, "reports-only".to_owned())]);
    assert_eq!(entries(&archive).await, [(1, "archive-only".to_owned())]);
    assert_eq!(catalog(&primary).await, primary_schema);
    assert_eq!(catalog(&archive).await, archive_schema);
    assert_eq!(applied(&primary).await, ["project:0001_primary"]);
    assert_eq!(applied(&archive).await, ["archive:0001_entries"]);
}

fn add_column(app: &str, id: &str, parent: &str, column: &str, database: Option<&str>) -> Value {
    let (table, target) = match database {
        Some(_) => ("entries", "database"),
        None => ("primary_items", "tenant"),
    };
    let mut migration = json!({
        "engine": 2, "format": 1, "app": app, "id": id, "target": target, "parents": [parent],
        "operations": [{"op": "add_column", "v": 1, "table": table,
            "column": {"column": column, "ty": "i32", "nullable": true}}]
    });
    if let Some(alias) = database {
        migration["database"] = json!(alias);
    }
    migration
}

/// `apply <app>:<id>` runs that file and its ancestors only: pending files
/// on the default database and on another alias stay pending.
#[tokio::test]
async fn a_qualified_target_leaves_other_databases_pending() {
    let _aliases = aliases().lock().await;
    for (tag, explicit) in [("q1", false), ("q2", true)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("migrations");
        let (reports_alias, archive_alias) = (format!("{tag}_reports"), format!("{tag}_archive"));
        let reports_dir = root.join("reports/migrations");
        let archive_dir = root.join("archive/migrations");
        write_migration(
            &dir,
            initial("project", "0001_primary", "primary_items", None),
        );
        write_migration(
            &reports_dir,
            initial("reports", "0001_entries", "entries", Some(&reports_alias)),
        );
        write_migration(
            &archive_dir,
            initial("archive", "0001_entries", "entries", Some(&archive_alias)),
        );
        let primary = sqlite(root, "primary.db").await;
        let reports = sqlite(root, "reports.db").await;
        let archive = sqlite(root, "archive.db").await;
        let pool = primary.clone().into();
        databases::register(reports_alias.as_str(), reports.clone());
        databases::register(archive_alias.as_str(), archive.clone());
        cli(&pool, &dir, &["apply"]).await.unwrap();

        write_migration(
            &dir,
            add_column(
                "project",
                "0002_more",
                "0001_primary",
                "primary_extra",
                None,
            ),
        );
        write_migration(
            &archive_dir,
            add_column(
                "archive",
                "0002_archived",
                "0001_entries",
                "archive_extra",
                Some(&archive_alias),
            ),
        );
        write_migration(
            &reports_dir,
            add_column(
                "reports",
                "0002_reviewed",
                "0001_entries",
                "reviewed",
                Some(&reports_alias),
            ),
        );
        write_migration(
            &reports_dir,
            add_column(
                "reports",
                "0003_publish",
                "0002_reviewed",
                "published",
                Some(&reports_alias),
            ),
        );
        let mut args = vec!["apply", "reports:0003_publish"];
        if explicit {
            args.extend(["--database", reports_alias.as_str()]);
        }
        let plan = cli(&pool, &dir, &[&args[..], &["--plan"]].concat())
            .await
            .unwrap();
        assert!(plan.contains("published"), "{tag}: {plan}");
        assert!(
            !plan.contains("archive_extra") && !plan.contains("primary_extra"),
            "{tag}: {plan}"
        );
        cli(&pool, &dir, &args).await.unwrap();

        assert_eq!(
            applied(&reports).await,
            [
                "reports:0001_entries",
                "reports:0002_reviewed",
                "reports:0003_publish"
            ],
            "{tag}"
        );
        assert_eq!(applied(&archive).await, ["archive:0001_entries"], "{tag}");
        assert_eq!(applied(&primary).await, ["project:0001_primary"], "{tag}");
        assert_eq!(entry_columns(&archive).await, ["id", "label"], "{tag}");

        // Still pending, not lost: a plain apply runs them.
        cli(&pool, &dir, &["apply"]).await.unwrap();
        assert_eq!(
            applied(&archive).await,
            ["archive:0001_entries", "archive:0002_archived"],
            "{tag}"
        );
        assert_eq!(
            applied(&primary).await,
            ["project:0001_primary", "project:0002_more"],
            "{tag}"
        );
    }
}

/// Two aliases, `dep_reports` and `dep_archive`, each with one pending
/// `entries` file, and a default database with one.
struct Lab {
    _tmp: tempfile::TempDir,
    dir: std::path::PathBuf,
    reports_dir: std::path::PathBuf,
    archive_dir: std::path::PathBuf,
    pool: Pool,
    primary: rustango::sql::SqlitePool,
    reports: rustango::sql::SqlitePool,
    archive: rustango::sql::SqlitePool,
}

const R: &str = "dep_reports";
const A: &str = "dep_archive";

async fn lab() -> Lab {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("migrations");
    let reports_dir = root.join("reports/migrations");
    let archive_dir = root.join("archive/migrations");
    write_migration(
        &dir,
        initial("project", "0001_primary", "primary_items", None),
    );
    write_migration(
        &reports_dir,
        initial("reports", "0001_entries", "entries", Some(R)),
    );
    write_migration(
        &archive_dir,
        initial("archive", "0001_entries", "entries", Some(A)),
    );
    let primary = sqlite(root, "primary.db").await;
    let reports = sqlite(root, "reports.db").await;
    let archive = sqlite(root, "archive.db").await;
    databases::register(R, reports.clone());
    databases::register(A, archive.clone());
    Lab {
        pool: primary.clone().into(),
        _tmp: tmp,
        dir,
        reports_dir,
        archive_dir,
        primary,
        reports,
        archive,
    }
}

/// `down --to` on a database with no ledger refuses and writes nothing,
/// on the default database and on an alias, planned or not.
#[tokio::test]
async fn down_to_on_an_empty_database_writes_nothing() {
    let _aliases = aliases().lock().await;
    let l = lab().await;
    for flags in [&["--plan"][..], &[]] {
        for (target, db) in [
            ("project:0001_primary", None),
            ("reports:0001_entries", Some(R)),
        ] {
            let mut args = vec!["down", "--to", target];
            if let Some(db) = db {
                args.extend(["--database", db]);
            }
            args.extend(flags);
            cli(&l.pool, &l.dir, &args)
                .await
                .expect_err("nothing to roll back to");
        }
        assert!(catalog(&l.primary).await.is_empty(), "{flags:?}");
        assert!(catalog(&l.reports).await.is_empty(), "{flags:?}");
    }
}

/// `sql <id>` refuses a bare id two apps have, as `apply` does.
#[tokio::test]
async fn sql_refuses_an_id_two_apps_share() {
    let _aliases = aliases().lock().await;
    let l = lab().await;
    let e = cli(
        &l.pool,
        &l.dir,
        &["sql", "0001_entries", "--dialect", "sqlite"],
    )
    .await
    .expect_err("a bare id two apps share")
    .to_string();
    assert!(
        e.contains("archive:0001_entries") && e.contains("reports:0001_entries"),
        "{e}"
    );
    let one = cli(
        &l.pool,
        &l.dir,
        &["sql", "reports:0001_entries", "--dialect", "sqlite"],
    )
    .await
    .unwrap();
    assert!(one.contains("CREATE TABLE"), "{one}");
}

/// Applied: every `0001`, and `reports:0002_reviewed`. Pending:
/// `archive:0002_archived` and `reports:0003_publish`, which depends on it.
async fn lab_with_a_cross_alias_dependency() -> Lab {
    let l = lab().await;
    write_migration(
        &l.reports_dir,
        add_column(
            "reports",
            "0002_reviewed",
            "0001_entries",
            "reviewed",
            Some(R),
        ),
    );
    cli(&l.pool, &l.dir, &["apply"]).await.unwrap();
    write_migration(
        &l.archive_dir,
        add_column(
            "archive",
            "0002_archived",
            "0001_entries",
            "archived",
            Some(A),
        ),
    );
    let mut publish = add_column(
        "reports",
        "0003_publish",
        "0002_reviewed",
        "published",
        Some(R),
    );
    publish["depends_on"] = json!(["archive:0002_archived"]);
    write_migration(&l.reports_dir, publish);
    l
}

/// A run on one alias (`--database`) refuses a pending dependency on
/// another alias before it writes; without `--database` the dependency is
/// an ancestor and runs first.
#[tokio::test]
async fn a_pending_dependency_on_another_alias_is_refused() {
    let _aliases = aliases().lock().await;
    let l = lab_with_a_cross_alias_dependency().await;
    let archive_schema = catalog(&l.archive).await;
    let reports_schema = catalog(&l.reports).await;
    for args in [
        &["apply", "reports:0003_publish", "--database", R, "--plan"][..],
        &["apply", "reports:0003_publish", "--database", R],
        &["apply", "--database", R],
    ] {
        let e = cli(&l.pool, &l.dir, args)
            .await
            .expect_err("a pending dependency on another database")
            .to_string();
        assert!(
            e.contains("archive:0002_archived") && e.contains(A) && e.contains("nothing ran"),
            "{args:?}: {e}"
        );
        assert_eq!(catalog(&l.reports).await, reports_schema, "{args:?}");
        assert_eq!(catalog(&l.archive).await, archive_schema, "{args:?}");
    }
    let out = cli(&l.pool, &l.dir, &["apply", "reports:0003_publish"])
        .await
        .unwrap();
    assert_eq!(out, "Applied 0002_archived\nApplied 0003_publish\n");
    assert_eq!(
        entry_columns(&l.reports).await,
        ["id", "label", "reviewed", "published"]
    );
}

/// `squash --prune --app <app>` of an alias app reads that alias's ledger.
#[tokio::test]
async fn prune_reads_the_alias_ledger() {
    let _aliases = aliases().lock().await;
    let l = lab_with_a_cross_alias_dependency().await;
    cli(&l.pool, &l.dir, &["apply"]).await.unwrap();
    cli(
        &l.pool,
        &l.dir,
        &["squash", "reports", "0001_entries..0002_reviewed"],
    )
    .await
    .unwrap();
    let prune = ["squash", "--prune", "0002_squash", "--app", "reports"];
    cli(&l.pool, &l.dir, &prune)
        .await
        .expect_err("the alias has not recorded the checkpoint");
    assert!(l.reports_dir.join("0001_entries.json").is_file());
    cli(&l.pool, &l.dir, &["apply", "--database", R])
        .await
        .unwrap();
    cli(&l.pool, &l.dir, &prune).await.unwrap();
    assert!(!l.reports_dir.join("0001_entries.json").exists());
    assert!(l.reports_dir.join("0002_squash.json").is_file());
}

/// `make --rebase --app <app>` of an alias app reads that alias's ledger:
/// a leaf the alias ran is refused, the other one moves.
#[tokio::test]
async fn rebase_reads_the_alias_ledger() {
    let _aliases = aliases().lock().await;
    let l = lab().await;
    write_migration(
        &l.reports_dir,
        add_column(
            "reports",
            "0002_reviewed",
            "0001_entries",
            "reviewed",
            Some(R),
        ),
    );
    cli(&l.pool, &l.dir, &["apply"]).await.unwrap();
    write_migration(
        &l.reports_dir,
        add_column(
            "reports",
            "0002_flagged",
            "0001_entries",
            "flagged",
            Some(R),
        ),
    );
    let e = cli(
        &l.pool,
        &l.dir,
        &["make", "--rebase", "0002_reviewed", "--app", "reports"],
    )
    .await
    .expect_err("the alias ran it")
    .to_string();
    assert!(e.contains("a database already ran it"), "{e}");
    assert!(l.reports_dir.join("0002_reviewed.json").is_file());
    let out = cli(
        &l.pool,
        &l.dir,
        &["make", "--rebase", "0002_flagged", "--app", "reports"],
    )
    .await
    .unwrap();
    assert!(out.starts_with("Moved 0002_flagged to "), "{out}");
    assert!(!l.reports_dir.join("0002_flagged.json").exists());
}

/// `apply --database=<alias>` is `apply --database <alias>`: no other
/// database is touched.
#[tokio::test]
async fn apply_with_an_equals_sign_stays_on_its_database() {
    let _aliases = aliases().lock().await;
    let l = lab().await;
    let on_reports = format!("--database={R}");
    cli(&l.pool, &l.dir, &["apply", &on_reports]).await.unwrap();
    assert_eq!(applied(&l.reports).await, ["reports:0001_entries"]);
    assert!(catalog(&l.primary).await.is_empty(), "the main one ran");
    assert!(catalog(&l.archive).await.is_empty(), "the archive ran");
}

/// `down --database=<alias>` rolls back that database, never the main one.
#[tokio::test]
async fn down_with_an_equals_sign_stays_on_its_database() {
    let _aliases = aliases().lock().await;
    let l = lab().await;
    cli(&l.pool, &l.dir, &["apply"]).await.unwrap();
    let on_reports = format!("--database={R}");
    cli(&l.pool, &l.dir, &["down", &on_reports]).await.unwrap();
    assert_eq!(applied(&l.primary).await, ["project:0001_primary"]);
    assert_eq!(applied(&l.archive).await, ["archive:0001_entries"]);
    assert!(applied(&l.reports).await.is_empty());
}

/// Every other verb reads `--flag=value` as `--flag value` too.
#[tokio::test]
async fn the_other_verbs_read_an_equals_sign() {
    let _aliases = aliases().lock().await;
    let l = lab().await;
    cli(&l.pool, &l.dir, &["apply", "--database", R])
        .await
        .unwrap();
    for (verb, flag, value) in [
        (&["status"][..], "--database", R),
        (&["sql", "reports:0001_entries"], "--dialect", "mysql"),
        (&["check", "--offline"], "--backends", "nope"),
        (&["apply"], "--max-duration", "nope"),
        (&["make"], "--rebase", "9999_nope"),
        (&["squash"], "--prune", "9999_nope"),
    ] {
        let ran = |flags: Vec<String>| {
            let args: Vec<String> = verb.iter().map(|v| (*v).to_owned()).chain(flags).collect();
            let l = &l;
            async move {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                cli(&l.pool, &l.dir, &args).await.map_err(|e| e.to_string())
            }
        };
        let bare = ran(Vec::new()).await;
        let spaced = ran(vec![flag.to_owned(), value.to_owned()]).await;
        let joined = ran(vec![format!("{flag}={value}")]).await;
        assert_ne!(spaced, bare, "{verb:?} {flag} does nothing here");
        assert_eq!(joined, spaced, "{verb:?} {flag}");
    }
}

/// Two leaves in an app of a configured database: `--rebase=<id>` moves one,
/// `--merge` joins them.
#[tokio::test]
async fn two_leaves_of_an_alias_app_rebase_or_merge() {
    let _aliases = aliases().lock().await;
    for (args, made) in [
        (["make", "--rebase=0002_b", "--app=reports"], "0003_b.json"),
        (["make", "--merge", "--app=reports"], "0003_merge.json"),
    ] {
        let l = lab().await;
        for (id, column) in [("0002_a", "a"), ("0002_b", "b")] {
            write_migration(
                &l.reports_dir,
                add_column("reports", id, "0001_entries", column, Some(R)),
            );
        }
        cli(&l.pool, &l.dir, &args)
            .await
            .unwrap_or_else(|e| panic!("{args:?}: {e}"));
        assert!(l.reports_dir.join(made).is_file(), "{args:?}");
        cli(&l.pool, &l.dir, &["apply"]).await.unwrap();
    }
}
