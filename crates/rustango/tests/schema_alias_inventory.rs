//! The whole model inventory: one table name takes one schema; engine v2
//! runs beside a managed model in another database, and SQLite refuses a
//! file that places one.

#![cfg(all(feature = "sqlite", feature = "tenancy"))]

use rustango::sql::{Auto, SchemaAliasError};
use rustango::Model;

/// Managed, in the tenant's `warehouse` sibling.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sai_far", schema = "warehouse")]
pub struct Far {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

/// `sai_kinds` in `warehouse` here ...
#[derive(Model, Debug, Clone)]
#[rustango(table = "sai_kinds", schema = "warehouse", managed = false)]
pub struct Kind {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

/// ... and in the own database here: two places under one name.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sai_kinds", managed = false)]
pub struct KindLocal {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

#[test]
fn install_refuses_one_table_in_two_schemas() {
    let rule = rustango::tenancy::SchemaAliasRule::new(
        r"(?P<prefix>deep_[0-9a-f]{12})_web",
        rustango::tenancy::NoTenant::Error,
        [("warehouse", "{prefix}_dw")],
    )
    .unwrap();
    let e = rustango::tenancy::install_schema_aliases(rule).unwrap_err();
    assert!(
        matches!(&e, SchemaAliasError::TwoSchemas { table, model, other, .. }
            if table == "sai_kinds" && model == "Kind" && other == "KindLocal"),
        "{e:?}"
    );
}

/// A v2 project: one migration with `ops`.
fn v2_project(root: &std::path::Path, ops: &str) -> std::path::PathBuf {
    let dir = root.join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("0001_initial.json"),
        format!(
            r#"{{"app": "project", "engine": 2, "format": 1, "id": "0001_initial",
                "target": "tenant", "operations": {ops}}}"#
        ),
    )
    .unwrap();
    dir
}

async fn dbmigrate(
    pool: &rustango::sql::Pool,
    dir: &std::path::Path,
    verb: &str,
) -> Result<(), String> {
    rustango::manage::migrate::run_with_writer(
        pool,
        dir,
        ["dbmigrate".to_owned(), verb.to_owned()],
        &mut Vec::new(),
    )
    .await
    .map_err(|e| e.to_string())
}

/// A model in another database no longer blocks engine v2: the files
/// decide where tables go.
#[tokio::test]
async fn engine_v2_runs_beside_a_model_in_another_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path(), "[]");
    let url = format!("sqlite:{}?mode=rwc", tmp.path().join("db.sqlite").display());
    let pool = rustango::sql::Pool::connect(&url).await.unwrap();
    for verb in ["apply", "status"] {
        dbmigrate(&pool, &dir, verb)
            .await
            .unwrap_or_else(|e| panic!("{verb}: {e}"));
    }
}

/// SQLite holds one schema: a file that places a table is refused before
/// any statement.
#[tokio::test]
async fn engine_v2_refuses_a_placed_file_on_sqlite() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(
        tmp.path(),
        r#"[{"op": "create_table", "v": 2, "table": {"name": "sai_far", "scope": "tenant",
            "schema": "warehouse", "fields": [{"column": "id", "ty": "i64",
            "primary_key": true, "nullable": false}]}}]"#,
    );
    let url = format!("sqlite:{}?mode=rwc", tmp.path().join("db.sqlite").display());
    let pool = rustango::sql::Pool::connect(&url).await.unwrap();
    let e = dbmigrate(&pool, &dir, "apply").await.unwrap_err();
    assert!(e.contains("MV2-E035"), "{e}");
    let lite = rustango::sql::sqlx::SqlitePool::connect(&url)
        .await
        .unwrap();
    let tables: Vec<(String,)> =
        rustango::sql::sqlx::query_as("SELECT name FROM sqlite_master WHERE name = 'sai_far'")
            .fetch_all(&lite)
            .await
            .unwrap();
    assert!(tables.is_empty());
}

/// Fleet boot runs the registry and every tenant beside it too.
#[tokio::test]
async fn engine_v2_fleet_runs_beside_a_model_in_another_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path(), "[]");
    let url = format!(
        "sqlite:{}?mode=rwc",
        tmp.path().join("reg.sqlite").display()
    );
    let pool = rustango::sql::sqlx::SqlitePool::connect(&url)
        .await
        .unwrap();
    rustango::server::Builder::<rustango::sql::sqlx::Sqlite>::from_pool(pool, url, "localhost")
        .migrate(&dir)
        .await
        .map(drop)
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Boot runs engine v2 and serves beside a managed model in another
/// database: the files decide where tables go.
#[cfg(all(feature = "runserver", feature = "config"))]
#[test]
fn engine_v2_boot_migrates_and_serves_beside_a_placed_model() {
    use std::io::{Read as _, Write as _};
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(
        tmp.path(),
        r#"[{"op": "create_table", "v": 1, "table": {"name": "sai_near", "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]"#,
    );
    let db = tmp.path().join("db.sqlite");
    let url = format!("sqlite:{}?mode=rwc", db.display());
    // The env beats settings: a live run's DATABASE_URL must not leak in.
    std::env::set_var("DATABASE_URL", &url);
    let mut s = rustango::config::Settings::default();
    s.database.url = Some(url);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (tx, rx) = std::sync::mpsc::channel();
    // `Cli`'s serve future is not `Send`: a thread and runtime of its own.
    std::thread::spawn(move || {
        let r = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(
                rustango::manage::Cli::new()
                    .with_settings(&s)
                    .with_health()
                    .bind(format!("127.0.0.1:{port}"))
                    .migrations_dir(dir)
                    .run_with_args(vec!["runserver".into()]),
            );
        let _ = tx.send(r.map_err(|e| e.to_string()));
    });
    // Boot binds first and answers `/ready` 503 until it has migrated.
    let ready = (0..600).any(|_| {
        if let Ok(r) = rx.try_recv() {
            panic!("boot ended instead of serving: {r:?}");
        }
        let ok = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok_and(|mut c| {
            let _ =
                c.write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut buf = [0u8; 12];
            c.read_exact(&mut buf).is_ok() && buf.starts_with(b"HTTP/1.1 200")
        });
        if !ok {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        ok
    });
    assert!(ready, "boot was not ready within 60s");
    let tables: Vec<(String,)> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let url = format!("sqlite:{}", db.display());
            let lite = rustango::sql::sqlx::SqlitePool::connect(&url)
                .await
                .unwrap();
            rustango::sql::sqlx::query_as("SELECT name FROM sqlite_master WHERE name = 'sai_near'")
                .fetch_all(&lite)
                .await
                .unwrap()
        });
    assert_eq!(tables.len(), 1, "boot serves only once migrated");
}
