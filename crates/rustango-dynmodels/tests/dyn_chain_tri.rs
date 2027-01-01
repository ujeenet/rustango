//! The migrations the crate ships: in step with its models, and good for
//! making tables on a database that has only them.

#![cfg(feature = "tables")]
#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use serde_json::Value;
use std::path::Path;

use chrono::{DateTime, Utc};
use rustango::manage::migrate::run_with_writer;
use rustango::migrate::library::{Library, SyncReport};
use rustango::sql::{raw_execute_pool, Pool};
use rustango::testkit::matrix::{drop_table, Needs};
#[cfg(any(feature = "postgres", feature = "mysql"))]
use rustango::testkit::matrix::{Backend, ScratchDb};
use rustango::Auto;
use rustango_dynmodels::{
    sync_migrations, DynColumn, DynIdent, DynModelSpec, ReflectOptions, TableEditor, TableRules,
    MIGRATIONS,
};

async fn manage(pool: &Pool, dir: &Path, args: &[&str]) -> String {
    let done = try_manage(pool, dir, args).await;
    done.unwrap_or_else(|e| panic!("{args:?}: {e}"))
}

/// The output, or the error with the output after it.
async fn try_manage(pool: &Pool, dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut out = Vec::new();
    let owned = args.iter().map(|a| (*a).to_owned());
    let done = run_with_writer(pool, dir, owned, &mut out).await;
    let out = String::from_utf8_lossy(&out).into_owned();
    done.map_err(|e| format!("{e}\n{out}"))?;
    Ok(out)
}

/// A changed model needs a new migration, made with `examples/manage.rs`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_shipped_files_match_the_models() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations_v2/migrations");
    let check = ["dbmigrate", "make", "--check", "--app", "dyn"];
    manage(&pool, &dir, &check).await;
}

/// A new table, and the project's migrations do not see it.
async fn a_table_is_made(pool: &Pool, dir: &Path, make: &[&str]) {
    let e = TableEditor::new(&TableRules::new("ud_").unwrap(), pool).unwrap();
    let id = DynColumn::id(DynIdent::column("id").unwrap());
    let spec = DynModelSpec::new(DynIdent::new("ud_t").unwrap(), vec![id]);
    e.create(&spec, "T").await.unwrap();
    let m = e.model("ud_t", ReflectOptions::default()).await.unwrap();
    m.insert(&serde_json::Map::new(), pool).await.unwrap();
    let made = manage(pool, dir, make).await;
    assert!(!made.contains("ud_t"), "{made}");
    assert!(e.model("ud_t", ReflectOptions::default()).await.is_ok());
}

/// The crate's files, with those of the crate it builds on.
async fn synced(dir: &Path, pool: &Pool) -> SyncReport {
    #[cfg(feature = "schedules")]
    rustango_schedules::sync_migrations(dir, pool)
        .await
        .unwrap();
    sync_migrations(dir, pool).await.unwrap()
}

/// Sync into a fresh project, migrate, and make a table.
async fn a_synced_project_makes_tables(pool: &Pool) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    let first = synced(&dir, pool).await;
    assert!(!first.written.is_empty() && !first.marker_only, "{first:?}");
    let again = synced(&dir, pool).await;
    assert!(again.written.is_empty(), "in place");
    manage(pool, &dir, &["dbmigrate", "apply"]).await;
    a_table_is_made(pool, &dir, &["dbmigrate", "make", "--check"]).await;
}

/// `dyn_table` as the first two files make it.
#[derive(rustango::Model)]
#[rustango(table = "dyn_table", app = "old", managed = false)]
pub struct OldTable {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 63)]
    name: String,
    #[rustango(max_length = 16)]
    kind: String,
    format: i32,
    #[rustango(max_length = 100)]
    label: String,
    #[rustango(max_length = 16)]
    state: String,
    version: i64,
    spec: Value,
    query: Option<Value>,
    pending: Option<Value>,
    #[rustango(auto_now_add)]
    created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now)]
    updated_at: Auto<DateTime<Utc>>,
}

/// A database made with the first two files, with a table in it, takes the
/// rest and keeps the table.
async fn an_older_database_moves_on(pool: &Pool) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    assert!(MIGRATIONS[1].0.starts_with("0002") && MIGRATIONS.len() > 2);
    let older = Library::new("rustango-dynmodels", "0.0.9", &MIGRATIONS[..2]).unwrap();
    older.sync_on(&dir, pool).await.unwrap();
    manage(pool, &dir, &["dbmigrate", "apply"]).await;
    let id = DynColumn::id(DynIdent::column("id").unwrap());
    let spec = DynModelSpec::new(DynIdent::new("ud_old").unwrap(), vec![id]);
    let mut old = OldTable {
        id: Auto::default(),
        name: "ud_old".into(),
        kind: "table".into(),
        format: 1,
        label: "Old".into(),
        state: "ready".into(),
        version: 1,
        spec: serde_json::to_value(&spec).unwrap(),
        query: None,
        pending: None,
        created_at: Auto::default(),
        updated_at: Auto::default(),
    };
    old.insert(pool).await.unwrap();

    synced(&dir, pool).await;
    manage(pool, &dir, &["dbmigrate", "apply"]).await;
    let e = TableEditor::new(&TableRules::new("ud_").unwrap(), pool).unwrap();
    let kept = e.get("ud_old").await.unwrap();
    assert_eq!((kept.label.as_str(), kept.version), ("Old", 1));
    assert_eq!(kept.table_spec().unwrap(), spec);
    a_table_is_made(pool, &dir, &["dbmigrate", "make", "--check"]).await;
}

/// How far an engine v1 project's tables are when it moves to engine v2.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Made {
    /// By the crate's models of today.
    Now,
    /// By those of the release that shipped the first two files.
    Before,
    /// By no release.
    ByHand,
}

const EVERY_START: [Made; 3] = [Made::Now, Made::Before, Made::ByHand];

/// Bring the tables of today back to `made`.
async fn turn_back(pool: &Pool, made: Made) {
    let statements: &[&str] = match made {
        Made::Now => &[],
        Made::Before => &[
            "ALTER TABLE dyn_table RENAME COLUMN formulas TO query",
            "ALTER TABLE dyn_import DROP COLUMN seen",
        ],
        Made::ByHand => &["ALTER TABLE dyn_table RENAME COLUMN label TO title"],
    };
    for sql in statements {
        raw_execute_pool(sql, Vec::new(), pool).await.unwrap();
    }
    if made == Made::Before {
        for table in ["dyn_refresh", "dyn_upload", "dyn_function"] {
            drop_table(pool, table).await;
        }
    }
}

/// From engine v1 to v2: the crate's chain takes the tables over, with
/// their rows, and a rollback leaves them there.
async fn the_project_moves_to_engine_v2(pool: &Pool, dir: &Path, made: Made) {
    let first = synced(dir, pool).await;
    assert!(first.marker_only && first.taken.len() == 6, "{first:?}");
    manage(pool, dir, &["dbmigrate", "adopt"]).await;
    let files = synced(dir, pool).await;
    assert!(!files.written.is_empty() && !files.marker_only, "{files:?}");
    turn_back(pool, made).await;

    let plan = manage(pool, dir, &["dbmigrate", "apply", "--plan"]).await;
    assert!(plan.contains("0001_initial"), "{made:?}: {plan}");
    let apply = ["dbmigrate", "apply"];
    if made == Made::ByHand {
        let why = try_manage(pool, dir, &apply).await.unwrap_err();
        for part in ["`dyn`", "label", "title", "makemigrations"] {
            assert!(why.contains(part), "{part}: {why}");
        }
        let back = "ALTER TABLE dyn_table RENAME COLUMN title TO label";
        raw_execute_pool(back, Vec::new(), pool).await.unwrap();
    }
    manage(pool, dir, &apply).await;
    in_step(pool, dir, made).await;

    let down = [
        "dbmigrate",
        "down",
        "--to",
        "0002_adopt",
        "--accept-data-loss",
    ];
    manage(pool, dir, &down).await;
    manage(pool, dir, &apply).await;
    in_step(pool, dir, made).await;
}

/// The tables are as the files make them, and the table made on engine v1
/// is listed and has its row.
async fn in_step(pool: &Pool, dir: &Path, made: Made) {
    manage(pool, dir, &["dbmigrate", "check", "--drift"]).await;
    manage(pool, dir, &["dbmigrate", "make", "--check"]).await;
    let e = TableEditor::new(&TableRules::new("ud_").unwrap(), pool).unwrap();
    let kept = e.get("ud_t").await.unwrap();
    assert_eq!(kept.label, "T", "{made:?}");
    let m = e.model("ud_t", ReflectOptions::default()).await.unwrap();
    let rows = m.objects().count(pool).await.unwrap();
    assert_eq!(rows, 1, "{made:?}");
}

/// The way on MariaDB, which has no engine v2: `makemigrations` makes the
/// tables from the crate's models. Elsewhere the project can move on.
async fn an_engine_v1_project_makes_tables(pool: &Pool, start: Made) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let engine_v2 = !Needs::EngineV2.unmet(pool, "the crate's files").await;
    if !engine_v2 {
        let synced = synced(&dir, pool).await;
        assert!(
            synced.server_v1_only && synced.written.is_empty(),
            "{synced:?}"
        );
    }
    let made = manage(pool, &dir, &["makemigrations"]).await;
    assert!(made.contains(r#"CreateTable("dyn_table")"#), "{made}");
    manage(pool, &dir, &["migrate"]).await;
    a_table_is_made(pool, &dir, &["makemigrations"]).await;
    if engine_v2 {
        the_project_moves_to_engine_v2(pool, &dir, start).await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_synced_project_makes_tables_on_sqlite() {
    let file = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}?mode=rwc", file.path().join("app.db").display());
    a_synced_project_makes_tables(&Pool::connect(&url).await.unwrap()).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_older_database_moves_on_on_sqlite() {
    let file = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}?mode=rwc", file.path().join("app.db").display());
    an_older_database_moves_on(&Pool::connect(&url).await.unwrap()).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_engine_v1_project_makes_tables_on_sqlite() {
    for start in EVERY_START {
        let file = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", file.path().join("app.db").display());
        let pool = Pool::connect(&url).await.unwrap();
        an_engine_v1_project_makes_tables(&pool, start).await;
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn on_a_server(backend: Backend) {
    let test = "a_synced_project_makes_tables";
    let Some(url) = backend.admin_url(test) else {
        return;
    };
    let db = ScratchDb::create(&url, "tapi_chain").await;
    let pool = Pool::connect(db.url()).await.unwrap();
    if !Needs::EngineV2.unmet(&pool, test).await {
        a_synced_project_makes_tables(&pool).await;
        pool.close().await;
        let db = ScratchDb::create(&url, "tapi_chain_old").await;
        let pool = Pool::connect(db.url()).await.unwrap();
        an_older_database_moves_on(&pool).await;
    }
    pool.close().await;
    for start in EVERY_START {
        let db = ScratchDb::create(&url, "tapi_chain_v1").await;
        let pool = Pool::connect(db.url()).await.unwrap();
        an_engine_v1_project_makes_tables(&pool, start).await;
        pool.close().await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_synced_project_makes_tables_on_postgres() {
    on_a_server(Backend::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_synced_project_makes_tables_on_mysql() {
    on_a_server(Backend::MySql).await;
}
