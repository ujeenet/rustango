//! The migrations the crate ships: in step with its models, and good for
//! making tables on a database that has only them.

#![cfg(feature = "tables")]
#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use std::path::Path;

use rustango::manage::migrate::run_with_writer;
use rustango::sql::Pool;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use rustango::testkit::matrix::{Backend, Needs, ScratchDb};
use rustango_dynmodels::{
    sync_migrations, DynColumn, DynIdent, DynModelSpec, ReflectOptions, TableEditor, TableRules,
};

async fn manage(pool: &Pool, dir: &Path, args: &[&str]) -> String {
    let mut out = Vec::new();
    let owned = args.iter().map(|a| (*a).to_owned());
    let done = run_with_writer(pool, dir, owned, &mut out).await;
    let out = String::from_utf8_lossy(&out).into_owned();
    done.unwrap_or_else(|e| panic!("{args:?}: {e}\n{out}"));
    out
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

/// Sync into a fresh project, migrate, and make a table.
async fn a_synced_project_makes_tables(pool: &Pool) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    let first = sync_migrations(&dir, pool).await.unwrap();
    assert!(!first.written.is_empty() && !first.marker_only, "{first:?}");
    let again = sync_migrations(&dir, pool).await.unwrap();
    assert!(again.written.is_empty(), "in place");
    manage(pool, &dir, &["dbmigrate", "apply"]).await;
    a_table_is_made(pool, &dir, &["dbmigrate", "make", "--check"]).await;
}

/// The way on MariaDB, which has no engine v2: `makemigrations` makes the
/// tables from the crate's models.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn an_engine_v1_project_makes_tables(pool: &Pool) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    if Needs::EngineV2.unmet(pool, "the crate's files").await {
        let synced = sync_migrations(&dir, pool).await.unwrap();
        assert!(
            synced.server_v1_only && synced.written.is_empty(),
            "{synced:?}"
        );
    }
    let made = manage(pool, &dir, &["makemigrations"]).await;
    assert!(made.contains(r#"CreateTable("dyn_table")"#), "{made}");
    manage(pool, &dir, &["migrate"]).await;
    a_table_is_made(pool, &dir, &["makemigrations"]).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_synced_project_makes_tables_on_sqlite() {
    let file = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}?mode=rwc", file.path().join("app.db").display());
    a_synced_project_makes_tables(&Pool::connect(&url).await.unwrap()).await;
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
    }
    pool.close().await;
    let db = ScratchDb::create(&url, "tapi_chain_v1").await;
    let pool = Pool::connect(db.url()).await.unwrap();
    an_engine_v1_project_makes_tables(&pool).await;
    pool.close().await;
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
