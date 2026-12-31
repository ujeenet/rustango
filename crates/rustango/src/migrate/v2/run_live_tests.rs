//! The v2 runner on PG, MySQL and SQLite: apply, roll back, re-apply;
//! edited files; crash and resume; lock exclusion; adopt and the
//! per-database switch. Each test gets a database of its own.

use super::super::check::{tests, Severity};
use super::super::perf_tests::Rng;
use super::super::render::Place;
use super::super::session::Session;
use super::super::squash::PruneGate;
use super::super::{
    adopt, catalog, check, cli, format, load, probe, session, squash, step, testing,
};
use crate::core::{FieldSchema, ModelSchema, ModelScope, SqlValue};
use crate::migrate::file::Migration;
use crate::migrate::library::Library;
use crate::migrate::make::SystemChain;
use crate::migrate::{
    ensure, file, runner, LockScope, MigrateExit, MigrationScope, SchemaSnapshot, TableLockTimeout,
};
use crate::orm::databases;
#[cfg(feature = "sqlite")]
use crate::sql::sqlx::SqliteConnection;
use crate::testkit::matrix;
use crate::{migrate, sql, Auto};
use chrono::NaiveDate;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{atomic, Arc};
#[cfg(feature = "sqlite")]
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs, future, process};
use tokio::sync::oneshot;

use serde_json::{json, Value};

use super::*;
use crate::sql::{mysql, raw_execute_pool, raw_query_pool, DialectKind, ExecError, Pool};

/// A database of the test's own; `Drop` removes a server database.
struct Db {
    pool: Pool,
    url: String,
    drop: Option<(String, String)>,
    _dir: tempfile::TempDir,
}

impl Drop for Db {
    fn drop(&mut self) {
        let Some((admin_url, name)) = self.drop.take() else {
            return;
        };
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let Ok(admin) = Pool::connect(&admin_url).await else {
                    return;
                };
                let force = if admin.dialect().kind() == DialectKind::Postgres {
                    " WITH (FORCE)"
                } else {
                    ""
                };
                let sql = format!(
                    "DROP DATABASE IF EXISTS {}{force}",
                    admin.dialect().quote_ident(&name)
                );
                // A session left open by a failed test must not hang the run.
                let drop = raw_execute_pool(&sql, Vec::new(), &admin);
                if tokio::time::timeout(Duration::from_secs(30), drop)
                    .await
                    .is_err()
                {
                    // `close` would wait for the drop still in flight.
                    eprintln!("leaving database `{name}`: its drop waited 30 s on a lock");
                    return;
                }
                admin.close().await;
            });
        })
        .join();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum B {
    Pg,
    My,
    Lite,
}

/// A fresh database on `b`, or `None` when its URL is unset.
async fn fresh(b: B) -> Option<Db> {
    let dir = tempfile::tempdir().unwrap();
    let server = |var: &str, backend: &str| matrix::live_url(var, backend);
    let admin = match b {
        B::Pg => server("DATABASE_URL", "postgres")?,
        B::My => server("MYSQL_TEST_URL", "mysql")?,
        B::Lite => {
            let url = format!("sqlite:{}?mode=rwc", dir.path().join("v2.db").display());
            // A loaded CI runner can miss the default acquire timeout on the first open.
            let pool = Pool::connect_with_timeout(&url, Duration::from_secs(60))
                .await
                .unwrap();
            return Some(Db {
                pool,
                url,
                drop: None,
                _dir: dir,
            });
        }
    };
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "rustango_v2run_{}_{}",
        process::id(),
        SEQ.fetch_add(1, atomic::Ordering::Relaxed)
    );
    let a = Pool::connect(&admin).await.expect("admin");
    raw_execute_pool(
        &format!("CREATE DATABASE {}", a.dialect().quote_ident(&name)),
        Vec::new(),
        &a,
    )
    .await
    .unwrap();
    a.close().await;
    let (base, _) = admin.rsplit_once('/').unwrap();
    let url = format!("{base}/{name}");
    let pool = Pool::connect(&url).await.unwrap();
    Some(Db {
        pool,
        url,
        drop: Some((admin, name)),
        _dir: dir,
    })
}

fn lock_secs(n: u64) -> TableLockTimeout {
    TableLockTimeout::from_secs(n).unwrap()
}

fn put(dir: &Path, name: &str, v: &Value) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_string_pretty(v).unwrap(),
    )
    .unwrap();
}

fn v2(id: &str, parents: &[&str], ops: Value) -> Value {
    json!({"engine": 2, "format": 1, "id": id, "app": "project", "parents": parents,
           "target": "tenant", "operations": ops})
}

fn author() -> Value {
    json!({"op": "create_table", "v": 1, "table": {"name": "rv_author", "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false},
        {"column": "name", "ty": "string", "max_length": 50, "nullable": true}]}})
}

fn add_bio() -> Value {
    json!([{"op": "add_column", "v": 1, "table": "rv_author",
            "column": {"column": "bio", "ty": "string", "max_length": 80, "nullable": true}},
           {"op": "add_index", "v": 1, "table": "rv_author", "name": "rv_author_name_idx",
            "columns": ["name"]}])
}

/// `migrations/` with 0001 (create) and 0002 (add a column and an index).
fn project() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    put(
        &dir,
        "0002_bio",
        &v2("0002_bio", &["0001_author"], add_bio()),
    );
    (root, dir)
}

async fn columns(pool: &Pool, t: &str) -> Vec<String> {
    catalog::read_table(pool, t)
        .await
        .unwrap()
        .map(|l| l.columns.into_iter().map(|c| c.name).collect())
        .unwrap_or_default()
}

async fn rows(pool: &Pool) -> Vec<(String, RowState)> {
    Ledger::default_names()
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.id.clone(), r.known_state().unwrap()))
        .collect()
}

fn code(r: Result<Report, RunError>) -> Code {
    match r {
        Ok(rep) => panic!("expected a refusal, got {rep:?}"),
        Err(e) => e
            .code()
            .unwrap_or_else(|| panic!("not a coded refusal: {e}")),
    }
}

fn opts() -> Options {
    Options::default()
}

async fn apply_rollback_reapply(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0001_author", "0002_bio"]);
    assert!(!rep.system.is_empty(), "the system chain ran first");
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
    // Nothing left: a second run applies nothing.
    assert!(migrate(pool, &dir, &opts())
        .await
        .unwrap()
        .applied
        .is_empty());
    let back = downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(back.rolled_back, ["0002_bio"]);
    assert_eq!(columns(pool, "rv_author").await, ["id", "name"]);
    assert_eq!(
        rows(pool).await,
        [("0001_author".to_owned(), RowState::Applied)]
    );
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_bio"]
    );
    downgrade(pool, &dir, 2, &opts()).await.unwrap();
    assert!(columns(pool, "rv_author").await.is_empty(), "table dropped");
    assert!(rows(pool).await.is_empty());
    let kinds = Ledger::default_names()
        .event_kinds(pool, ("project", "0002_bio"))
        .await
        .unwrap();
    assert_eq!(
        kinds,
        [
            "applied",
            "rollback_began",
            "rolled_back",
            "applied",
            "rollback_began",
            "rolled_back"
        ]
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
}

/// `(stem, text)` entries, as `embed_migrations!` emits them.
fn embedded(files: &[(&str, Value)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(id, v)| ((*id).to_owned(), v.to_string()))
        .collect()
}

fn entries(e: &[(String, String)]) -> Vec<(&str, &str)> {
    e.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect()
}

/// A `blog` app folder: one file making `rv_post`.
fn blog() -> Vec<(String, String)> {
    let post = json!({"op": "create_table", "v": 1, "table": {"name": "rv_post", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false}]}});
    let mut f = v2("0001_post", &[], json!([post]));
    f["app"] = json!("blog");
    embedded(&[("0001_post", f)])
}

/// An embedded run is the file run: the system chain first, then every
/// app folder; a second run applies nothing.
async fn embedded_runs_system_chain_and_apps(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let project = embedded(&[
        ("0001_author", v2("0001_author", &[], json!([author()]))),
        ("0002_bio", v2("0002_bio", &["0001_author"], add_bio())),
    ]);
    let blog = blog();
    let folders = [entries(&project), entries(&blog)];
    let folders: Vec<&[(&str, &str)]> = folders.iter().map(Vec::as_slice).collect();
    let rep = migrate::migrate_embedded_v2(pool, &folders)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let mut applied = rep.applied.clone();
    applied.sort();
    assert_eq!(applied, ["0001_author", "0001_post", "0002_bio"], "{b:?}");
    assert!(!rep.system.is_empty(), "{b:?}: the system chain ran first");
    let sys: Vec<String> = Ledger::system()
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| format!("{}:{}", r.app, r.id))
        .collect();
    let mut want = rep.system.clone();
    want.sort();
    let mut sys = sys;
    sys.sort();
    assert_eq!(sys, want, "{b:?}");
    // Every framework table the system chain recorded exists.
    for f in super::super::system::files().unwrap() {
        if !sys.contains(&format!("{}:{}", f.file.app, f.file.id)) {
            continue;
        }
        for e in &f.file.operations {
            if let Op::AdoptTable { table, .. } = &e.op {
                assert!(
                    !columns(pool, &table.name).await.is_empty(),
                    "{b:?}: `{}` missing",
                    table.name
                );
            }
        }
    }
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
    assert_eq!(columns(pool, "rv_post").await, ["id"]);
    let again = migrate::migrate_embedded_v2(pool, &folders).await.unwrap();
    assert!(again.system.is_empty() && again.applied.is_empty(), "{b:?}");
}

/// Refused before any write: a v1 entry, two apps in one folder, a
/// registry file.
async fn embedded_refusals_write_nothing(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let v1 = vec![(
        "0001_initial".to_owned(),
        r#"{"name": "0001_initial", "created_at": "", "snapshot": {"tables": []}, "forward": []}"#
            .to_owned(),
    )];
    let mut mixed = embedded(&[("0001_author", v2("0001_author", &[], json!([author()])))]);
    mixed.extend(blog());
    let mut reg = v2("0001_reg", &[], json!([]));
    reg["target"] = json!("registry");
    let reg = embedded(&[("0001_reg", reg)]);
    for (folder, want) in [
        (&v1, "MV2-E017"),
        (&mixed, "embed_migrations!"),
        (&reg, "runs under tenancy"),
    ] {
        let e = entries(folder);
        let err = migrate::migrate_embedded_v2(pool, &[e.as_slice()])
            .await
            .expect_err("refused")
            .to_string();
        assert!(err.contains(want), "{b:?}: {err}");
        untouched(pool, b).await;
    }
}

/// An applied file edited on disk is refused; a rollback runs what ran,
/// from the stored body, even with the file gone.
async fn edited_file_and_stored_body(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let mut edited = v2("0002_bio", &["0001_author"], add_bio());
    edited["operations"][0]["column"]["max_length"] = json!(99);
    put(&dir, "0002_bio", &edited);
    assert_eq!(code(migrate(pool, &dir, &opts()).await), Code::Edited);
    fs::remove_file(dir.join("0002_bio.json")).unwrap();
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(columns(pool, "rv_author").await, ["id", "name"]);
}

/// A file with an autocommit unit, on every backend: a raw index with its
/// declared state as the probe.
fn raw_index() -> Value {
    json!([{"op": "raw_sql", "v": 1, "id": "name_ix", "tx": "autocommit", "probe": "state",
            "up": {"any": "CREATE INDEX rv_raw_ix ON {{t:rv_author}} ({{c:name}})"},
            "down": {"any": "DROP INDEX rv_raw_ix", "mysql": "DROP INDEX rv_raw_ix ON rv_author"},
            "state": [{"op": "add_index", "v": 1, "table": "rv_author", "name": "rv_raw_ix",
                       "columns": ["name"]}]}])
}

/// Killed mid-run: the next run resumes from the ledger, never re-running
/// a committed unit.
async fn crash_and_resume(b: B) {
    for crash in [
        Crash::BeforeUnit(1),
        Crash::AfterStatement(1),
        Crash::AfterStart(1),
    ] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        put(
            &dir,
            "0001_author",
            &v2("0001_author", &[], json!([author()])),
        );
        put(
            &dir,
            "0002_ix",
            &v2("0002_ix", &["0001_author"], raw_index()),
        );
        let crashing = Options {
            crash: Some(crash),
            ..Options::default()
        };
        migrate(pool, &dir, &crashing).await.expect_err("crashed");
        let left = rows(pool).await;
        assert_eq!(
            left.last().unwrap().1,
            RowState::Failed,
            "{crash:?}: {left:?}"
        );
        // Fencing: a run that does not own the row cannot move it.
        let other = Ledger::default_names()
            .start_unit(pool, ("project", "0002_ix"), "not-the-owner", 0, None)
            .await;
        assert!(
            other.unwrap_err().to_string().contains("lock lost"),
            "{crash:?}"
        );
        let rep = migrate(pool, &dir, &opts())
            .await
            .unwrap_or_else(|e| panic!("{crash:?}: {e}"));
        assert_eq!(rep.applied, ["0002_ix"], "{crash:?}");
        let ix = catalog::read_table(pool, "rv_author")
            .await
            .unwrap()
            .unwrap();
        assert!(
            ix.indexes.iter().any(|i| i.name == "rv_raw_ix"),
            "{crash:?}"
        );
        let kinds = Ledger::default_names()
            .event_kinds(pool, ("project", "0002_ix"))
            .await
            .unwrap();
        assert_eq!(kinds, ["resumed", "applied"], "{crash:?}");
    }
}

/// v2 and v2, and v2 and v1, take the same lock: one waits for the other.
async fn runs_exclude_each_other(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = db.pool.clone();
    let (_root, dir) = project();
    let held = oneshot::channel::<()>();
    let (tx, rx) = held;
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let holder_pool = pool.clone();
    let holder = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(&holder_pool, &LockScope::Session, || async move {
            let _ = tx.send(());
            let _ = go_rx.await;
            Ok(())
        })
        .await
    });
    rx.await.unwrap();
    let short = Duration::from_millis(300);
    let v2_run = migrate::with_lock_timeout(short, migrate(&pool, &dir, &opts())).await;
    assert!(
        matches!(v2_run, Err(RunError::Db(MigrateError::LockTimeout(_)))),
        "{v2_run:?}"
    );
    let v1_dir = tempfile::tempdir().unwrap();
    let v1_run = migrate::with_lock_timeout(short, migrate::migrate(&pool, v1_dir.path())).await;
    assert!(
        matches!(v1_run, Err(MigrateError::LockTimeout(_))),
        "{v1_run:?}"
    );
    go_tx.send(()).unwrap();
    holder.await.unwrap().unwrap();
    // And a v1 holder keeps v2 out.
    let (tx, rx) = oneshot::channel::<()>();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let holder_pool = pool.clone();
    let holder = tokio::spawn(async move {
        runner::with_migrate_lock_held(&holder_pool, |_| async move {
            let _ = tx.send(());
            let _ = go_rx.await;
            Ok(())
        })
        .await
    });
    rx.await.unwrap();
    let v2_run = migrate::with_lock_timeout(short, migrate(&pool, &dir, &opts())).await;
    assert!(
        matches!(v2_run, Err(RunError::Db(MigrateError::LockTimeout(_)))),
        "{v2_run:?}"
    );
    go_tx.send(()).unwrap();
    holder.await.unwrap().unwrap();
    migrate(&pool, &dir, &opts()).await.unwrap();
}

// ---- adopt ----

fn v1_field(name: &str, ty: &str, extra: Value) -> Value {
    let mut f =
        json!({"name": name, "column": name, "ty": ty, "nullable": true, "primary_key": false});
    if let Value::Object(m) = extra {
        for (k, v) in m {
            f[k] = v;
        }
    }
    f
}

/// A v1 chain: 0001 creates `ad_author` (unique email, a default) and
/// `ad_book` (FK to it, an index); 0002 adds a column.
fn v1_project(dir: &Path) {
    let author = json!({"name": "ad_author", "model": "AdAuthor", "fields": [
        v1_field("id", "i64", json!({"primary_key": true, "auto": true, "nullable": false})),
        v1_field("name", "string", json!({"max_length": 50, "nullable": false, "default": "'x'"})),
        v1_field("email", "string", json!({"max_length": 100, "unique": true})),
        v1_field("rank", "i32", json!({"min": 0, "max": 9}))]});
    let book = json!({"name": "ad_book", "model": "AdBook", "fields": [
        v1_field("id", "i64", json!({"primary_key": true, "auto": true, "nullable": false})),
        v1_field("author_id", "i64", json!({"nullable": false,
            "fk": {"kind": "fk", "to": "ad_author", "on": "id", "on_delete": "CASCADE"}})),
        v1_field("title", "string", json!({"max_length": 200}))]});
    let index = json!({"name": "ad_book_title_idx", "table": "ad_book", "columns": ["title"],
        "unique": false, "method": "btree"});
    put(
        dir,
        "0001_initial",
        &json!({"name": "0001_initial", "created_at": "",
        "snapshot": {"tables": [author.clone(), book.clone()], "indexes": [index.clone()]},
        "forward": [{"schema": {"CreateTable": "ad_author"}}, {"schema": {"CreateTable": "ad_book"}},
                    {"schema": {"CreateIndex": {"name": "ad_book_title_idx", "table": "ad_book",
                        "columns": ["title"], "unique": false}}}]}),
    );
    let mut book2 = book;
    book2["fields"]
        .as_array_mut()
        .unwrap()
        .push(v1_field("pages", "i32", json!({})));
    put(
        dir,
        "0002_pages",
        &json!({"name": "0002_pages", "created_at": "", "prev": "0001_initial",
        "snapshot": {"tables": [author, book2], "indexes": [index]},
        "forward": [{"schema": {"AddColumn": {"table": "ad_book", "column": "pages"}}}]}),
    );
}

/// v1 database → adopt → the first v2 run records the checkpoint with no
/// DDL; a v2 file applies and rolls back; rollback stops at the switch.
async fn adopt_and_switch(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_project(&dir);
    migrate::migrate(pool, &dir).await.unwrap();
    let report = adopt::adopt(&dir, backend_of(pool)).unwrap();
    assert_eq!(report.written, [dir.join("0003_adopt.json")]);
    assert_eq!(report.removed.len(), 2);
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0003_adopt"]);
    let kinds = Ledger::default_names()
        .event_kinds(pool, ("project", "0003_adopt"))
        .await
        .unwrap();
    // MySQL named v1's inline CHECK `<t>_chk_1`: the switch renames it.
    let renamed: &[&str] = if b == B::My { &["renamed"] } else { &[] };
    assert_eq!(kinds, [renamed, &["adopted", "applied"]].concat());
    put(
        &dir,
        "0004_isbn",
        &v2(
            "0004_isbn",
            &["0003_adopt"],
            json!([{"op": "add_column", "v": 1,
        "table": "ad_book", "column": {"column": "isbn", "ty": "string", "max_length": 20, "nullable": true}}]),
        ),
    );
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0004_isbn"]
    );
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(code(downgrade(pool, &dir, 1, &opts()).await), Code::Floor);
    assert!(!columns(pool, "ad_book").await.contains(&"isbn".to_owned()));
}

/// A v1 migration or rollback recorded as stopped part way leaves the
/// database between v1 states: the switch is refused until it is settled.
async fn adopt_refuses_a_stopped_v1_run(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_project(&dir);
    migrate::migrate(pool, &dir).await.unwrap();
    let marker = crate::migrate::runner::Unfinished::table(migrate::LEDGER_TABLE);
    for sql in [
        format!(
            "CREATE TABLE {marker} (name VARCHAR(255) PRIMARY KEY, applied BIGINT NOT NULL, \
             total BIGINT NOT NULL)"
        ),
        format!("INSERT INTO {marker} (name, applied, total) VALUES ('0002_pages', 0, 1)"),
    ] {
        raw_execute_pool(&sql, Vec::new(), pool).await.unwrap();
    }
    adopt::adopt(&dir, backend_of(pool)).unwrap();
    let err = migrate(pool, &dir, &opts()).await.expect_err("refused");
    assert_eq!(err.code(), Some(Code::Behind), "{b:?}: {err}");
    assert!(
        err.to_string().contains("`0002_pages` stopped"),
        "{b:?}: {err}"
    );
    untouched(pool, b).await;
    raw_execute_pool(&format!("DELETE FROM {marker}"), Vec::new(), pool)
        .await
        .unwrap();
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
}

/// A database behind the v1 head, a fresh one, tables with no ledger, and drift.
async fn adopt_switch_cases(b: B) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_project(&dir);
    let v1_copy = tempfile::tempdir().unwrap();
    v1_project(&v1_copy.path().join("migrations"));
    // Behind: v1 applied only 0001.
    let Some(behind) = fresh(b).await else { return };
    migrate::migrate_to(
        &behind.pool,
        &v1_copy.path().join("migrations"),
        "0001_initial",
    )
    .await
    .unwrap();
    // Drift: the v1 head plus a column nobody declared.
    let drifted = fresh(b).await.unwrap();
    migrate::migrate(&drifted.pool, &v1_copy.path().join("migrations"))
        .await
        .unwrap();
    raw_execute_pool(
        "ALTER TABLE ad_book ADD COLUMN stray INTEGER",
        Vec::new(),
        &drifted.pool,
    )
    .await
    .unwrap();
    adopt::adopt(&dir, backend_of(&behind.pool)).unwrap();
    assert_eq!(
        code(migrate(&behind.pool, &dir, &opts()).await),
        Code::Behind
    );
    // Refused before any write, so engine v1 can still take it to the head.
    untouched(&behind.pool, b).await;
    migrate::migrate(&behind.pool, &v1_copy.path().join("migrations"))
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    migrate(&behind.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(
        code(migrate(&drifted.pool, &dir, &opts()).await),
        Code::Drift
    );
    untouched(&drifted.pool, b).await;
    migrate::migrate(&drifted.pool, &v1_copy.path().join("migrations"))
        .await
        .unwrap_or_else(|e| panic!("{b:?}: v1 after a drift refusal: {e}"));
    let accepted = Options {
        accept_drift: Some("hand-added".into()),
        ..Options::default()
    };
    migrate(&drifted.pool, &dir, &accepted).await.unwrap();
    let kinds = Ledger::default_names()
        .event_kinds(&drifted.pool, ("project", "0003_adopt"))
        .await
        .unwrap();
    let renamed: &[&str] = if b == B::My { &["renamed"] } else { &[] };
    assert_eq!(
        kinds,
        [&["drift_accepted"][..], renamed, &["adopted", "applied"]].concat()
    );
    // Fresh: the checkpoint creates its tables; rollback still stops there.
    let fresh_db = fresh(b).await.unwrap();
    migrate(&fresh_db.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(
        columns(&fresh_db.pool, "ad_book").await,
        ["id", "author_id", "title", "pages"]
    );
    assert_eq!(
        code(downgrade(&fresh_db.pool, &dir, 1, &opts()).await),
        Code::Floor
    );
    // Unowned: the table exists, no v1 ledger.
    let unowned = fresh(b).await.unwrap();
    raw_execute_pool(
        "CREATE TABLE ad_author (id INTEGER)",
        Vec::new(),
        &unowned.pool,
    )
    .await
    .unwrap();
    assert_eq!(
        code(migrate(&unowned.pool, &dir, &opts()).await),
        Code::Unowned
    );
    untouched(&unowned.pool, b).await;
}

/// A refused switch wrote nothing: no v2 ledger, no system ledger.
async fn untouched(pool: &Pool, b: B) {
    for t in [Ledger::system().table, Ledger::default_names().table] {
        assert!(
            !migrate::try_table_exists_here(pool, &t).await.unwrap(),
            "{b:?}: the refused switch left `{t}`"
        );
    }
}

/// Adopt of per-app v1 folders where `blog` has an FK into `people`: the
/// blog checkpoint depends on the people one, so a fresh database installs
/// both (`blog` sorts first by name).
async fn an_adopt_with_a_cross_app_fk_installs_fresh(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let id = || {
        v1_field(
            "id",
            "i64",
            json!({"primary_key": true, "auto": true, "nullable": false}),
        )
    };
    let profile = json!({"name": "pe_profile", "model": "PeProfile", "fields": [id()]});
    let post = json!({"name": "bl_post", "model": "BlPost", "fields": [id(),
        v1_field("profile_id", "i64", json!({"nullable": false,
            "fk": {"kind": "fk", "to": "pe_profile", "on": "id", "on_delete": "CASCADE"}}))]});
    for (app, table) in [("people", profile), ("blog", post)] {
        let name = table["name"].as_str().unwrap().to_owned();
        put(
            &root.path().join(app).join("migrations"),
            "0001_initial",
            &json!({"name": "0001_initial", "created_at": "",
                "snapshot": {"tables": [table]},
                "forward": [{"schema": {"CreateTable": name}}]}),
        );
    }
    adopt::adopt(&dir, backend_of(pool)).unwrap();
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(columns(pool, "bl_post").await, ["id", "profile_id"]);
    assert_eq!(columns(pool, "pe_profile").await, ["id"]);
}

/// A single-database run refuses registry files: they run under tenancy.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn registry_files_are_refused() {
    let db = fresh(B::Lite).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let mut f = v2("0001_org", &[], json!([]));
    f["target"] = json!("registry");
    put(&dir, "0001_org", &f);
    let e = migrate(&db.pool, &dir, &opts()).await.expect_err("refused");
    assert_eq!(e.code(), Some(Code::State), "{e}");
    assert!(
        e.to_string()
            .contains("`manage dbmigrate apply` from the tenancy CLI"),
        "{e}"
    );
}

/// SQLite refuses a file that places a table as the run loads it, before
/// the system chain or the ledger write anything.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_refuses_a_placed_file_before_any_write() {
    let db = fresh(B::Lite).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let mut placed = author();
    placed["v"] = json!(2);
    placed["table"]["schema"] = json!("data_warehouse");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([placed])),
    );
    let e = migrate(&db.pool, &dir, &opts()).await.expect_err("refused");
    assert_eq!(e.code(), Some(Code::Placement), "{e}");
    let tables = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'";
    assert_eq!(count(&db.pool, tables).await, 0, "nothing was written");
}

/// The catalog's view of `t`, with what engine v1 and a fresh install may
/// spell differently left out: SQLite constraint names (v1 leaves them
/// unnamed) and whether a unique index backs a constraint.
async fn shape(pool: &Pool, t: &str) -> super::super::catalog::LiveTable {
    let mut live = catalog::read_table(pool, t).await.unwrap().unwrap();
    let lite = pool.dialect().kind() == DialectKind::Sqlite;
    for i in &mut live.indexes {
        if lite && i.unique && !i.primary {
            i.name = format!("unique({})", i.columns.join(","));
        }
    }
    live.indexes.sort_by(|a, b| a.name.cmp(&b.name));
    if lite {
        live.checks.iter_mut().for_each(|c| c.name = None);
        live.fks.iter_mut().for_each(|f| f.name = None);
    }
    live.checks.sort_by(|a, b| a.expr.cmp(&b.expr));
    live.fks.sort_by(|a, b| a.columns.cmp(&b.columns));
    live
}

/// The switch renames objects v1 left under another name (a MySQL
/// `_chk_<n>`) to the checkpoint's, listed by a dry run; afterwards an
/// adopted database and a fresh install of the checkpoint have one catalog.
async fn switch_renames_and_fresh_matches(b: B) {
    let Some(adopted) = fresh(b).await else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_project(&dir);
    migrate::migrate(&adopted.pool, &dir).await.unwrap();
    adopt::adopt(&dir, backend_of(&adopted.pool)).unwrap();
    let dry = Options {
        dry_run: true,
        ..Options::default()
    };
    let plan = migrate(&adopted.pool, &dir, &dry).await.unwrap().planned;
    let renamed = plan.iter().any(|l| l.contains("ad_author_rank_check"));
    assert_eq!(renamed, b == B::My, "{b:?}: {plan:?}");
    assert!(
        rows(&adopted.pool).await.is_empty(),
        "a dry run writes nothing"
    );
    migrate(&adopted.pool, &dir, &opts()).await.unwrap();
    let kinds = Ledger::default_names()
        .event_kinds(&adopted.pool, ("project", "0003_adopt"))
        .await
        .unwrap();
    assert_eq!(
        kinds.contains(&"renamed".to_owned()),
        b == B::My,
        "{kinds:?}"
    );
    let installed = fresh(b).await.unwrap();
    migrate(&installed.pool, &dir, &opts()).await.unwrap();
    for t in ["ad_author", "ad_book"] {
        assert_eq!(
            shape(&adopted.pool, t).await,
            shape(&installed.pool, t).await,
            "{b:?}: {t}"
        );
    }
}

/// A v1 tenancy folder: a registry chain and a tenant chain.
pub(crate) fn v1_tenancy_project(dir: &Path, tenant_fk: bool) {
    let plan = json!({"name": "ad_plan", "model": "AdPlan", "fields": [
        v1_field("id", "i64", json!({"primary_key": true, "auto": true, "nullable": false}))]});
    put(
        dir,
        "0001_plan",
        &json!({"name": "0001_plan", "created_at": "", "scope": "registry",
        "snapshot": {"tables": [plan]},
        "forward": [{"schema": {"CreateTable": "ad_plan"}}]}),
    );
    let mut fields = vec![
        v1_field(
            "id",
            "i64",
            json!({"primary_key": true, "auto": true, "nullable": false}),
        ),
        v1_field("title", "string", json!({"max_length": 50})),
    ];
    if tenant_fk {
        fields.push(v1_field(
            "plan_id",
            "i64",
            json!({"nullable": false,
            "fk": {"kind": "fk", "to": "ad_plan", "on": "id", "on_delete": "CASCADE"}}),
        ));
    }
    let invoice = json!({"name": "ad_invoice", "model": "AdInvoice", "fields": fields});
    put(
        dir,
        "0002_invoice",
        &json!({"name": "0002_invoice", "created_at": "",
        "snapshot": {"tables": [invoice.clone()]},
        "forward": [{"schema": {"CreateTable": "ad_invoice"}}]}),
    );
    let mut invoice2 = invoice;
    invoice2["fields"]
        .as_array_mut()
        .unwrap()
        .push(v1_field("total", "i32", json!({})));
    put(
        dir,
        "0003_total",
        &json!({"name": "0003_total", "created_at": "", "prev": "0002_invoice",
        "snapshot": {"tables": [invoice2]},
        "forward": [{"schema": {"AddColumn": {"table": "ad_invoice", "column": "total"}}}]}),
    );
}

/// A tenancy folder adopts per target: a registry checkpoint and a tenant
/// one, each based on its own chain's last v1 migration (9.2).
#[test]
fn a_tenancy_folder_adopts_per_target() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_tenancy_project(&dir, false);
    let report = adopt::adopt(&dir, Backend::Postgres).unwrap();
    assert_eq!(
        report.written,
        [
            dir.join("0004_adopt_registry.json"),
            dir.join("0004_adopt_tenant.json")
        ]
    );
    assert_eq!(report.removed.len(), 3);
    let read = |n: &str| -> Value {
        serde_json::from_str(&fs::read_to_string(dir.join(n)).unwrap()).unwrap()
    };
    let reg = read("0004_adopt_registry.json");
    assert_eq!(
        (reg["target"].as_str(), reg["base"]["legacy"].as_str()),
        (Some("registry"), Some("0001_plan"))
    );
    assert!(reg["state"]["tables"].get("ad_plan").is_some(), "{reg}");
    let ten = read("0004_adopt_tenant.json");
    assert_eq!(
        (ten["target"].as_str(), ten["base"]["legacy"].as_str()),
        (Some("tenant"), Some("0003_total"))
    );
    assert!(ten["state"]["tables"].get("ad_plan").is_none(), "{ten}");
    let project = load::load_project(&dir).unwrap();
    load::replay(&project).unwrap();
}

/// Decision 4: a tenant→registry FK is listed and nothing is written.
#[test]
fn adopt_refuses_a_tenant_fk_to_the_registry() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_tenancy_project(&dir, true);
    let e = adopt::adopt(&dir, Backend::Postgres).unwrap_err();
    assert_eq!(e.code, Code::CrossTarget, "{e}");
    assert!(e.msg.contains("ad_invoice.plan_id -> ad_plan"), "{e}");
    assert!(dir.join("0001_plan.json").exists());
    assert!(!dir.join("0004_adopt_tenant.json").exists());
}

/// A live test that waits on a lock past this fails instead of hanging.
const HANG: Duration = Duration::from_secs(120);

async fn bounded(test: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(HANG, test)
        .await
        .unwrap_or_else(|_| panic!("hung for {HANG:?}: waiting on a lock or a lost connection"));
}

macro_rules! per_backend {
    ($($name:ident),* $(,)?) => {
        mod per_backend {
            $(
                pub(super) mod $name {
                    #[cfg(feature = "postgres")]
                    #[tokio::test]
                    async fn postgres() { super::super::bounded(super::super::$name(super::super::B::Pg)).await }
                    #[cfg(feature = "mysql")]
                    #[tokio::test]
                    async fn mysql() { super::super::bounded(super::super::$name(super::super::B::My)).await }
                    #[cfg(feature = "sqlite")]
                    #[tokio::test]
                    async fn sqlite() { super::super::bounded(super::super::$name(super::super::B::Lite)).await }
                }
            )*
        }
    };
}

/// Boot migrate (6.11): three replicas start together, one migrates and
/// the others wait, then find nothing pending.
async fn three_replicas_one_migrates(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = project();
    let mut pools = Vec::new();
    for _ in 0..3 {
        pools.push(Pool::connect(&db.url).await.unwrap());
    }
    let o = opts();
    let (r1, r2, r3) = tokio::join!(
        migrate(&pools[0], &dir, &o),
        migrate(&pools[1], &dir, &o),
        migrate(&pools[2], &dir, &o),
    );
    let mut applied: Vec<Vec<String>> = [r1, r2, r3]
        .into_iter()
        .map(|r| r.expect("every replica serves").applied)
        .collect();
    applied.sort();
    assert_eq!(
        applied,
        [
            vec![],
            vec![],
            vec!["0001_author".to_owned(), "0002_bio".to_owned()]
        ]
    );
    for p in pools {
        p.close().await;
    }
}

/// A shutdown signal mid-run stops after the unit in flight; the next
/// start resumes and finishes.
async fn stop_mid_run_then_resume(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let stopping = Options {
        stop: Some(Arc::new(AtomicBool::new(true))),
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &stopping).await.unwrap();
    assert!(
        rep.stopped.as_deref().unwrap().contains("shutdown signal"),
        "{rep:?}"
    );
    assert_eq!(columns(pool, "rv_author").await, ["id", "name"]);
    // A planned stop: failed with class `stopped`, and the event says why.
    let row = Ledger::default_names()
        .rows(pool)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        (row.known_state().unwrap(), row.error_class.as_deref()),
        (RowState::Failed, Some("stopped"))
    );
    let kinds = Ledger::default_names()
        .event_kinds(pool, ("project", "0002_bio"))
        .await
        .unwrap();
    assert!(kinds.iter().any(|k| k == "stopped"), "{kinds:?}");
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0002_bio"]);
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
}

/// `dbmigrate apply` on one database after a shutdown signal: the unit in
/// flight ends, the ledger says `stopped`, the command fails; a rerun
/// finishes (6.11).
async fn cli_apply_stops_on_a_shutdown(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let signalled = Arc::new(AtomicBool::new(true));
    let mut out = Vec::new();
    let e = cli::apply(pool, &dir, &[], &mut out, signalled)
        .await
        .expect_err("a stopped apply fails");
    assert!(e.to_string().contains(STOPPED), "{e}");
    assert_eq!(columns(pool, "rv_author").await, ["id", "name"]);
    let row = Ledger::default_names()
        .rows(pool)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        (row.known_state().unwrap(), row.error_class.as_deref()),
        (RowState::Failed, Some("stopped"))
    );
    let calm = Arc::new(AtomicBool::new(false));
    cli::apply(pool, &dir, &[], &mut out, calm).await.unwrap();
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
}

/// `apply <id>` naming a stopped file resumes it: its ledger row is not
/// an applied one to roll back to.
async fn a_targeted_apply_resumes_a_stopped_file(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let signalled = Arc::new(AtomicBool::new(true));
    let mut out = Vec::new();
    cli::apply(pool, &dir, &[], &mut out, signalled)
        .await
        .expect_err("a stopped apply fails");
    assert_eq!(rows(pool).await.last().unwrap().1, RowState::Failed);
    let calm = Arc::new(AtomicBool::new(false));
    let target = ["project:0002_bio".to_owned()];
    let mut out = Vec::new();
    cli::apply(pool, &dir, &target, &mut out, calm)
        .await
        .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("Applied 0002_bio"), "{out}");
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
    assert_eq!(rows(pool).await.last().unwrap().1, RowState::Applied);
}

/// `--plan` and an online `check` estimate a batched move's rows over a
/// table an earlier pending file makes: unknown, never a missing-table error.
async fn previews_a_batch_before_its_table_exists(b: B) {
    let Some(db) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    fs::create_dir(&dir).unwrap();
    for (name, body) in [
        (
            "0001_initial.json",
            include_str!("../../../tests/fixtures/migration_v2_lab/migrations/0001_initial.json"),
        ),
        (
            "0002_expand.json",
            include_str!("../../../tests/fixtures/migration_v2_lab/migrations/0002_expand.json"),
        ),
        (
            "0003_backfill.json",
            include_str!("../../../tests/fixtures/migration_v2_lab/migrations/0003_backfill.json"),
        ),
        (
            "0004_contract.json",
            include_str!("../../../tests/fixtures/migration_v2_lab/migrations/0004_contract.json"),
        ),
    ] {
        // A fresh install leaves an `on_fresh: "skip"` move out: plan it.
        let body = body.replace("\"on_fresh\": \"skip\"", "\"on_fresh\": \"run\"");
        fs::write(dir.join(name), body).unwrap();
    }
    let dry = Options {
        dry_run: true,
        ..opts()
    };
    let plan = migrate(&db.pool, &dir, &dry).await.unwrap().planned;
    assert!(
        plan.iter()
            .any(|l| l.contains("batched move over `qa_items`") && l.contains("~unknown rows")),
        "{plan:?}"
    );
    check::check(&dir, &[backend_of(&db.pool)], None, Some(&db.pool))
        .await
        .unwrap();
    assert!(columns(&db.pool, "qa_items").await.is_empty());
    untouched(&db.pool, b).await;
}

/// A boot waiter waits on a live holder past the flat lock timeout boot
/// sets for engine v1: only a stale heartbeat ends its wait (6.11).
async fn a_boot_waiter_outlasts_the_flat_lock_timeout(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = project();
    let (held_tx, held) = oneshot::channel::<()>();
    let hpool = Pool::connect(&db.url).await.unwrap();
    let holder = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(&hpool, &LockScope::Session, || async move {
            held_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(2500)).await;
            Ok(())
        })
        .await
        .unwrap();
        hpool.close().await;
    });
    held.await.unwrap();
    let booting = Options {
        stale_after: Some(Duration::from_secs(60)),
        ..Options::default()
    };
    let rep = migrate::with_lock_timeout(Duration::from_secs(1), migrate(&db.pool, &dir, &booting))
        .await
        .expect("waits on a live holder");
    assert_eq!(rep.applied.len(), 2, "{rep:?}");
    holder.await.unwrap();
}

/// Every 2.6 default passes `check` online on its own backend.
async fn defaults_pass_check_online(b: B) {
    let Some(db) = fresh(b).await else { return };
    let backend = backend_of(&db.pool);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let rows = tests::defaults_table(backend);
    tests::project_with(&dir, &rows);
    let found = check::check(&dir, &[backend], None, Some(&db.pool))
        .await
        .unwrap();
    assert!(found.is_empty(), "{b:?}: {found:#?}");
    // A default the server refuses is an error naming it.
    let bad = tmp.path().join("bad");
    tests::project_with(&bad, &[("i32", None, "(no_such_fn())".into())]);
    let found = check::check(&bad, &[backend], None, Some(&db.pool))
        .await
        .unwrap();
    assert!(
        found
            .iter()
            .any(|f| f.msg.contains(&format!("on {}", backend.as_str()))
                && f.severity == Severity::Error),
        "{found:#?}"
    );
}

/// Framework tables belong to the system chain (design item 20): a project
/// file that creates or alters one is refused at load, before any SQL; one
/// that declares it with `extern_table` and points an FK at it loads.
async fn project_owns_a_framework_table(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let id = || json!({"column": "id", "ty": "i64", "primary_key": true, "nullable": false});
    let bad = [
        json!({"op": "create_table", "v": 1,
            "table": {"name": "rustango_mine", "scope": "tenant", "fields": [id()]}}),
        json!({"op": "add_column", "v": 1, "table": "rustango_mine",
            "column": {"column": "x", "ty": "i32", "nullable": true}}),
    ];
    for op in bad {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        put(&dir, "0001_fw", &v2("0001_fw", &[], json!([op])));
        assert_eq!(
            code(migrate(pool, &dir, &opts()).await),
            Code::FrameworkTable
        );
    }
    assert!(rows(pool).await.is_empty(), "nothing ran");
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let ok = json!([{"op": "extern_table", "v": 1, "table": "rustango_mine", "owner": "system",
            "columns": [{"name": "id", "ty": "i64", "unique": true}]}]);
    put(&dir, "0001_fw", &v2("0001_fw", &[], ok));
    load::load_project(&dir).unwrap();
}

/// `adopt_table` (3.7): over an existing table of the same definition it
/// runs no DDL; over a different one it refuses; on a fresh database it
/// creates the table.
async fn adopt_table_verifies_or_creates(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let table = json!({"name": "at_t", "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"column": "code", "ty": "string", "max_length": 20, "nullable": true}]});
    let idx = json!([{"name": "at_t_code_idx", "columns": ["code"]}]);
    let root = tempfile::tempdir().unwrap();
    let made = root.path().join("made").join("migrations");
    put(
        &made,
        "0001_t",
        &v2(
            "0001_t",
            &[],
            json!([{"op": "create_table", "v": 1,
        "table": table, "indexes": idx}]),
        ),
    );
    migrate(
        pool,
        &made,
        &Options {
            ledger: Some("__made_migrations__".into()),
            ..opts()
        },
    )
    .await
    .unwrap();
    let adopt = root.path().join("adopt").join("migrations");
    put(
        &adopt,
        "0001_adopt",
        &v2(
            "0001_adopt",
            &[],
            json!([{"op": "adopt_table", "v": 1,
        "table": table, "indexes": idx}]),
        ),
    );
    // The same definition: recorded, no units.
    assert_eq!(
        migrate(pool, &adopt, &opts()).await.unwrap().applied,
        ["0001_adopt"]
    );
    let row = Ledger::default_names().rows(pool).await.unwrap().remove(0);
    assert!(row.units().unwrap().is_empty(), "{:?}", row.unit_plan);
    // Rolling it back forgets it: the table stays.
    downgrade(pool, &adopt, 1, &opts()).await.unwrap();
    assert_eq!(columns(pool, "at_t").await, ["id", "code"]);
    // A different definition: refused.
    raw_execute_pool(
        "ALTER TABLE at_t ADD COLUMN stray INTEGER",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(code(migrate(pool, &adopt, &opts()).await), Code::Drift);
    // A fresh database: created.
    let other = fresh(b).await.unwrap();
    migrate(&other.pool, &adopt, &opts()).await.unwrap();
    assert_eq!(columns(&other.pool, "at_t").await, ["id", "code"]);
}

/// Two apps, each with its own ledger, in one database.
async fn two_apps_two_ledgers(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let app = |base: &str, table: &str| {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        let create = json!({"op": "create_table", "v": 1, "table": {"name": table,
            "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
        put(
            &dir,
            "0001_initial",
            &v2("0001_initial", &[], json!([create])),
        );
        let o = Options {
            ledger: Some(base.to_owned()),
            ..Options::default()
        };
        (root, dir, o)
    };
    let (_ra, a, oa) = app("__alpha_migrations__", "la_one");
    let (_rb, bdir, ob) = app("__beta_migrations__", "lb_two");
    assert_eq!(
        migrate(pool, &a, &oa).await.unwrap().applied,
        ["0001_initial"]
    );
    assert_eq!(
        migrate(pool, &bdir, &ob).await.unwrap().applied,
        ["0001_initial"]
    );
    for (o, n) in [(&oa, 1), (&ob, 1)] {
        assert_eq!(Ledger::of(o).rows(pool).await.unwrap().len(), n);
    }
    // Rolling one back leaves the other.
    downgrade(pool, &a, 1, &oa).await.unwrap();
    assert!(columns(pool, "la_one").await.is_empty());
    assert_eq!(columns(pool, "lb_two").await, ["id"]);
    assert!(migrate(pool, &bdir, &ob).await.unwrap().applied.is_empty());
}

/// A models snapshot of `rn_t`: `id` plus `cols` as `(name, extra)`.
fn rn_models(cols: &[(&str, Value)]) -> crate::migrate::snapshot::SchemaSnapshot {
    let mut fields = vec![v1_field(
        "id",
        "i64",
        json!({"primary_key": true, "auto": true, "nullable": false}),
    )];
    for (name, extra) in cols {
        fields.push(v1_field(name, "i32", extra.clone()));
    }
    serde_json::from_value(json!({"tables": [{"name": "rn_t", "model": "RnT", "fields": fields}]}))
        .unwrap()
}

fn all_backends() -> super::super::make::MakeOptions {
    super::super::make::MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        ..super::super::make::MakeOptions::default()
    }
}

async fn insert(pool: &Pool, col: &str, v: i64) -> Result<(), ExecError> {
    let d = pool.dialect();
    let sql = format!("INSERT INTO rn_t ({}) VALUES ({v})", d.quote_ident(col));
    raw_execute_pool(&sql, Vec::new(), pool).await.map(|_| ())
}

/// min/max on `rank`, reserved on MySQL, in a three-backend project: the
/// range renders with each backend's quoting and holds on each.
async fn a_range_check_on_a_reserved_name(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let m = rn_models(&[("rank", json!({"min": 0, "max": 9}))]);
    super::super::make::make(&dir, &dir, &m, &all_backends())
        .unwrap()
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    insert(pool, "rank", 5).await.unwrap();
    insert(pool, "rank", 10).await.expect_err("out of range");
}

/// The owner of `rg_taggables`, a `generic_m2m` pivot to `rg_tag`.
const RG_POST: &ModelSchema = &{
    const FIELDS: &[FieldSchema] = &[{
        let mut f = FieldSchema::new("id", "id", crate::core::FieldType::I64);
        f.primary_key = true;
        f
    }];
    let mut s = ModelSchema::new("RgPost", "rg_post");
    s.fields = FIELDS;
    s
};

crate::core::inventory::submit! {
    crate::core::GenericM2MEntry::new(RG_POST, "rg_taggables", "taggable_id", "taggable_type")
        .related("tag_id", Some("rg_tag"))
        .auto_create(true)
}

/// `make` writes a `generic_m2m` pivot that applies, stores a link once,
/// and rolls back with its owner.
async fn a_generic_pivot_applies_and_rolls_back(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let id = || {
        v1_field(
            "id",
            "i64",
            json!({"primary_key": true, "auto": true, "nullable": false}),
        )
    };
    let m: crate::migrate::snapshot::SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "rg_post", "model": "RgPost", "fields": [id()]},
        {"name": "rg_tag", "model": "RgTag", "fields": [id()]},
    ]}))
    .unwrap();
    super::super::make::make(&dir, &dir, &m, &all_backends())
        .unwrap()
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(
        columns(pool, "rg_taggables").await,
        ["taggable_id", "taggable_type", "tag_id"]
    );
    raw_execute_pool("INSERT INTO rg_tag (id) VALUES (1)", Vec::new(), pool)
        .await
        .unwrap();
    let link = "INSERT INTO rg_taggables (taggable_id, taggable_type, tag_id) VALUES (7, 3, 1)";
    raw_execute_pool(link, Vec::new(), pool).await.unwrap();
    raw_execute_pool(link, Vec::new(), pool)
        .await
        .expect_err("a link is stored once");
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert!(
        columns(pool, "rg_taggables").await.is_empty(),
        "pivot dropped"
    );
}

/// `make --rename` keeps the rows; `--no-rename` writes drop and add.
async fn a_rename_keeps_the_data(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let make = super::super::make::make;
    make(
        &dir,
        &dir,
        &rn_models(&[("score", json!({}))]),
        &all_backends(),
    )
    .unwrap()
    .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    insert(pool, "score", 7).await.unwrap();
    let renamed = rn_models(&[("points", json!({}))]);
    let e = make(&dir, &dir, &renamed, &all_backends()).unwrap_err();
    assert_eq!(e.code, Code::Rename, "{e}");
    let o = super::super::make::MakeOptions {
        renames: vec![("rn_t".into(), "score".into(), "points".into())],
        ..all_backends()
    };
    make(&dir, &dir, &renamed, &o).unwrap().unwrap();
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_rename_column_rn_t"]
    );
    let got: Vec<(i64,)> = sql::raw_query_pool(
        "SELECT COUNT(*) FROM rn_t WHERE points = 7",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(got, [(1,)]);
}

/// `fc_shop` (id, unique `num`) and `fc_order.shop` pointing at `on`.
fn fk_column_models(on: &str) -> crate::migrate::snapshot::SchemaSnapshot {
    let id = || {
        v1_field(
            "id",
            "i64",
            json!({"primary_key": true, "auto": true, "nullable": false}),
        )
    };
    serde_json::from_value(json!({"tables": [
        {"name": "fc_shop", "model": "FcShop", "fields": [id(),
            v1_field("num", "i64", json!({"unique": true, "nullable": false}))]},
        {"name": "fc_order", "model": "FcOrder", "fields": [id(),
            v1_field("shop", "i64", json!({"fk": {"kind": "fk", "to": "fc_shop", "on": on}}))]},
    ]}))
    .unwrap()
}

/// A FK whose target column changes is dropped and added on the new column.
async fn an_fk_target_column_change_moves_the_fk(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let make = super::super::make::make;
    let o = super::super::make::MakeOptions {
        no_split: true,
        ..all_backends()
    };
    make(&dir, &dir, &fk_column_models("id"), &o)
        .unwrap()
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    let made = make(&dir, &dir, &fk_column_models("num"), &o)
        .unwrap()
        .expect("a target column change is a migration");
    assert_eq!(ops_of_file(&made.path), ["drop_fk", "add_fk"]);
    migrate(pool, &dir, &opts()).await.unwrap();
    let live = shape(pool, "fc_order").await;
    let refs: Vec<_> = live.fks.iter().map(|f| f.ref_columns.clone()).collect();
    assert_eq!(refs, [vec!["num".to_owned()]], "{live:?}");
    let run = |sql: &'static str| raw_execute_pool(sql, Vec::new(), pool);
    run("INSERT INTO fc_shop (id, num) VALUES (1, 70)")
        .await
        .unwrap();
    run("INSERT INTO fc_order (shop) VALUES (70)")
        .await
        .expect("a row naming the shop's num");
    run("INSERT INTO fc_order (shop) VALUES (1)")
        .await
        .expect_err("the old target column no longer satisfies the FK");
}

fn ops_of_file(path: &Path) -> Vec<String> {
    let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    v["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["op"].as_str().unwrap().to_owned())
        .collect()
}

/// `rd_user` with `name`; rows go in through `seed`.
fn rd_users() -> Value {
    json!({"op": "create_table", "v": 1, "table": {"name": "rd_user", "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"column": "name", "ty": "string", "max_length": 20, "nullable": true}]}})
}

async fn seed(pool: &Pool, n: i64) {
    for i in 1..=n {
        raw_execute_pool(
            &format!("INSERT INTO rd_user (id, name) VALUES ({i}, 'u{i}')"),
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
    }
}

async fn count(pool: &Pool, sql: &str) -> i64 {
    let r: Vec<(i64,)> = sql::raw_query_pool(sql, Vec::new(), pool).await.unwrap();
    r[0].0
}

/// Example A without batching (2.5): add nullable, backfill, make required.
fn example_a() -> Value {
    json!([
        {"op": "add_column", "v": 1, "table": "rd_user",
         "column": {"column": "locale", "ty": "string", "max_length": 8, "nullable": true}},
        {"op": "data_sql", "v": 1, "id": "backfill_locale_v1",
         "tables": {"read": ["rd_user"], "write": ["rd_user.locale"]},
         "up": {"any": "UPDATE {{t:rd_user}} SET {{c:locale}} = {{?}} WHERE {{c:locale}} IS NULL"},
         "binds": [{"ty": "string", "value": "en"}],
         "down": {"noop": "the column is dropped by the reverse of op 0"},
         "on_fresh": "skip"},
        {"op": "alter_column", "v": 1, "table": "rd_user", "column": "locale",
         "changes": {"nullable": {"from": true, "to": false}}}
    ])
}

fn rd_project() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_users",
        &v2("0001_users", &[], json!([rd_users()])),
    );
    (root, dir)
}

/// Upgrade with rows, downgrade (the noop passes), re-apply, and fresh.
async fn example_a_upgrade_downgrade_fresh(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = rd_project();
    migrate(pool, &dir, &opts()).await.unwrap();
    seed(pool, 3).await;
    put(
        &dir,
        "0002_locale",
        &v2("0002_locale", &["0001_users"], example_a()),
    );
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_locale"]
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM rd_user WHERE locale = 'en'").await,
        3
    );
    let t = catalog::read_table(pool, "rd_user").await.unwrap().unwrap();
    assert!(t.columns.iter().any(|c| c.name == "locale" && !c.nullable));
    assert_eq!(
        downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
        ["0002_locale"]
    );
    assert_eq!(columns(pool, "rd_user").await, ["id", "name"]);
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM rd_user WHERE locale = 'en'").await,
        3
    );
    // Fresh: the whole chain on an empty database.
    let Some(db2) = fresh(b).await else { return };
    assert_eq!(
        migrate(&db2.pool, &dir, &opts()).await.unwrap().applied,
        ["0001_users", "0002_locale"]
    );
    // SQLite runs Example A as 3 units: add, data, rebuild.
    if b == B::Lite {
        let p = load::load_project(&dir).unwrap();
        let units =
            super::super::render::render_project(&p, Backend::Sqlite, Place::Logical).unwrap();
        let kinds: Vec<UnitKind> = units[1].1.iter().map(|u| u.kind).collect();
        assert_eq!(kinds, [UnitKind::Tx, UnitKind::Data, UnitKind::Rebuild]);
    }
}

/// A failure after the data write rolls the unit and its ledger move back;
/// the next run resumes from the unit.
async fn a_failure_after_the_data_write_rolls_back(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = rd_project();
    migrate(pool, &dir, &opts()).await.unwrap();
    seed(pool, 2).await;
    put(
        &dir,
        "0002_locale",
        &v2("0002_locale", &["0001_users"], example_a()),
    );
    let crashing = Options {
        crash: Some(Crash::AfterData(1)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("crashed");
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM rd_user WHERE locale IS NULL").await,
        2
    );
    let row = Ledger::default_names()
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == "0002_locale")
        .unwrap();
    assert_eq!(
        (row.known_state().unwrap(), row.pos),
        (RowState::Failed, 0),
        "the add_column unit only"
    );
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_locale"]
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM rd_user WHERE locale = 'en'").await,
        2
    );
}

/// Data steps with nothing to run here are refused together, before the
/// lock, the system chain and the first statement.
async fn missing_steps_run_nothing(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let other = if b == B::Pg { "mysql" } else { "postgres" };
    let (_root, dir) = rd_project();
    let step = |id: &str| {
        json!({"op": "data_sql", "v": 1, "id": id,
            "tables": {"read": ["rd_user"], "write": ["rd_user.name"]},
            "up": {other: "UPDATE {{t:rd_user}} SET {{c:name}} = 'x'"},
            "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]})
    };
    put(
        &dir,
        "0002_a",
        &v2("0002_a", &["0001_users"], json!([step("a_v1")])),
    );
    put(
        &dir,
        "0003_b",
        &v2("0003_b", &["0002_a"], json!([step("b_v1")])),
    );
    let e = migrate(pool, &dir, &opts()).await.expect_err("refused");
    assert_eq!(e.code(), Some(Code::Unresolved), "{e}");
    let msg = e.to_string();
    assert!(msg.contains("`a_v1`") && msg.contains("`b_v1`"), "{msg}");
    assert!(
        columns(pool, "rd_user").await.is_empty(),
        "0001 did not run"
    );
    assert!(rows(pool).await.is_empty());
    assert!(
        !migrate::try_table_exists_here(pool, "__rustango_system_migrations__")
            .await
            .unwrap()
    );
    // The CLI says the same.
    let mut out = Vec::new();
    let e = crate::manage::migrate::run_with_writer(
        pool,
        &dir,
        ["dbmigrate".to_owned(), "apply".to_owned()],
        &mut out,
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("MV2-E029"), "{e}");
}

/// Any statement error rolls the unit back even when the step goes on; a
/// savepoint is the way to recover on purpose (5.4).
async fn a_swallowed_error_rolls_the_unit_back(b: B) {
    use super::super::step::UnitError;
    use futures_util::future::BoxFuture;
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    raw_execute_pool(
        "CREATE TABLE sw_t (id INTEGER PRIMARY KEY)",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    fn swallow<'t>(
        savepoint: bool,
    ) -> impl for<'a> FnOnce(&'a mut StepCtx<'t>) -> BoxFuture<'a, Result<(), StepError>> {
        move |ctx| {
            Box::pin(async move {
                ctx.execute("INSERT INTO sw_t (id) VALUES (1)", Vec::new())
                    .await?;
                if savepoint {
                    let _ = ctx
                        .savepoint(|c| {
                            Box::pin(async move {
                                c.execute("INSERT INTO no_such_t (id) VALUES (1)", Vec::new())
                                    .await
                                    .map(drop)
                            })
                        })
                        .await;
                } else {
                    let _ = ctx
                        .execute("INSERT INTO no_such_t (id) VALUES (1)", Vec::new())
                        .await;
                }
                Ok(())
            })
        }
    }
    // As the runner does: commit only an Ok step, roll back otherwise, and
    // end the transaction before any assertion can unwind past it.
    let mut conn = pool.acquire().await.unwrap();
    conn.close_on_drop();
    let tx = conn.begin().await.unwrap();
    let (tx, r) = run_step(tx, Scope::default(), swallow(false)).await;
    let poisoned = matches!(r, Err(UnitError::Poisoned { .. }));
    if r.is_ok() {
        tx.commit().await.unwrap();
    } else {
        tx.rollback().await.unwrap();
    }
    let tx = conn.begin().await.unwrap();
    let (tx, saved) = run_step(tx, Scope::default(), swallow(true)).await;
    if saved.is_ok() {
        tx.commit().await.unwrap();
    } else {
        tx.rollback().await.unwrap();
    }
    drop(conn);
    assert!(poisoned, "the swallowed error must poison the unit: {r:?}");
    assert!(saved.is_ok(), "{saved:?}");
    assert_eq!(count(pool, "SELECT COUNT(*) FROM sw_t").await, 1);
}

/// Inside a step the app's pools are out of reach (5.4).
async fn the_escape_guard_refuses_pools(b: B) {
    use futures_util::future::BoxFuture;
    let Some(db) = fresh(b).await else { return };
    let pool = db.pool.clone();
    fn escape<'t>(
        pool: Pool,
    ) -> impl for<'a> FnOnce(&'a mut StepCtx<'t>) -> BoxFuture<'a, Result<(), StepError>> {
        // No panic inside the step: the unit's transaction is still open.
        move |_ctx| {
            Box::pin(async move {
                let refused =
                    |r: Result<(), ExecError>| matches!(r, Err(ExecError::InMigrationStep));
                let checks = [
                    (
                        "raw_execute_pool",
                        refused(
                            raw_execute_pool("SELECT 1", Vec::new(), &pool)
                                .await
                                .map(drop),
                        ),
                    ),
                    (
                        "raw_query_pool",
                        refused(
                            sql::raw_query_pool::<(i64,)>("SELECT 1", Vec::new(), &pool)
                                .await
                                .map(drop),
                        ),
                    ),
                    (
                        "transaction_pool",
                        refused(sql::transaction_pool(&pool).await.map(drop)),
                    ),
                    ("acquire", refused(pool.acquire().await.map(drop))),
                    ("databases::get", databases::get("default").is_none()),
                    ("databases::default", databases::default().is_none()),
                ];
                match checks.iter().find(|(_, ok)| !ok) {
                    None => Ok(()),
                    Some((what, _)) => Err(ExecError::Driver(sqlx::Error::Protocol(format!(
                        "`{what}` reached a pool inside the step"
                    )))
                    .into()),
                }
            })
        }
    }
    let mut conn = db.pool.acquire().await.unwrap();
    conn.close_on_drop();
    let tx = conn.begin().await.unwrap();
    let (tx, r) = run_step(tx, Scope::default(), escape(pool.clone())).await;
    tx.rollback().await.unwrap();
    drop(conn);
    assert!(r.is_ok(), "{r:?}");
    // Outside a step the pool works.
    raw_execute_pool("SELECT 1", Vec::new(), &pool)
        .await
        .unwrap();
}

/// A data unit blocked by a held lock fails after the lock timeout, and
/// the next run resumes it.
async fn a_blocked_data_unit_times_out(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = rd_project();
    put(
        &dir,
        "0002_locale",
        &v2("0002_locale", &["0001_users"], json!([example_a()[0]])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    seed(pool, 1).await;
    let mut fill = example_a()[1].clone();
    fill["allow"] = json!([{"code": "MV2-E028", "reason": "test"}]);
    put(
        &dir,
        "0003_fill",
        &v2("0003_fill", &["0002_locale"], json!([fill])),
    );
    // Another session holds the row (SQLite: the database) for writing.
    let holder = Pool::connect(&db.url).await.unwrap();
    let mut hconn = holder.acquire().await.unwrap();
    let mut htx = hconn.begin().await.unwrap();
    sql::raw_execute_tx(
        "UPDATE rd_user SET name = 'held' WHERE id = 1",
        Vec::new(),
        &mut htx,
    )
    .await
    .unwrap();
    let started = Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        migrate::with_table_lock_timeout(lock_secs(1), migrate(pool, &dir, &opts())),
    )
    .await;
    let waited = started.elapsed();
    // Release the holder before any assertion can unwind past it.
    htx.rollback().await.unwrap();
    drop(hconn);
    holder.close().await;
    let r = r.unwrap_or_else(|_| panic!("the lock timeout did not end the wait in 30 s"));
    assert!(r.is_err(), "blocked");
    assert!(waited < Duration::from_secs(20), "{waited:?}");
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0003_fill"]
    );
}

/// `0001_author` applied, `0002_bio` failed after its first unit.
async fn crashed_bio(pool: &Pool, dir: &Path) {
    migrate(pool, dir, &opts()).await.unwrap_or_default();
    let crashing = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..Options::default()
    };
    // A data op between the column and the index: two units even where
    // schema ops share one (6.1 rule 6).
    let mut ops = add_bio();
    ops.as_array_mut().unwrap().insert(
        1,
        json!({"op": "data_sql", "v": 1, "id": "touch_v1", "tables": {"write": ["rv_author.bio"]},
            "up": {"any": "UPDATE {{t:rv_author}} SET {{c:bio}} = NULL WHERE 1 = 0"},
            "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]}),
    );
    put(dir, "0002_bio", &v2("0002_bio", &["0001_author"], ops));
    migrate(pool, dir, &crashing).await.expect_err("crashed");
}

fn author_only() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    (root, dir)
}

async fn ledger_snapshot(pool: &Pool) -> Vec<(String, RowState, i64, Vec<String>)> {
    let l = Ledger::default_names();
    let mut out = Vec::new();
    for r in l.rows(pool).await.unwrap() {
        let kinds = l.event_kinds(pool, (&r.app, &r.id)).await.unwrap();
        out.push((r.id.clone(), r.known_state().unwrap(), r.pos, kinds));
    }
    out
}

/// Dry runs never write: no resume of a crashed row, no ledger row and no
/// DDL for a fresh adopt (review fix 1).
async fn dry_runs_never_write(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    crashed_bio(pool, &dir).await;
    let before = ledger_snapshot(pool).await;
    assert_eq!(before.last().unwrap().1, RowState::Failed);
    let cols = columns(pool, "rv_author").await;
    let dry = Options {
        dry_run: true,
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &dry).await.unwrap();
    assert!(
        rep.planned.iter().any(|l| l.contains("rv_author_name_idx")),
        "{rep:?}"
    );
    assert_eq!(ledger_snapshot(pool).await, before);
    assert_eq!(columns(pool, "rv_author").await, cols);
    // A fresh adopt, with and without the v2 ledger table.
    for with_ledger in [true, false] {
        let Some(db2) = fresh(b).await else { return };
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        v1_project(&dir);
        adopt::adopt(&dir, backend_of(&db2.pool)).unwrap();
        if with_ledger {
            Ledger::default_names().ensure(&db2.pool).await.unwrap();
        }
        let rep = migrate(&db2.pool, &dir, &dry).await.unwrap();
        assert!(
            rep.planned.iter().any(|l| l.contains("CREATE TABLE")),
            "{rep:?}"
        );
        assert!(rows(&db2.pool).await.is_empty());
        assert!(columns(&db2.pool, "ad_author").await.is_empty());
    }
}

/// `--to` rolls back the target's descendants in `seq` order; one in
/// another app needs `--cascade` (review fix 2, 7.1).
async fn down_to_follows_the_ledger(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let table = |name: &str| {
        json!({"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}})
    };
    put(
        &dir,
        "0001_pa",
        &v2("0001_pa", &[], json!([table("dt_pa")])),
    );
    let blog = root.path().join("blog/migrations");
    let mut b1 = v2("0001_bl", &[], json!([table("dt_bl")]));
    b1["app"] = json!("blog");
    b1["depends_on"] = json!(["project:0001_pa"]);
    put(&blog, "0001_bl", &b1);
    let mut p2 = v2("0002_pb", &["0001_pa"], json!([table("dt_pb")]));
    p2["depends_on"] = json!(["blog:0001_bl"]);
    put(&dir, "0002_pb", &p2);
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0001_pa", "0001_bl", "0002_pb"]
    );
    let rep = downgrade_to(pool, &dir, "project:0002_pb", &opts())
        .await
        .unwrap();
    assert!(rep.rolled_back.is_empty(), "{rep:?}");
    let e = downgrade_to(pool, &dir, "blog:0001_bl", &opts())
        .await
        .expect_err("needs --cascade");
    assert!(
        e.to_string().contains("project:0002_pb") && e.to_string().contains("--cascade"),
        "{e}"
    );
    assert_eq!(columns(pool, "dt_pb").await, ["id"]);
    let mut out = Vec::new();
    crate::manage::migrate::run_with_writer(
        pool,
        &dir,
        ["dbmigrate", "down", "--to", "blog:0001_bl", "--cascade"].map(String::from),
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "Rolled back 0002_pb\n");
    assert_eq!(columns(pool, "dt_bl").await, ["id"]);
}

/// A rollback cut off after a statement resumes from its probe (review fix 3).
async fn a_cut_off_rollback_resumes_by_probe(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let crashing = Options {
        crash: Some(Crash::AfterStatement(0)),
        ..Options::default()
    };
    let cut = downgrade(pool, &dir, 1, &crashing).await;
    // The first reverse unit is autocommit on MySQL (DDL) and PG (DROP INDEX
    // CONCURRENTLY), where the cut lands; SQLite has none.
    assert_eq!(cut.is_err(), b != B::Lite, "{cut:?}");
    if cut.is_err() {
        // The natural retry, one step: the half-finished rollback is that step.
        assert_eq!(
            downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
            ["0002_bio"]
        );
    }
    assert_eq!(columns(pool, "rv_author").await, ["id", "name"]);
    assert_eq!(rows(pool).await.len(), 1);
}

/// Resuming a failed row marks it running with no stale error class, so
/// its heartbeat counts and a crash mid-resume shows no old failure.
async fn a_resumed_failed_row_runs(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    crashed_bio(pool, &dir).await;
    let l = Ledger::default_names();
    let row = l
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == "0002_bio")
        .unwrap();
    assert_eq!(row.state, RowState::Failed, "{b:?}");
    assert!(row.error_class.is_some());
    l.claim(pool, ("project", "0002_bio"), &row.run_id, "resumer")
        .await
        .unwrap();
    let row = l
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == "0002_bio")
        .unwrap();
    assert_eq!(row.state, RowState::Running, "{b:?}");
    assert_eq!(row.error_class, None);
}

/// Rewrite `id`'s row as a newer release would: a plan (and, with
/// `session`, a DDL session) holding a variant this release lacks.
async fn from_a_newer_release(pool: &Pool, id: &str, state: Option<&str>, session: bool) {
    let t = pool.dialect().quote_ident(&Ledger::default_names().table);
    let mut set = String::from(
        "unit_plan = '[{\"op\":0,\"kind\":\"from_the_future\",\"sql\":[],\"probe\":null}]', \
         engine_version = '9.9.0'",
    );
    if session {
        set.push_str(", session = '{\"backend\":\"from_the_future\"}'");
    }
    if let Some(st) = state {
        set.push_str(&format!(", state = '{st}'"));
    }
    raw_execute_pool(
        &format!("UPDATE {t} SET {set} WHERE id = '{id}'"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
}

/// The clear refusal a newer row's plan earns, not a raw serde error.
fn names_the_newer_release(e: &RunError) {
    let m = e.to_string();
    assert!(
        m.contains("project:0002_bio") && m.contains("9.9.0") && m.contains("upgrade"),
        "{m}"
    );
}

/// Rewrite `id`'s row with a state only a newer release knows.
async fn in_a_newer_state(pool: &Pool, id: &str) {
    let t = pool.dialect().quote_ident(&Ledger::default_names().table);
    raw_execute_pool(
        &format!(
            "UPDATE {t} SET state = 'from_the_future', engine_version = '9.9.0' WHERE id = '{id}'"
        ),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
}

/// A ledger state a newer release added: boot leaves the row alone with a
/// warning and status shows it; rolling it back, pruning over it or running
/// files of this release past it is refused, naming that release.
async fn a_newer_state_is_left_alone_and_refused(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    squash::squash(&dir, &dir, "project", "0001_author", "0002_bio").unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    in_a_newer_state(pool, "0002_bio").await;
    in_a_newer_state(pool, "0002_squash").await;
    let boot = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(boot.applied.is_empty(), "{b:?}");
    assert!(
        boot.warnings
            .iter()
            .any(|w| w.contains("project:0002_bio") && w.contains("9.9.0")),
        "{boot:?}"
    );
    let project = load::load_project(&dir).unwrap();
    let lines = cli::status_lines(pool, &project, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(
        lines
            .iter()
            // The checkpoint stands for the files it replaces.
            .any(|l| l.starts_with("[?] project:0002_squash") && l.contains("from_the_future")),
        "{lines:?}"
    );
    let e = downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("9.9.0") && e.contains("upgrade"), "{e}");
    let mut out = Vec::new();
    let args = ["dbmigrate", "squash", "--prune", "0002_squash"].map(String::from);
    let e = crate::manage::migrate::run_with_writer(pool, &dir, args.to_vec(), &mut out)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("project:0002_squash") && e.contains("9.9.0"),
        "{e}"
    );
    assert!(dir.join("0001_author.json").exists(), "pruned over it");
    // Drift can't be judged without that row: refused, not reported as drift.
    let e = cli::drift_report(pool, &project, RunAs::Single)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("9.9.0") && e.contains("upgrade"), "{e}");
    // A file of this release still to run: refused, nothing runs.
    let nick = json!([{"op": "add_column", "v": 1, "table": "rv_author",
        "column": {"column": "nick", "ty": "string", "max_length": 20, "nullable": true}}]);
    put(&dir, "0003_nick", &v2("0003_nick", &["0002_bio"], nick));
    let e = migrate(pool, &dir, &opts()).await.unwrap_err().to_string();
    assert!(e.contains("project:0002_bio") && e.contains("9.9.0"), "{e}");
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
}

/// A rolling deploy: a newer release's plan leaves boot, status and a
/// plain rollback (which renders from the body) working on an older pod.
async fn a_newer_plan_leaves_boot_and_status_working(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    from_a_newer_release(pool, "0002_bio", None, true).await;
    let boot = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(boot.applied.is_empty(), "{b:?}");
    let project = load::load_project(&dir).unwrap();
    let lines = cli::status_lines(pool, &project, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(lines.iter().any(|l| l.contains("0002_bio")), "{lines:?}");
    assert_eq!(
        downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
        ["0002_bio"]
    );
}

/// Resuming or finishing the rollback of a newer release's row needs its
/// plan: refused with the release that wrote it.
async fn a_newer_plan_refuses_resume_and_rollback(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    crashed_bio(pool, &dir).await;
    from_a_newer_release(pool, "0002_bio", None, false).await;
    let project = load::load_project(&dir).unwrap();
    cli::status_lines(pool, &project, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    names_the_newer_release(&migrate(pool, &dir, &opts()).await.unwrap_err());
    from_a_newer_release(pool, "0002_bio", Some("rolling_back"), false).await;
    names_the_newer_release(&downgrade(pool, &dir, 1, &opts()).await.unwrap_err());
}

/// Forgetting a rolled-back row is all or nothing: a crash after its
/// delete keeps the row, and the next `down` finishes it as its step.
async fn a_crash_while_forgetting_keeps_the_row(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let crashing = Options {
        crash: Some(Crash::MidForget),
        ..Options::default()
    };
    downgrade(pool, &dir, 1, &crashing)
        .await
        .expect_err("crashed");
    assert_eq!(
        rows(pool).await.len(),
        2,
        "{b:?}: the row went without its event"
    );
    assert_eq!(
        downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
        ["0002_bio"]
    );
    assert_eq!(rows(pool).await.len(), 1);
}

/// A rollback cut before its row turns `rolling_back` leaves no stale
/// op count from an earlier rollback for `--resume-forward` to trust.
async fn a_cut_before_rollback_begins_keeps_its_count(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    crashed_bio(pool, &dir).await;
    // A full cycle first: its began event counts every op.
    migrate(pool, &dir, &opts()).await.unwrap();
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    let partial = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..Options::default()
    };
    migrate(pool, &dir, &partial).await.expect_err("crashed");
    let cut = Options {
        crash: Some(Crash::BeforeRollbackBegins),
        ..Options::default()
    };
    downgrade(pool, &dir, 1, &cut).await.expect_err("crashed");
    let forward = Options {
        resume_forward: true,
        ..Options::default()
    };
    migrate(pool, &dir, &forward).await.unwrap();
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
    let live = crate::migrate::v2::catalog::read_table(pool, "rv_author")
        .await
        .unwrap()
        .unwrap();
    assert!(
        live.indexes.iter().any(|i| i.name == "rv_author_name_idx"),
        "{b:?}: the index never ran"
    );
}

/// Every inverse and blocker is planned before the first statement
/// (review fix 4), and a failed row blocks rollback (review fix 5).
async fn rollback_is_planned_up_front(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let drop = json!([{"op": "drop_column", "v": 1, "table": "rv_author", "column": "bio",
        "was": {"column": "bio", "ty": "string", "max_length": 80, "nullable": true}}]);
    put(&dir, "0003_drop", &v2("0003_drop", &["0002_bio"], drop));
    let nick = json!([{"op": "add_column", "v": 1, "table": "rv_author",
        "column": {"column": "nick", "ty": "string", "max_length": 20, "nullable": true}}]);
    put(&dir, "0004_nick", &v2("0004_nick", &["0003_drop"], nick));
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(code(downgrade(pool, &dir, 2, &opts()).await), Code::Blocked);
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "nick"]);
    assert_eq!(rows(pool).await.len(), 4);
    // A failed row rolls back the work it has in effect (7.6).
    let Some(db2) = fresh(b).await else { return };
    let (_root, dir) = author_only();
    crashed_bio(&db2.pool, &dir).await;
    assert_eq!(columns(&db2.pool, "rv_author").await, ["id", "name", "bio"]);
    assert_eq!(
        downgrade(&db2.pool, &dir, 1, &opts())
            .await
            .unwrap()
            .rolled_back,
        ["0002_bio"]
    );
    assert_eq!(columns(&db2.pool, "rv_author").await, ["id", "name"]);
    // A cut-off autocommit unit: its effect is unknown until apply settles it.
    let Some(db3) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    put(
        &dir,
        "0002_ix",
        &v2("0002_ix", &["0001_author"], raw_index()),
    );
    let cut = Options {
        crash: Some(Crash::AfterStart(1)),
        ..Options::default()
    };
    migrate(&db3.pool, &dir, &cut).await.expect_err("cut off");
    let before = ledger_snapshot(&db3.pool).await;
    assert_eq!(
        code(downgrade(&db3.pool, &dir, 1, &opts()).await),
        Code::State
    );
    assert_eq!(ledger_snapshot(&db3.pool).await, before);
}

/// A pooled SQLite connection that cached the schema before another one
/// added a column still drops it (CI: `no such column: ""bio""`).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_stale_sqlite_connection_drops_a_new_column() {
    let db = fresh(B::Lite).await.unwrap();
    let create = "CREATE TABLE rv_author (id INTEGER PRIMARY KEY, name TEXT)";
    raw_execute_pool(create, Vec::new(), &db.pool)
        .await
        .unwrap();
    // This connection caches the schema without `bio`; another adds it.
    let mut stale = db.pool.acquire().await.unwrap();
    let mut tx = stale.begin().await.unwrap();
    sql::raw_execute_tx("SELECT * FROM rv_author", Vec::new(), &mut tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let other = Pool::connect(&db.url).await.unwrap();
    let add = "ALTER TABLE rv_author ADD COLUMN \"bio\" VARCHAR(80)";
    raw_execute_pool(add, Vec::new(), &other).await.unwrap();
    other.close().await;
    let mut tx = schema_tx(&mut stale).await.unwrap();
    let drop = "ALTER TABLE rv_author DROP COLUMN \"bio\"";
    sql::raw_execute_tx(drop, Vec::new(), &mut tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// A custom ledger name keeps its case on every query (review fix 11), and
/// adopt reads the app's own v1 ledger (review fix 7).
async fn custom_ledgers_keep_their_names(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let caps = Options {
        ledger: Some("__MyApp_Migrations__".to_owned()),
        ..Options::default()
    };
    let (_root, dir) = project();
    assert_eq!(migrate(pool, &dir, &caps).await.unwrap().applied.len(), 2);
    assert_eq!(Ledger::of(&caps).rows(pool).await.unwrap().len(), 2);
    downgrade(pool, &dir, 1, &caps).await.unwrap();
    assert_eq!(
        migrate(pool, &dir, &caps).await.unwrap().applied,
        ["0002_bio"]
    );
    // An app whose v1 ledger is its own: the default one has none of its names.
    let Some(db2) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    v1_project(&dir);
    crate::migrate::Builder::new()
        .ledger("__alpha_migrations__")
        .migrate(&db2.pool, &dir)
        .await
        .unwrap();
    adopt::adopt(&dir, backend_of(&db2.pool)).unwrap();
    let alpha = Options {
        ledger: Some("__alpha_migrations__".to_owned()),
        ..Options::default()
    };
    assert_eq!(
        migrate(&db2.pool, &dir, &alpha).await.unwrap().applied,
        ["0003_adopt"]
    );
    let kinds = Ledger::of(&alpha)
        .event_kinds(&db2.pool, ("project", "0003_adopt"))
        .await
        .unwrap();
    assert!(kinds.contains(&"adopted".to_owned()), "{kinds:?}");
}

/// A drop cut off by a kill leaves an invalid index on PG: resume runs the
/// drop again (review fix 10).
async fn an_invalid_index_left_by_a_drop_is_dropped_again(b: B) {
    if b != B::Pg {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let drop = json!([{"op": "drop_index", "v": 1, "table": "rv_author", "name": "rv_author_name_idx",
        "was": {"name": "rv_author_name_idx", "columns": ["name"]}}]);
    put(&dir, "0003_drop", &v2("0003_drop", &["0002_bio"], drop));
    let crashing = Options {
        crash: Some(Crash::AfterStart(0)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("cut off");
    // What a killed CONCURRENTLY drop leaves: the index, invalid.
    let marked = raw_execute_pool(
        "UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'rv_author_name_idx'::regclass",
        Vec::new(),
        pool,
    )
    .await;
    if let Err(e) = marked {
        let required = env::var(matrix::REQUIRE_LIVE_VAR)
            .is_ok_and(|r| r.split(',').any(|b| b.trim() == "postgres"));
        assert!(!required, "the test role cannot mark an index invalid: {e}");
        eprintln!("skipping: the test role cannot mark an index invalid");
        return;
    }
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0003_drop"]
    );
}

/// A rolled-back drop of a renamed table gets back the pkey and sequence
/// names state keeps, not the ones PG picks for the new name.
async fn a_rolled_back_drop_keeps_its_pg_names(b: B) {
    if b != B::Pg {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "pn_customer",
        "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false}]}});
    put(&dir, "0001_c", &v2("0001_c", &[], json!([create])));
    let rename = json!({"op": "rename_table", "v": 1, "from": "pn_customer", "to": "pn_client"});
    put(&dir, "0002_r", &v2("0002_r", &["0001_c"], json!([rename])));
    // `was` is the table as state holds it after the rename.
    let p = load::load_project(&dir).unwrap();
    let state = load::replay(&p).unwrap().states[&Target::Tenant].clone();
    let was = serde_json::to_value(state.tables["pn_client"].as_ref()).unwrap();
    let drop = json!({"op": "drop_table", "v": 1, "table": "pn_client", "was": was});
    put(&dir, "0003_d", &v2("0003_d", &["0002_r"], json!([drop])));
    migrate(pool, &dir, &opts()).await.unwrap();
    let lossy = Options {
        accept_data_loss: true,
        ..Options::default()
    };
    downgrade(pool, &dir, 1, &lossy).await.unwrap();
    fs::remove_file(dir.join("0003_d.json")).unwrap();
    let p = load::load_project(&dir).unwrap();
    let state = load::replay(&p).unwrap().states[&Target::Tenant].clone();
    let want = &state.tables["pn_client"];
    let pkey: Vec<(String,)> = sql::raw_query_pool(
        "SELECT conname::text FROM pg_constraint \
         WHERE conrelid = 'pn_client'::regclass AND contype = 'p'",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(Some(pkey[0].0.as_str()), want.pg_pkey.as_deref());
    let seq: Vec<(String,)> = sql::raw_query_pool(
        "SELECT pg_get_serial_sequence('pn_client', 'id')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(
        seq[0].0.rsplit('.').next(),
        want.pg_sequence.as_deref(),
        "sequence"
    );
    // The next unit's exact probe of the table passes.
    let rename = json!({"op": "rename_table", "v": 1, "from": "pn_client", "to": "pn_buyer"});
    put(&dir, "0004_r", &v2("0004_r", &["0002_r"], json!([rename])));
    migrate(pool, &dir, &opts()).await.unwrap();
}

/// An FK added over rows that point at nothing is refused on every backend;
/// on SQLite the rebuild's `foreign_key_check` refuses it.
async fn an_fk_over_orphan_rows_is_refused(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let parent = json!({"op": "create_table", "v": 1, "table": {"name": "fo_parent",
        "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
    let child = json!({"op": "create_table", "v": 1, "table": {"name": "fo_child",
        "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"column": "parent_id", "ty": "i64", "nullable": true}]},
        "indexes": [{"name": "fo_child_parent_idx", "columns": ["parent_id"]}]});
    put(&dir, "0001_t", &v2("0001_t", &[], json!([parent, child])));
    migrate(pool, &dir, &opts()).await.unwrap();
    for sql in [
        "INSERT INTO fo_parent (id) VALUES (1)",
        "INSERT INTO fo_child (id, parent_id) VALUES (1, 1)",
        "INSERT INTO fo_child (id, parent_id) VALUES (2, 99)",
    ] {
        raw_execute_pool(sql, Vec::new(), pool).await.unwrap();
    }
    let fk = json!({"op": "add_fk", "v": 1, "table": "fo_child", "column": "parent_id",
        "fk": {"to": "fo_parent", "on": "id", "name": "fo_child_parent_fk"}});
    put(&dir, "0002_fk", &v2("0002_fk", &["0001_t"], json!([fk])));
    let err = migrate(pool, &dir, &opts()).await.err();
    assert!(err.is_some(), "{b:?}: an FK over an orphan row applied");
    if b == B::Lite {
        let msg = err.unwrap().to_string();
        assert!(msg.contains("FOREIGN KEY points at no row"), "{msg}");
        // The column and the row, no Debug text, and what to do next.
        assert!(msg.contains("`fo_child`.`parent_id` at rowid 2"), "{msg}");
        assert!(!msg.contains("Some("), "{msg}");
        assert!(msg.contains("set `parent_id` to NULL"), "{msg}");
    }
    assert_eq!(count(pool, "SELECT COUNT(*) FROM fo_child").await, 2);
    raw_execute_pool("DELETE FROM fo_child WHERE id = 2", Vec::new(), pool)
        .await
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
}

/// A `create_table` over a hand-made table names `adopt_table` and records
/// nothing; an `adopt_table` that differs on a project table says to fix the
/// table, never to run engine v1.
async fn a_hand_made_table_names_adopt_table(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    // Made by hand as each backend's engine would make it, so only the
    // nullability below differs.
    let ddl = if b == B::Lite {
        "CREATE TABLE hm_card (id INTEGER PRIMARY KEY, code TEXT NOT NULL)"
    } else {
        "CREATE TABLE hm_card (id BIGINT PRIMARY KEY, code VARCHAR(50) NOT NULL)"
    };
    raw_execute_pool(ddl, Vec::new(), pool).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let table = |nullable: bool| {
        json!({"name": "hm_card", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "code", "ty": "string", "max_length": 50, "nullable": nullable}]})
    };
    let op = |kind: &str, nullable: bool| json!([{"op": kind, "v": 1, "table": table(nullable)}]);
    put(
        &dir,
        "0001_t",
        &v2("0001_t", &[], op("create_table", false)),
    );
    let msg = migrate(pool, &dir, &opts()).await.unwrap_err().to_string();
    assert!(msg.contains("MV2-E025"), "{b:?}: {msg}");
    assert!(
        msg.contains("`adopt_table` in place of this `create_table`"),
        "{msg}"
    );
    // Nothing recorded: the edited file is not "changed after it ran".
    put(&dir, "0001_t", &v2("0001_t", &[], op("adopt_table", true)));
    let msg = migrate(pool, &dir, &opts()).await.unwrap_err().to_string();
    assert!(msg.contains("MV2-E023"), "{b:?}: {msg}");
    assert!(msg.contains("Change the table to match"), "{msg}");
    assert!(!msg.contains("manage migrate`"), "{msg}");
    put(&dir, "0001_t", &v2("0001_t", &[], op("adopt_table", false)));
    migrate(pool, &dir, &opts()).await.unwrap();
}

/// Drift tells a unique index from a unique constraint (review fix 8).
async fn drift_sees_a_constraint_kind(b: B) {
    if b == B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "CREATE UNIQUE INDEX rv_author_name_key ON rv_author (name)",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let p = load::load_project(&dir).unwrap();
    let mut state = load::replay(&p).unwrap().states[&Target::Tenant].clone();
    let mut t = (*state.tables["rv_author"]).clone();
    t.indexes.push(super::super::state::IndexDef {
        name: "rv_author_name_key".into(),
        columns: vec!["name".into()],
        unique: true,
        method: "btree".into(),
        predicate: None,
        include: Vec::new(),
        skipped_on: Vec::new(),
        constraint: true,
    });
    state.tables.insert("rv_author".into(), Arc::new(t));
    let diff = probe::drift(pool, &state, Place::Logical).await.unwrap();
    assert!(diff.iter().any(|m| m.what == "constraint"), "{diff:?}");
}

/// Drift sees a live `ON UPDATE` the engine never writes.
async fn drift_sees_an_fk_on_update(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "CREATE TABLE ou_book (id BIGINT NOT NULL PRIMARY KEY, author_id BIGINT, \
         CONSTRAINT ou_book_author_id_fkey FOREIGN KEY (author_id) REFERENCES rv_author (id) \
         ON UPDATE CASCADE)",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    raw_execute_pool(
        "CREATE INDEX ou_book_author_id_idx ON ou_book (author_id)",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let book = json!({"op": "create_table", "v": 1, "table": {"name": "ou_book", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "author_id", "ty": "i64", "nullable": true,
                    "fk": {"name": "ou_book_author_id_fkey", "to": "rv_author", "on": "id"}}]},
        "indexes": [{"name": "ou_book_author_id_idx", "columns": ["author_id"]}]});
    put(
        &dir,
        "0002_book",
        &v2("0002_book", &["0001_author"], json!([book])),
    );
    let p = load::load_project(&dir).unwrap();
    let state = load::replay(&p).unwrap().states[&Target::Tenant].clone();
    let diff = probe::drift(pool, &state, Place::Logical).await.unwrap();
    assert!(
        diff.iter().any(|m| m.what == "on_update"),
        "{b:?}: {diff:?}"
    );
}

/// Engine v2 refuses MariaDB at its first contact, with one typed error.
/// Runs only where `MYSQL_TEST_URL` is a MariaDB server (CI's mariadb shards).
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_mariadb_server_is_refused() {
    let Some(url) = matrix::live_url("MYSQL_TEST_URL", "mysql") else {
        return;
    };
    let pool = Pool::connect(&url).await.unwrap();
    let v: Vec<(String,)> =
        sql::raw_query_pool("SELECT CAST(VERSION() AS CHAR)", Vec::new(), &pool)
            .await
            .unwrap();
    if !mysql::is_mariadb(&v[0].0) {
        return;
    }
    let (_root, dir) = project();
    let e = migrate(&pool, &dir, &opts()).await.expect_err("refused");
    assert!(
        matches!(e, RunError::Db(MigrateError::UnsupportedServer { .. })),
        "{e:?}"
    );
    pool.close().await;
    let msg = e.to_string();
    assert!(
        msg.contains("MySQL 8.0.16+")
            && msg.contains("stays on engine v1 (`manage migrate`)")
            && msg.contains("the commit before `dbmigrate adopt`"),
        "{msg}"
    );
    // Every verb refuses before it writes: no v2 table, no file changed.
    let db = fresh(B::My).await.unwrap();
    let v2_tables = || async {
        let n: Vec<(i64,)> = sql::raw_query_pool(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() \
             AND LOCATE('rustango_migrations_v2', table_name) > 0",
            Vec::new(),
            &db.pool,
        )
        .await
        .unwrap();
        n[0].0
    };
    let e = downgrade(&db.pool, &dir, 1, &opts())
        .await
        .expect_err("refused");
    assert!(
        matches!(e, RunError::Db(MigrateError::UnsupportedServer { .. })),
        "{e:?}"
    );
    assert_eq!(v2_tables().await, 0, "down created the ledger");
    let v1 = tempfile::tempdir().unwrap();
    let v1dir = v1.path().join("migrations");
    fs::create_dir_all(&v1dir).unwrap();
    let initial = Migration {
        name: "0001_initial".into(),
        created_at: String::new(),
        prev: None,
        atomic: true,
        scope: MigrationScope::Tenant,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: SchemaSnapshot::default(),
        forward: Vec::new(),
    };
    file::write(&v1dir.join("0001_initial.json"), &initial).unwrap();
    let empty = tempfile::tempdir().unwrap();
    let files = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    for (d, verb) in [
        (&dir, vec!["down", "1"]),
        (&dir, vec!["down", "--to", "0001_author"]),
        (&v1dir, vec!["adopt"]),
        (&empty.path().to_path_buf(), vec!["make"]),
        (&dir, vec!["status"]),
    ] {
        let before = files(d);
        let args: Vec<String> = verb.iter().map(|s| (*s).to_owned()).collect();
        let e = crate::migrate::v2::cli::run::<_, crate::migrate::v2::cli::NoFleet>(
            crate::migrate::v2::cli::Route::Single(&db.pool),
            d,
            &args,
            &mut Vec::new(),
        )
        .await
        .map_or_else(|e| e, |()| panic!("{verb:?} ran on MariaDB"));
        assert!(
            matches!(e, MigrateError::UnsupportedServer { .. }),
            "{verb:?}: {e:?}"
        );
        assert_eq!(files(d), before, "{verb:?} changed files");
        assert_eq!(v2_tables().await, 0, "{verb:?} created the ledger");
    }
}

/// A run dropped mid-unit (SIGTERM, task abort, a timeout) frees the
/// migrate lock: the next run takes it at once.
async fn a_dropped_run_frees_the_lock(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = rd_project();
    put(
        &dir,
        "0002_locale",
        &v2("0002_locale", &["0001_users"], json!([example_a()[0]])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    seed(pool, 1).await;
    let mut fill = example_a()[1].clone();
    fill["allow"] = json!([{"code": "MV2-E028", "reason": "test"}]);
    put(
        &dir,
        "0003_fill",
        &v2("0003_fill", &["0002_locale"], json!([fill])),
    );
    // Block the data unit on a held row, then drop the run while it waits.
    let holder = Pool::connect(&db.url).await.unwrap();
    let mut hconn = holder.acquire().await.unwrap();
    let mut htx = hconn.begin().await.unwrap();
    sql::raw_execute_tx(
        "UPDATE rd_user SET name = 'held' WHERE id = 1",
        Vec::new(),
        &mut htx,
    )
    .await
    .unwrap();
    let cut = tokio::time::timeout(
        Duration::from_secs(3),
        migrate::with_table_lock_timeout(lock_secs(60), migrate(pool, &dir, &opts())),
    )
    .await;
    // SQLite runs in-process: the dropped run's statement still waits on the
    // worker thread, and the lock stays until it lands, so a next run never
    // races its late write. Release the row first there.
    let lite = b == B::Lite;
    let mut htx = Some(htx);
    if lite {
        htx.take().unwrap().rollback().await.unwrap();
    }
    // On a server the dropped statement may still wait there: the lock must
    // be free anyway, while the row is still held.
    let lock = migrate::with_lock_timeout(
        Duration::from_secs(if lite { 12 } else { 3 }),
        migrate::with_migrate_lock_held_v2(pool, &LockScope::Session, || async { Ok(()) }),
    )
    .await;
    if let Some(tx) = htx.take() {
        tx.rollback().await.unwrap();
    }
    drop(htx);
    drop(hconn);
    holder.close().await;
    assert!(cut.is_err(), "the run was still waiting");
    lock.unwrap_or_else(|e| panic!("the dropped run kept the migrate lock: {e}"));
    let next =
        migrate::with_lock_timeout(Duration::from_secs(5), migrate(pool, &dir, &opts())).await;
    let rep = next.unwrap_or_else(|e| panic!("the dropped run kept the lock: {e}"));
    assert_eq!(rep.applied, ["0003_fill"]);
}

// ---- data_rust (2b) ----

use super::super::step::{run_step, Batch, Scope, StepCtx, StepError, StepResult};

/// `st_user` (id, name, greeting) gets "hi" where the greeting is unset;
/// down unsets it again.
#[crate::data_step(app = "steps", id = "greet_v1")]
impl GreetV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        t.query()
            .filter_is_null("greeting", true)
            .update(ctx, &[("greeting", "hi".into())])
            .await?;
        Ok(batch.done())
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        t.query()
            .filter_is_null("greeting", false)
            .update(ctx, &[("greeting", SqlValue::Null)])
            .await?;
        Ok(batch.done())
    }
}

/// Writes, then swallows a failed statement: the unit must roll back.
#[crate::data_step(app = "steps", id = "swallow_v1")]
impl SwallowV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        t.query().update(ctx, &[("greeting", "x".into())]).await?;
        let _ = ctx
            .raw(
                "UPDATE {{t:st_user}} SET no_such_column = 1",
                Vec::new(),
                None,
            )
            .await;
        Ok(batch.done())
    }
}

/// Writes, then ends the unit's transaction through `ctx.raw`.
#[crate::data_step(app = "steps", id = "commit_v1")]
impl CommitV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        t.query().update(ctx, &[("greeting", "x".into())]).await?;
        ctx.raw("COMMIT", Vec::new(), None).await?;
        Ok(batch.done())
    }
}

/// Runs this backend's unit-scoped statement through `ctx.raw`.
#[crate::data_step(app = "steps", id = "scoped_v1")]
impl ScopedV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        ctx.raw(unit_scoped(ctx.dialect().kind()), Vec::new(), None)
            .await?;
        Ok(batch.done())
    }
}

/// A statement whose effect ends with its unit, per backend.
fn unit_scoped(kind: DialectKind) -> &'static str {
    match kind {
        DialectKind::Postgres => "SET CONSTRAINTS ALL DEFERRED",
        DialectKind::Mysql => "SET @rgo_scoped = 7",
        _ => "PRAGMA defer_foreign_keys = ON",
    }
}

/// Writes, then runs DDL MySQL commits on its own.
#[crate::data_step(app = "steps", id = "truncate_v1")]
impl TruncateV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        t.query().update(ctx, &[("greeting", "x".into())]).await?;
        ctx.raw("TRUNCATE TABLE {{t:st_user}}", Vec::new(), None)
            .await?;
        Ok(batch.done())
    }
}

/// Reaches for the app's default pool inside the step.
#[crate::data_step(app = "steps", id = "escape_v1")]
impl EscapeV1 {
    async fn up(_ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        match databases::default() {
            None => Err(StepError::Message(
                "databases::default() is refused in a step".into(),
            )),
            Some(_) => Ok(batch.done()),
        }
    }
}

/// Whether the step below panicked, one flag per backend: their tests run at once.
static PANICKED: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];

fn panicked(kind: DialectKind) -> &'static AtomicBool {
    &PANICKED[match kind {
        DialectKind::Postgres => 0,
        DialectKind::Mysql => 1,
        DialectKind::Sqlite => 2,
    }]
}

/// Panics on its first run on each backend, then succeeds.
#[crate::data_step(app = "steps", id = "panic_once_v1")]
impl PanicOnceV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        t.query().update(ctx, &[("greeting", "p".into())]).await?;
        assert!(
            panicked(ctx.dialect().kind()).swap(true, atomic::Ordering::SeqCst),
            "first run panics"
        );
        Ok(batch.done())
    }
}

/// Touches a table outside its op's footprint.
#[crate::data_step(app = "steps", id = "outside_v1")]
impl OutsideV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        ctx.table("st_other")?;
        Ok(batch.done())
    }
}

/// [`v2`] for the app the test steps are registered under.
fn vs(id: &str, parents: &[&str], ops: Value) -> Value {
    let mut f = v2(id, parents, ops);
    f["app"] = json!("steps");
    f
}

fn st_users() -> Value {
    json!({"op": "create_table", "v": 1, "table": {"name": "st_user", "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false},
        {"column": "name", "ty": "string", "max_length": 20, "nullable": true},
        {"column": "greeting", "ty": "string", "max_length": 20, "nullable": true}]}})
}

fn rust_op(id: &str, down: Value) -> Value {
    json!({"op": "data_rust", "v": 1, "id": id,
        "tables": {"read": ["st_user"], "write": ["st_user.greeting"]}, "down": down,
        "allow": [{"code": "MV2-E028", "reason": "test"}]})
}

/// `0001` creates `st_user`; rows go in; `0002` runs `ops`.
async fn st_project(pool: &Pool, ops: Value) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_users",
        &vs("0001_users", &[], json!([st_users()])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    for n in ["a", "b"] {
        raw_execute_pool(
            &format!("INSERT INTO st_user (name) VALUES ('{n}')"),
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
    }
    put(&dir, "0002_step", &vs("0002_step", &["0001_users"], ops));
    (root, dir)
}

/// Unit-scoped statements run in `raw_sql` and `ctx.raw`; MySQL's user
/// variable does not reach the pool's connections.
async fn unit_scoped_statements_run(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let sql = unit_scoped(pool.dialect().kind());
    let raw = json!({"op": "raw_sql", "v": 1, "id": "scoped_sql", "up": {"any": sql},
        "state": []});
    let (_root, dir) = st_project(
        pool,
        json!([raw, rust_op("scoped_v1", json!({"noop": "test"}))]),
    )
    .await;
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    if b == B::My {
        for _ in 0..4 {
            let r: Vec<(Option<i64>,)> =
                sql::raw_query_pool("SELECT @rgo_scoped", Vec::new(), pool)
                    .await
                    .unwrap();
            assert_eq!(r[0].0, None, "a unit's session state reached the pool");
        }
    }
}

/// A Rust step applies, rolls back by its `down`, and re-applies; its
/// code hash goes in the ledger.
async fn a_rust_step_runs_both_ways(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = st_project(pool, json!([rust_op("greet_v1", json!("rust"))])).await;
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_step"]
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting = 'hi'").await,
        2
    );
    let hashes = Ledger::default_names().step_hashes(pool).await.unwrap();
    let want = step::registered("steps", "greet_v1")[0].code_hash();
    assert_eq!(
        hashes.get(&("steps".into(), "greet_v1".into())),
        Some(&want)
    );
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting IS NULL").await,
        2
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting = 'hi'").await,
        2
    );
}

/// A swallowed statement error rolls the unit back; the app's pools are
/// out of reach; a footprint miss fails the unit (5.3, 5.4).
async fn rust_step_guards(b: B) {
    for (id, want) in [
        ("swallow_v1", "rolled back"),
        ("escape_v1", "databases::default()"),
        ("outside_v1", "not in the op's `tables`"),
        ("commit_v1", "not allowed in a transactional unit"),
        ("truncate_v1", "MySQL commits"),
    ] {
        if id == "truncate_v1" && b != B::My {
            continue;
        }
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        // A registered default pool, so only the guard can refuse it.
        databases::register("default", pool.clone());
        let (_root, dir) = st_project(pool, json!([rust_op(id, json!({"noop": "test"}))])).await;
        let e = migrate(pool, &dir, &opts()).await.expect_err(id);
        assert!(e.to_string().contains(want), "{id}: {e}");
        assert_eq!(
            count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting IS NULL").await,
            2,
            "{id}: nothing stayed written"
        );
    }
}

/// A panicking step leaves the row failed and resumable.
async fn a_panicking_step_is_resumable(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    panicked(pool.dialect().kind()).store(false, atomic::Ordering::SeqCst);
    let (_root, dir) = st_project(
        pool,
        json!([rust_op("panic_once_v1", json!({"noop": "t"}))]),
    )
    .await;
    let e = migrate(pool, &dir, &opts()).await.expect_err("panicked");
    assert!(e.to_string().contains("panicked"), "{e}");
    assert_eq!(rows(pool).await.last().unwrap().1, RowState::Failed);
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting IS NULL").await,
        2
    );
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_step"]
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting = 'p'").await,
        2
    );
}

/// A step that is not registered is refused before the first statement,
/// naming near matches and the binary.
async fn a_missing_rust_step_runs_nothing(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_users",
        &vs(
            "0001_users",
            &[],
            json!([st_users(), rust_op("greet_v2", json!("rust"))]),
        ),
    );
    let e = migrate(pool, &dir, &opts()).await.expect_err("refused");
    assert_eq!(e.code(), Some(Code::Unresolved), "{e}");
    let msg = e.to_string();
    assert!(msg.contains("near: steps:greet_v1"), "{msg}");
    let bin = env::current_exe().unwrap();
    assert!(
        msg.contains(&*bin.file_name().unwrap().to_string_lossy()),
        "{msg}"
    );
    assert!(columns(pool, "st_user").await.is_empty());
    assert!(rows(pool).await.is_empty());
}

/// A changed step: a warning once applied; a refusal for a failed row
/// until `--accept-step-change` records the new hash.
async fn a_changed_step_is_warned_or_refused(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = st_project(pool, json!([rust_op("greet_v1", json!("rust"))])).await;
    migrate(pool, &dir, &opts()).await.unwrap();
    let ledger = Ledger::default_names();
    let k = ("steps", "0002_step");
    ledger
        .event(pool, STEP_HASH, k, None, "test", Some("greet_v1 0000"))
        .await
        .unwrap();
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert!(
        rep.warnings.iter().any(|w| w.contains("greet_v1")),
        "{rep:?}"
    );
    let found = check::check(&dir, &[backend_of(pool)], None, Some(pool))
        .await
        .unwrap();
    assert!(
        found.iter().any(|f| f.msg.contains("changed after it ran")),
        "{found:#?}"
    );
    // Accepting a change is for a partial or failed step: an applied one only warns.
    let accept_applied = Options {
        accept_step_change: Some(("greet_v1".into(), "reviewed".into())),
        ..Options::default()
    };
    assert_eq!(
        code(migrate(pool, &dir, &accept_applied).await),
        Code::StepChanged
    );
    // A failed row whose step changed.
    let Some(db2) = fresh(b).await else { return };
    let pool = &db2.pool;
    let (_root, dir) = st_project(pool, json!([rust_op("greet_v1", json!("rust"))])).await;
    let crashing = Options {
        crash: Some(Crash::AfterData(0)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("crashed");
    ledger
        .event(pool, STEP_HASH, k, None, "test", Some("greet_v1 0000"))
        .await
        .unwrap();
    assert_eq!(code(migrate(pool, &dir, &opts()).await), Code::StepChanged);
    let accept = Options {
        accept_step_change: Some(("greet_v1".into(), "reviewed".into())),
        ..Options::default()
    };
    assert_eq!(
        migrate(pool, &dir, &accept).await.unwrap().applied,
        ["0002_step"]
    );
    let kinds = ledger.event_kinds(pool, k).await.unwrap();
    assert!(
        kinds.contains(&"step_change_accepted".to_owned()),
        "{kinds:?}"
    );
}

/// The same with a configured database in the run: a step of either one is
/// accepted there, and one no file has is refused.
async fn a_changed_step_is_accepted_in_its_own_database(b: B) {
    let accept = |step: &str| Options {
        accept_step_change: Some((step.into(), "reviewed".into())),
        ..Options::default()
    };
    let crashing = Options {
        crash: Some(Crash::AfterData(0)),
        ..Options::default()
    };
    for far in [false, true] {
        let what = format!("{b:?} far: {far}");
        let Some(db) = fresh(b).await else { return };
        let other = fresh(b).await.unwrap();
        let alias = format!("mv2_accept_{b:?}_{far}").to_lowercase();
        databases::register(alias.clone(), other.pool.clone());
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        // `greet_v1` runs in one database, a plain table is made in the other.
        let put_in = |id: &str, parents: &[&str], ops: Value, far: bool| {
            let mut f = vs(id, parents, ops);
            if far {
                f["target"] = json!("database");
                f["database"] = json!(alias);
            }
            put(&dir, id, &f);
        };
        let scoped = |mut op: Value, far: bool| {
            op["table"]["scope"] = json!(if far { "database" } else { "tenant" });
            op
        };
        let plain = json!({"op": "create_table", "v": 1, "table": {"name": "st_plain",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
        put_in("0001_users", &[], json!([scoped(st_users(), far)]), far);
        put_in("0001_plain", &[], json!([scoped(plain, !far)]), !far);
        migrate(&db.pool, &dir, &opts()).await.expect(&what);
        put_in(
            "0002_step",
            &["0001_users"],
            json!([rust_op("greet_v1", json!("rust"))]),
            far,
        );

        migrate(&db.pool, &dir, &crashing).await.expect_err(&what);
        let home = if far { &other.pool } else { &db.pool };
        record_greet_hash(home, "0000").await;
        let r = migrate(&db.pool, &dir, &opts()).await;
        assert_eq!(code(r), Code::StepChanged, "{what}");
        let r = migrate(&db.pool, &dir, &accept("gret_v1")).await;
        assert_eq!(code(r), Code::StepChanged, "{what}: a misspelled one");
        let rep = migrate(&db.pool, &dir, &accept("greet_v1")).await;
        let rep = rep.unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(rep.applied.contains(&"0002_step".to_owned()), "{what}");
        for (pool, table) in [
            (home, "st_user"),
            (if far { &db.pool } else { &other.pool }, "st_plain"),
        ] {
            assert!(!columns(pool, table).await.is_empty(), "{what}: {table}");
        }
    }
}

/// Make `hash` the last one recorded for `greet_v1`.
async fn record_greet_hash(pool: &Pool, hash: &str) {
    let detail = format!("greet_v1 {hash}");
    Ledger::default_names()
        .event(
            pool,
            STEP_HASH,
            ("steps", "0002_step"),
            None,
            "test",
            Some(&detail),
        )
        .await
        .unwrap();
}

/// A step hash of 0.98 or older: the same code is not a change, applied or
/// half done, and two servers starting at once record the new form once. A
/// hash another compiler may have made warns once, then compares by the new form.
async fn an_old_step_hash_is_renewed(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = st_project(pool, json!([rust_op("greet_v1", json!("rust"))])).await;
    migrate(pool, &dir, &opts()).await.unwrap();
    let step = step::registered("steps", "greet_v1")[0];
    let ledger = Ledger::default_names();
    // The step would set it again if it ran twice.
    sql::raw_execute_pool("UPDATE st_user SET greeting = NULL", Vec::new(), pool)
        .await
        .unwrap();
    record_greet_hash(pool, &step.old_code_hash()).await;
    let options = opts();
    let (one, two) = tokio::join!(migrate(pool, &dir, &options), migrate(pool, &dir, &options));
    for rep in [one.unwrap(), two.unwrap()] {
        assert!(rep.applied.is_empty() && rep.warnings.is_empty(), "{rep:?}");
    }
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM st_user WHERE greeting IS NULL").await,
        2,
        "the applied step ran again"
    );
    let hashes = ledger.step_hashes(pool).await.unwrap();
    assert_eq!(
        hashes.get(&("steps".into(), "greet_v1".into())),
        Some(&step.code_hash())
    );
    let kinds = ledger
        .event_kinds(pool, ("steps", "0002_step"))
        .await
        .unwrap();
    // The run, the old one written above, and one renewal.
    assert_eq!(
        kinds.iter().filter(|e| *e == STEP_HASH).count(),
        3,
        "{kinds:?}"
    );

    record_greet_hash(pool, &"a".repeat(64)).await;
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert!(
        rep.warnings.iter().any(|w| w.contains("rustango 0.98")),
        "{rep:?}"
    );
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert!(rep.warnings.is_empty(), "{rep:?}");

    // Half done: the same code resumes, an unclear hash is refused.
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = st_project(pool, json!([rust_op("greet_v1", json!("rust"))])).await;
    let crashing = Options {
        crash: Some(Crash::AfterData(0)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("crashed");
    record_greet_hash(pool, &"a".repeat(64)).await;
    assert_eq!(code(migrate(pool, &dir, &opts()).await), Code::StepChanged);
    record_greet_hash(pool, &step.old_code_hash()).await;
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_step"]
    );
}

/// `migrate::v2::testing`: a database before the step, then up/down and
/// the resume check.
async fn the_testing_helper_runs_a_step(b: B) {
    let Some(db) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_users",
        &vs("0001_users", &[], json!([st_users()])),
    );
    put(
        &dir,
        "0002_step",
        &vs(
            "0002_step",
            &["0001_users"],
            json!([rust_op("greet_v1", json!("rust"))]),
        ),
    );
    let t = testing::at(&db.pool, &dir, "steps", "greet_v1")
        .await
        .unwrap();
    raw_execute_pool(
        "INSERT INTO st_user (name) VALUES ('a')",
        Vec::new(),
        t.pool(),
    )
    .await
    .unwrap();
    t.assert_prefix_down().await.unwrap();
    t.assert_resume_equals_full().await.unwrap();
    assert_eq!(
        count(
            t.pool(),
            "SELECT COUNT(*) FROM st_user WHERE greeting = 'hi'"
        )
        .await,
        1
    );
}

/// The testing helper after the step's app is squashed (the step follows
/// the checkpoint), and two tests on one URL at once, each on its own
/// scratch database.
async fn the_testing_helper_after_a_squash_and_in_parallel(b: B) {
    let Some(db) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_users",
        &vs("0001_users", &[], json!([st_users()])),
    );
    put(
        &dir,
        "0002_step",
        &vs(
            "0002_step",
            &["0001_users"],
            json!([rust_op("greet_v1", json!("rust"))]),
        ),
    );
    squash::squash(&dir, &dir, "steps", "0001_users", "0001_users").unwrap();
    let (a, b2) = tokio::join!(
        testing::at_url(&db.url, &dir, "steps", "greet_v1"),
        testing::at_url(&db.url, &dir, "steps", "greet_v1"),
    );
    for t in [a, b2] {
        let t = t.unwrap_or_else(|e| panic!("{b:?}: {e}"));
        raw_execute_pool(
            "INSERT INTO st_user (name) VALUES ('a')",
            Vec::new(),
            t.pool(),
        )
        .await
        .unwrap();
        t.assert_prefix_down().await.unwrap();
    }
}

#[cfg(feature = "sqlite")]
static LOCK_PROBE_URL: OnceLock<String> = OnceLock::new();
#[cfg(feature = "sqlite")]
static LOCK_PROBE: Mutex<Option<bool>> = Mutex::new(None);

/// Before writing anything, asks a second SQLite connection for the write
/// lock: under `BEGIN IMMEDIATE` it is already taken.
#[cfg(feature = "sqlite")]
#[crate::data_step(app = "steps", id = "lock_probe_v1")]
impl LockProbeV1 {
    async fn up(_ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        use sqlx::Connection as _;
        let url = LOCK_PROBE_URL.get().expect("set by the test");
        let mut other = sqlx::SqliteConnection::connect(url)
            .await
            .map_err(|e| StepError::Message(e.to_string()))?;
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut other)
            .await
            .map_err(|e| StepError::Message(e.to_string()))?;
        let taken = sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .is_err();
        *LOCK_PROBE.lock().unwrap() = Some(taken);
        let _ = other.close().await;
        Ok(batch.done())
    }
}

/// SQLite data units take the write lock at `BEGIN` (6.9).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_data_units_begin_immediate() {
    bounded(async {
        let Some(db) = fresh(B::Lite).await else {
            return;
        };
        LOCK_PROBE_URL.set(db.url.clone()).unwrap();
        let (_root, dir) = st_project(
            &db.pool,
            json!([rust_op("lock_probe_v1", json!({"noop": "t"}))]),
        )
        .await;
        migrate(&db.pool, &dir, &opts()).await.unwrap();
        assert_eq!(
            *LOCK_PROBE.lock().unwrap(),
            Some(true),
            "the unit began deferred"
        );
    })
    .await;
}

/// The leaked historical-table bytes are logged once per run.
#[cfg(all(feature = "sqlite", feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn leaked_bytes_are_logged_once_per_run() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let buf = crate::testkit::CaptureWriter::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(buf.clone()),
    );
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    bounded(async {
        let Some(db) = fresh(B::Lite).await else {
            return;
        };
        let (_root, dir) = st_project(&db.pool, json!([rust_op("greet_v1", json!("rust"))])).await;
        migrate(&db.pool, &dir, &opts()).await.unwrap();
    })
    .await;
    let out = buf.contents();
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("historical tables interned this run"))
        .collect();
    assert_eq!(lines.len(), 1, "{out}");
    assert!(lines[0].contains("leaked_bytes="), "{}", lines[0]);
}

// ---- batching (3a) ----

/// Example D's backfill: users above the cursor, `size` at a time, copied
/// into `ed_address`; the cursor is the last user id copied.
#[crate::data_step(app = "steps", id = "move_address_v1")]
impl MoveAddressV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let users = ctx.table("ed_user")?;
        let mut q = users.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q
            .limit(i64::try_from(batch.size()).unwrap_or(i64::MAX))
            .fetch(ctx)
            .await?;
        let address = ctx.table("ed_address")?;
        let copies: Vec<Vec<(&str, SqlValue)>> = rows
            .iter()
            .map(|r| {
                vec![
                    ("user_id", r.key("id").unwrap()),
                    ("street", r.key("street").unwrap()),
                ]
            })
            .collect();
        address.insert_many(ctx, &copies).await?;
        Ok(batch.advance_to(rows.last().and_then(|r| r.key("id"))))
    }
}

/// Example D's backfill with a down: it deletes the copies of its range.
#[crate::data_step(app = "steps", id = "move_address_v2")]
impl MoveAddressV2 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        MoveAddressV1::up(ctx, batch).await
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let address = ctx.table("ed_address")?;
        let mut q = address.query();
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("user_id", lo.clone());
        }
        if let Some(hi) = batch.hi() {
            q = q.filter_lte("user_id", hi.clone());
        }
        q.delete(ctx).await?;
        Ok(batch.done())
    }
}

/// Retags rows 1-3, adds row 100, deletes row 4, capturing undo for each.
#[crate::data_step(app = "steps", id = "retag_v1")]
impl RetagV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("ud_t")?;
        use crate::core::SqlValue as V;
        for id in 1..=3_i64 {
            t.query()
                .filter_eq("id", V::I64(id))
                .update(ctx, &[("tag", V::String("b".into()))])
                .await?;
            ctx.undo()?
                .update(
                    "ud_t",
                    "id",
                    V::I64(id),
                    "tag",
                    V::String("a".into()),
                    V::String("b".into()),
                )
                .await?;
        }
        t.insert(
            ctx,
            &[("id", V::I64(100)), ("tag", V::String("new".into()))],
        )
        .await?;
        ctx.undo()?.insert("ud_t", "id", V::I64(100)).await?;
        let gone = t.query().filter_eq("id", V::I64(4)).fetch(ctx).await?;
        ctx.undo()?.delete("ud_t", "id", &gone[0]).await?;
        t.query().filter_eq("id", V::I64(4)).delete(ctx).await?;
        Ok(batch.done())
    }
}

/// Tags every row of `ud_many` in one go, capturing undo for each.
#[crate::data_step(app = "steps", id = "retag_many_v1")]
impl RetagManyV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        use crate::core::SqlValue as V;
        let t = ctx.table("ud_many")?;
        let rows = t.query().fetch(ctx).await?;
        t.query()
            .update(ctx, &[("tag", V::String("b".into()))])
            .await?;
        for i in 1..=rows.len() {
            let id = V::I64(i64::try_from(i).unwrap());
            let (a, b) = (V::String("a".into()), V::String("b".into()));
            ctx.undo()?.update("ud_many", "id", id, "tag", a, b).await?;
        }
        Ok(batch.done())
    }
}

/// The typed cells of [`UndoTypesV1`], one per type a step writes:
/// `(column, ty, a, b)`. `b` holds what a backend stores differently:
/// trailing zeros, nanoseconds, key order.
fn undo_type_cells() -> Vec<(&'static str, &'static str, SqlValue, SqlValue)> {
    use crate::core::SqlValue as V;
    let dec = |s: &str| V::Decimal(s.parse().unwrap());
    let ts = |n: u32| {
        V::DateTime(
            NaiveDate::from_ymd_opt(2026, 1, 2)
                .unwrap()
                .and_hms_nano_opt(3, 4, 5, n)
                .unwrap()
                .and_utc(),
        )
    };
    let tm = |n: u32| V::Time(chrono::NaiveTime::from_hms_nano_opt(6, 7, 8, n).unwrap());
    let day = |d: u32| V::Date(NaiveDate::from_ymd_opt(2026, 3, d).unwrap());
    vec![
        ("c_i16", "i16", V::I16(-3), V::I16(4)),
        ("c_i32", "i32", V::I32(-30), V::I32(40)),
        ("c_i64", "i64", V::I64(-300), V::I64(400)),
        ("c_f32", "f32", V::F32(1.1), V::F32(2.2)),
        ("c_f64", "f64", V::F64(0.1), V::F64(0.3)),
        ("c_bool", "bool", V::Bool(false), V::Bool(true)),
        (
            "c_str",
            "string",
            V::String("a".into()),
            V::String("b \u{e9}".into()),
        ),
        ("c_ts", "datetime", ts(5_000), ts(123_456_789)),
        ("c_date", "date", day(1), day(2)),
        ("c_time", "time", tm(7_000), tm(987_654_321)),
        (
            "c_uuid",
            "uuid",
            V::Uuid(uuid::Uuid::from_u128(1)),
            V::Uuid(uuid::Uuid::from_u128(2)),
        ),
        (
            "c_json",
            "json",
            V::Json(json!({"z": 1, "a": [1, 2]})),
            V::Json(json!({"b": {"y": 1, "x": 2}, "a": 1})),
        ),
        ("c_dec", "decimal", dec("7.10"), dec("1030.03")),
        ("c_dec2", "decimal", dec("2"), dec("100.50")),
        (
            "c_bin",
            "binary",
            V::Binary(vec![0, 1]),
            V::Binary(vec![0, 255, 16]),
        ),
    ]
}

/// Inserts row 1 (NULLs) and rows 2 and 3 (`a`), then sets rows 1 and 2
/// to `b` per cell, capturing undo for each change.
#[crate::data_step(app = "steps", id = "undo_types_v1")]
impl UndoTypesV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        use crate::core::SqlValue as V;
        let t = ctx.table("ut_t")?;
        let cells = undo_type_cells();
        t.insert(ctx, &[("id", V::I64(1))]).await?;
        for id in [2_i64, 3] {
            let mut row = vec![("id", V::I64(id))];
            row.extend(cells.iter().map(|(c, _, a, _)| (*c, a.clone())));
            t.insert(ctx, &row).await?;
        }
        for (id, old) in [(1_i64, None), (2, Some(()))] {
            for (c, _, a, b) in &cells {
                t.query()
                    .filter_eq("id", V::I64(id))
                    .update(ctx, &[(*c, b.clone())])
                    .await?;
                let was = old.map_or(V::Null, |()| a.clone());
                ctx.undo()?
                    .update("ut_t", "id", V::I64(id), c, was, b.clone())
                    .await?;
            }
        }
        Ok(batch.done())
    }
}

/// Never moves its cursor: the runner must refuse the second batch.
#[crate::data_step(app = "steps", id = "stall_v1")]
impl StallV1 {
    async fn up(_ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        Ok(batch.advance_to(Some(SqlValue::I64(1))))
    }
}

/// Takes 1.5 s: longer than a test heartbeat interval.
#[crate::data_step(app = "steps", id = "slow_v1")]
impl SlowV1 {
    async fn up(_ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        Ok(batch.done())
    }
}

fn ed_user() -> Value {
    json!({"op": "create_table", "v": 1, "table": {"name": "ed_user", "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"column": "street", "ty": "string", "max_length": 40, "nullable": true}]}})
}

/// `0001` creates `ed_user` and `n` rows go in, ids `1..=n` (or `ids`).
async fn ed_project(pool: &Pool, ids: &[i64]) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(&dir, "0001_user", &vs("0001_user", &[], json!([ed_user()])));
    migrate(pool, &dir, &opts()).await.unwrap();
    for chunk in ids.chunks(500) {
        let values: Vec<String> = chunk.iter().map(|i| format!("({i}, 's{i}')")).collect();
        raw_execute_pool(
            &format!(
                "INSERT INTO ed_user (id, street) VALUES {}",
                values.join(", ")
            ),
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
    }
    (root, dir)
}

/// Example D's expand, backfill and contract files (2.5).
fn example_d(dir: &Path, size: u64) {
    let address = json!({"op": "create_table", "v": 1, "table": {"name": "ed_address",
        "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false},
            {"column": "user_id", "ty": "i64", "nullable": false},
            {"column": "street", "ty": "string", "max_length": 40, "nullable": true}]},
        "indexes": [{"name": "ed_address_user_key", "columns": ["user_id"], "unique": true}]});
    put(
        dir,
        "0002_address",
        &vs("0002_address", &["0001_user"], json!([address])),
    );
    let backfill = json!({"op": "data_rust", "v": 1, "id": "move_address_v1",
        "tables": {"read": ["ed_user"], "write": ["ed_address"]},
        "batch": {"table": "ed_user", "key": "id", "size": size},
        "down": {"noop": "the reverse of 0002 drops the table"},
        "allow": [{"code": "MV2-E028", "reason": "test"}]});
    put(
        dir,
        "0003_backfill",
        &vs("0003_backfill", &["0002_address"], json!([backfill])),
    );
    let drop = json!({"op": "drop_column", "v": 1, "table": "ed_user", "column": "street",
        "was": {"column": "street", "ty": "string", "max_length": 40, "nullable": true}});
    put(
        dir,
        "0004_contract",
        &vs("0004_contract", &["0003_backfill"], json!([drop])),
    );
}

const ED_ROWS: i64 = 50_000;

/// Example D with 50k rows, killed at `crash`, then resumed: `applied`,
/// every row moved exactly once.
async fn example_d_with(b: B, crash: Crash, dies: bool) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=ED_ROWS).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    example_d(&dir, 2000);
    let crashing = Options {
        crash: Some(crash),
        ..Options::default()
    };
    let first = migrate(pool, &dir, &crashing).await;
    assert_eq!(first.is_err(), dies, "{crash:?}: {first:?}");
    if dies {
        migrate(pool, &dir, &opts())
            .await
            .unwrap_or_else(|e| panic!("{crash:?}: resume: {e}"));
    }
    let states: Vec<RowState> = rows(pool).await.into_iter().map(|r| r.1).collect();
    assert!(
        states.iter().all(|s| *s == RowState::Applied),
        "{crash:?}: {states:?}"
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_address").await,
        ED_ROWS,
        "{crash:?}"
    );
    assert_eq!(
        count(pool, "SELECT COUNT(DISTINCT user_id) FROM ed_address").await,
        ED_ROWS,
        "{crash:?}"
    );
    assert_eq!(
        columns(pool, "ed_user").await,
        ["id"],
        "{crash:?}: contract ran"
    );
}

/// Killed before each unit of Example D.
async fn example_d_unit_kills(b: B) {
    for n in 0..3 {
        example_d_with(b, Crash::BeforeUnit(n), true).await;
    }
}

/// Killed in the middle of a batch: first, middle and last.
async fn example_d_mid_batch_kills(b: B) {
    for n in [0, 12, 24] {
        example_d_with(b, Crash::MidBatch(n), true).await;
    }
}

/// The commit of a batch lands but its answer is lost: the run reads the
/// progress and goes on without redoing it.
async fn example_d_lost_acks(b: B) {
    for n in [0, 12, 24] {
        example_d_with(b, Crash::LostAck(n), false).await;
    }
}

fn batched_sql(size: u64) -> Value {
    json!({"op": "data_sql", "v": 1, "id": "mark_v1",
        "tables": {"read": ["ed_user"], "write": ["ed_user.street"]},
        "up": {"any": "UPDATE {{t:ed_user}} SET {{c:street}} = {{?}} WHERE {{batch_range}}"},
        "binds": [{"ty": "string", "value": "moved"}],
        "batch": {"table": "ed_user", "key": "id", "size": size},
        "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]})
}

async fn batch_events(pool: &Pool, mig: &str) -> usize {
    Ledger::default_names()
        .event_kinds(pool, ("steps", mig))
        .await
        .unwrap()
        .iter()
        .filter(|k| *k == "batch")
        .count()
}

/// Keys 1 and 1e9 take 2 batches: boundaries come from the keys, not a
/// MIN..MAX range.
async fn sparse_keys_take_two_batches(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = ed_project(pool, &[1, 1_000_000_000]).await;
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([batched_sql(1)])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(batch_events(pool, "0002_mark").await, 2);
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        2
    );
}

/// Walks `cw_t` by its string key in the database's order, marking rows.
#[crate::data_step(app = "steps", id = "code_walk_v1")]
impl CodeWalkV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        use crate::core::SqlValue as V;
        let t = ctx.table("cw_t")?;
        let mut q = t.query().order_by("code", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("code", lo.clone());
        }
        let rows = q
            .limit(i64::try_from(batch.size()).unwrap_or(i64::MAX))
            .fetch(ctx)
            .await?;
        for r in &rows {
            t.query()
                .filter_eq("code", r.key("code").unwrap())
                .update(ctx, &[("seen", V::I64(1))])
                .await?;
        }
        Ok(batch.advance_to(rows.last().and_then(|r| r.key("code"))))
    }
}

/// A string key advances by the database's collation, not byte order:
/// `a` then `B` moves up under a case-insensitive or linguistic order.
async fn a_string_key_advances_by_collation(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let table = json!({"op": "create_table", "v": 1, "table": {"name": "cw_t", "scope": "tenant",
        "fields": [{"column": "code", "ty": "string", "max_length": 20, "primary_key": true,
                    "nullable": false},
                   {"column": "seen", "ty": "i64", "nullable": true}]}});
    put(&dir, "0001_cw", &vs("0001_cw", &[], json!([table])));
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO cw_t (code) VALUES ('a'), ('B'), ('c'), ('D')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let walk = json!({"op": "data_rust", "v": 1, "id": "code_walk_v1",
        "tables": {"read": ["cw_t"], "write": ["cw_t.seen"]},
        "batch": {"table": "cw_t", "key": "code", "size": 1},
        "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]});
    put(
        &dir,
        "0002_walk",
        &vs("0002_walk", &["0001_cw"], json!([walk])),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM cw_t WHERE seen = 1").await,
        4,
        "{b:?}"
    );
}

/// A uuid key walks every row, stored as the ORM stores it (SQLite: a blob).
async fn a_uuid_key_walks_every_row(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let table = json!({"op": "create_table", "v": 1, "table": {"name": "uw_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "uuid", "primary_key": true, "nullable": false},
                   {"column": "seen", "ty": "i64", "nullable": true}]}});
    put(&dir, "0001_uw", &vs("0001_uw", &[], json!([table])));
    migrate(pool, &dir, &opts()).await.unwrap();
    let insert = format!(
        "INSERT INTO uw_t (id) VALUES ({})",
        pool.dialect().placeholder(1)
    );
    for n in 1..=3_u128 {
        let id = SqlValue::Uuid(uuid::Uuid::from_u128(n << 64 | n));
        raw_execute_pool(&insert, vec![id], pool).await.unwrap();
    }
    let walk = json!({"op": "data_sql", "v": 1, "id": "uuid_walk_v1",
        "tables": {"read": ["uw_t"], "write": ["uw_t.seen"]},
        "up": {"any": "UPDATE {{t:uw_t}} SET {{c:seen}} = 1 WHERE {{batch_range}}"},
        "batch": {"table": "uw_t", "key": "id", "size": 1},
        "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]});
    put(
        &dir,
        "0002_walk",
        &vs("0002_walk", &["0001_uw"], json!([walk])),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM uw_t WHERE seen = 1").await,
        3,
        "{b:?}"
    );
}

/// A step whose cursor does not advance is refused.
async fn a_batch_must_advance(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = ed_project(pool, &[1, 2, 3]).await;
    let stall = json!({"op": "data_rust", "v": 1, "id": "stall_v1",
        "tables": {"read": ["ed_user"]}, "batch": {"table": "ed_user", "key": "id", "size": 1},
        "down": {"noop": "test"}});
    put(
        &dir,
        "0002_stall",
        &vs("0002_stall", &["0001_user"], json!([stall])),
    );
    let e = migrate(pool, &dir, &opts()).await.expect_err("refused");
    assert!(e.to_string().contains("must advance"), "{e}");
}

/// `--max-duration` stops cleanly between batches; the next run resumes.
async fn max_duration_stops_between_batches(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=30).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([batched_sql(10)])),
    );
    let brief = Options {
        max_duration: Some(Duration::ZERO),
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &brief).await.unwrap();
    assert!(rep.stopped.is_some(), "{rep:?}");
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        10
    );
    assert_eq!(rows(pool).await.last().unwrap().1, RowState::Failed);
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_mark"]
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        30
    );
    assert_eq!(batch_events(pool, "0002_mark").await, 3);
}

/// `max_batches_per_run` stops a CLI run; boot runs every batch, so it never
/// serves a half-done move.
async fn max_batches_per_run_binds_the_cli_only(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=30).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    let mut capped = batched_sql(10);
    capped["batch"]["max_batches_per_run"] = json!(1);
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([capped])),
    );
    let cli = Options {
        per_run_limits: true,
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &cli).await.unwrap();
    assert!(rep.stopped.is_some(), "{rep:?}");
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        10
    );
    let boot = migrate(pool, &dir, &Options::default()).await.unwrap();
    assert!(boot.stopped.is_none(), "{boot:?}");
    assert_eq!(boot.applied, ["0002_mark"]);
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        30
    );
}

/// A lost commit answer on an unbatched unit (schema or data) whose ledger
/// advance landed is done: the run goes on, never an error, never a redo.
async fn a_lost_unit_ack_counts_as_done(b: B) {
    for unit in 0..2 {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let (_root, dir) = ed_project(pool, &[1, 2, 3]).await;
        let other = json!({"op": "create_table", "v": 1, "table": {"name": "ed_other",
            "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
        let mark = json!({"op": "data_sql", "v": 1, "id": "mark_v1",
            "tables": {"read": ["ed_user"], "write": ["ed_user.street"]},
            "up": {"any": "UPDATE {{t:ed_user}} SET {{c:street}} = {{?}}"},
            "binds": [{"ty": "string", "value": "moved"}],
            "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]});
        put(
            &dir,
            "0002_mark",
            &vs("0002_mark", &["0001_user"], json!([other, mark])),
        );
        let lost = Options {
            crash: Some(Crash::LostUnitAck(unit)),
            ..Options::default()
        };
        let rep = migrate(pool, &dir, &lost).await;
        assert_eq!(rep.unwrap().applied, ["0002_mark"], "{b:?} unit {unit}");
        assert_eq!(
            count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
            3
        );
        assert_eq!(rows(pool).await.last().unwrap().1, RowState::Applied);
    }
}

/// `url` logged in as `user` / `pass`.
fn as_user(url: &str, user: &str, pass: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap();
    let (_, host) = rest.split_once('@').unwrap();
    format!("{scheme}://{user}:{pass}@{host}")
}

/// Another session holds `rv_author` open for `ms`: PG a snapshot (a
/// `CONCURRENTLY` build waits on it), MySQL a metadata lock (an `ALTER`
/// waits on it). Returns once it holds it.
async fn hold_author(b: B, url: &str, ms: u64) -> tokio::task::JoinHandle<()> {
    let (held_tx, held) = oneshot::channel();
    let url = url.to_owned();
    let task = tokio::spawn(async move {
        let holder = Pool::connect(&url).await.unwrap();
        let mut conn = holder.acquire().await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        if b == B::Pg {
            sql::raw_execute_tx(
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
                Vec::new(),
                &mut tx,
            )
            .await
            .unwrap();
        }
        let _: Vec<(i64,)> =
            sql::raw_query_tx("SELECT COUNT(*) FROM rv_author", Vec::new(), &mut tx)
                .await
                .unwrap();
        held_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(ms)).await;
        tx.rollback().await.unwrap();
        drop(conn);
        holder.close().await;
    });
    held.await.unwrap();
    task
}

fn author_index(name: &str) -> Value {
    json!([{"op": "add_index", "v": 1, "table": "rv_author", "name": name, "columns": ["name"]}])
}

async fn ledger_row(pool: &Pool, id: &str) -> super::super::ledger::Row {
    Ledger::default_names()
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
}

/// A client killed while its DDL waits (PG `CONCURRENTLY`, MySQL `ALTER` in
/// a metadata-lock wait) leaves the DDL running server-side. Resume, as a
/// dedicated non-superuser migrate role, ends its own recorded session
/// first, then probes: PG drops the invalid index and rebuilds it. A
/// session of another role needs the grant: refused with its name and the
/// ledger untouched, then reaped once granted (14 item 2).
async fn a_dead_ddl_session_is_reaped_with_the_migrate_roles_rights(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let admin = &db.pool;
    let tag = format!("mv2r{}", process::id());
    let (g, ra, rb) = (format!("{tag}_g"), format!("{tag}_a"), format!("{tag}_b"));
    let dbname = db.url.rsplit('/').next().unwrap().to_owned();
    let setup = match b {
        B::Pg => vec![
            format!("CREATE ROLE {g} NOLOGIN"),
            format!("CREATE ROLE {ra} LOGIN PASSWORD 'pw' IN ROLE {g}"),
            format!("CREATE ROLE {rb} LOGIN PASSWORD 'pw' IN ROLE {g}"),
            format!("GRANT CREATE, USAGE ON SCHEMA public TO {g}"),
        ],
        _ => vec![
            format!("CREATE USER {ra} IDENTIFIED BY 'pw'"),
            format!("CREATE USER {rb} IDENTIFIED BY 'pw'"),
            format!("GRANT ALL ON `{dbname}`.* TO {ra}"),
            format!("GRANT ALL ON `{dbname}`.* TO {rb}"),
        ],
    };
    for sql in setup {
        raw_execute_pool(&sql, Vec::new(), admin).await.unwrap();
    }
    let pool_a = Pool::connect(&as_user(&db.url, &ra, "pw")).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    migrate(&pool_a, &dir, &opts()).await.unwrap();
    if b == B::Pg {
        // One owner for both login roles: either may build indexes.
        raw_execute_pool(&format!("REASSIGN OWNED BY {ra} TO {g}"), Vec::new(), admin)
            .await
            .unwrap();
    }
    let left_running = Options {
        crash: Some(Crash::DdlLeftRunning(0)),
        ..Options::default()
    };
    // Its own session: no grant needed.
    put(
        &dir,
        "0002_ix",
        &v2("0002_ix", &["0001_author"], author_index("rv_a_ix")),
    );
    let holder = hold_author(b, &db.url, 3000).await;
    migrate(&pool_a, &dir, &left_running)
        .await
        .expect_err("killed");
    assert!(ledger_row(admin, "0002_ix").await.session.is_some());
    assert_eq!(
        migrate(&pool_a, &dir, &opts()).await.unwrap().applied,
        ["0002_ix"]
    );
    holder.await.unwrap();
    let live = catalog::read_table(admin, "rv_author")
        .await
        .unwrap()
        .unwrap();
    let ix = live.indexes.iter().find(|i| i.name == "rv_a_ix").unwrap();
    assert!(ix.valid, "rebuilt valid");
    // Another role's session: refused with the grant, the ledger untouched.
    put(
        &dir,
        "0003_ix",
        &v2("0003_ix", &["0002_ix"], author_index("rv_b_ix")),
    );
    let holder = hold_author(b, &db.url, 4000).await;
    migrate(&pool_a, &dir, &left_running)
        .await
        .expect_err("killed");
    let before = ledger_row(admin, "0003_ix").await;
    let pool_b = Pool::connect(&as_user(&db.url, &rb, "pw")).await.unwrap();
    let e = migrate(&pool_b, &dir, &opts())
        .await
        .expect_err("no rights");
    let grant = if b == B::Pg {
        "pg_signal_backend"
    } else {
        "CONNECTION_ADMIN"
    };
    assert!(e.to_string().contains(grant), "{e}");
    let after = ledger_row(admin, "0003_ix").await;
    assert_eq!(
        (
            after.pos,
            after.started_unit,
            after.ddl_session().unwrap(),
            &after.run_id
        ),
        (
            before.pos,
            before.started_unit,
            before.ddl_session().unwrap(),
            &before.run_id
        )
    );
    pool_b.close().await;
    let grant_sql = match b {
        B::Pg => format!("GRANT pg_signal_backend, pg_read_all_stats TO {rb}"),
        _ => format!("GRANT CONNECTION_ADMIN, PROCESS ON *.* TO {rb}"),
    };
    raw_execute_pool(&grant_sql, Vec::new(), admin)
        .await
        .unwrap();
    let pool_b = Pool::connect(&as_user(&db.url, &rb, "pw")).await.unwrap();
    assert_eq!(
        migrate(&pool_b, &dir, &opts()).await.unwrap().applied,
        ["0003_ix"]
    );
    holder.await.unwrap();
    pool_a.close().await;
    pool_b.close().await;
    let cleanup = match b {
        B::Pg => vec![
            format!("REASSIGN OWNED BY {g}, {ra}, {rb} TO CURRENT_USER"),
            format!("DROP OWNED BY {g}, {ra}, {rb}"),
            format!("DROP ROLE {rb}"),
            format!("DROP ROLE {ra}"),
            format!("DROP ROLE {g}"),
        ],
        _ => vec![format!("DROP USER {ra}, {rb}")],
    };
    for sql in cleanup {
        raw_execute_pool(&sql, Vec::new(), admin).await.unwrap();
    }
}

/// A `VALIDATE` cut off by a kill leaves the constraint `NOT VALID`: resume
/// runs it again (6.5).
async fn a_cut_off_validate_runs_again(b: B) {
    if b != B::Pg {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    let check = json!([{"op": "add_check", "v": 1, "table": "rv_author",
        "name": "rv_author_name_ck", "expr": "name <> ''"}]);
    put(&dir, "0002_ck", &v2("0002_ck", &["0001_author"], check));
    let crashing = Options {
        crash: Some(Crash::AfterStart(1)),
        ..Options::default()
    };
    let e = migrate(pool, &dir, &crashing).await.expect_err("cut off");
    assert!(e.to_string().contains("test crash"), "{e}");
    let live = catalog::read_table(pool, "rv_author")
        .await
        .unwrap()
        .unwrap();
    assert!(live.checks.iter().any(|c| !c.validated), "{live:?}");
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_ck"]
    );
    let live = catalog::read_table(pool, "rv_author")
        .await
        .unwrap()
        .unwrap();
    assert!(live.checks.iter().all(|c| c.validated), "{live:?}");
}

/// A cut-off unit whose catalog is neither done nor repairable is refused
/// with the property diff, and the ledger is not touched (6.5).
async fn any_other_partial_is_refused_and_the_ledger_untouched(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    put(
        &dir,
        "0002_ix",
        &v2("0002_ix", &["0001_author"], raw_index()),
    );
    let crashing = Options {
        crash: Some(Crash::AfterStart(1)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("cut off");
    // Someone built the index on the wrong column.
    raw_execute_pool("CREATE INDEX rv_raw_ix ON rv_author (id)", Vec::new(), pool)
        .await
        .unwrap();
    let before = ledger_row(pool, "0002_ix").await;
    let e = migrate(pool, &dir, &opts()).await.expect_err("half way");
    assert!(
        e.to_string().contains("half way") && e.to_string().contains("rv_raw_ix"),
        "{e}"
    );
    let after = ledger_row(pool, "0002_ix").await;
    assert_eq!(
        (
            after.pos,
            after.started_unit,
            after.state,
            &after.run_id,
            &after.error_class
        ),
        (
            before.pos,
            before.started_unit,
            before.state,
            &before.run_id,
            &before.error_class
        )
    );
}

/// A boot waiter exits when the lock holder's heartbeat is stale while it
/// holds the lock, and waits on while the heartbeat is fresh (6.11).
async fn a_waiter_exits_when_the_holders_heartbeat_is_stale(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    // A crashed run leaves a row; then another holder takes the lock.
    let crashing = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("crashed");
    let set = |when: String| {
        let sql = format!(
            "UPDATE {} SET state = 'running', heartbeat_at = {when} WHERE id = '0002_bio'",
            Ledger::default_names().table
        );
        async move { raw_execute_pool(&sql, Vec::new(), pool).await.unwrap() }
    };
    let waiting = Options {
        stale_after: Some(Duration::from_secs(60)),
        ..Options::default()
    };
    for stale in [true, false] {
        if stale {
            set("'2000-01-01 00:00:00'".to_owned()).await;
        } else {
            set(pool.dialect().utc_now_sql().to_string()).await;
        }
        let (held_tx, held) = oneshot::channel::<()>();
        let (go_tx, go) = oneshot::channel::<()>();
        let hpool = Pool::connect(&db.url).await.unwrap();
        let holder = tokio::spawn(async move {
            migrate::with_migrate_lock_held_v2(&hpool, &LockScope::Session, || async move {
                held_tx.send(()).unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(20), go).await;
                Ok(())
            })
            .await
            .unwrap();
            hpool.close().await;
        });
        held.await.unwrap();
        let wait =
            migrate::with_lock_timeout(Duration::from_secs(15), migrate(pool, &dir, &waiting));
        if stale {
            let e = wait.await.expect_err("gave up");
            assert!(e.to_string().contains("looks hung"), "{e}");
            go_tx.send(()).unwrap();
        } else {
            // Fresh: it waits, then runs once the holder lets go.
            let release = async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                go_tx.send(()).unwrap();
            };
            let (r, ()) = tokio::join!(wait, release);
            assert_eq!(r.unwrap().applied, ["0002_bio"]);
        }
        holder.await.unwrap();
    }
}

/// SQLite: a hung holder (paused, say) that keeps the write lock and a
/// stale heartbeat stops a boot waiter: a held write lock alone is no
/// sign of life.
async fn a_hung_sqlite_holder_with_the_write_lock_stops_the_waiter(b: B) {
    #[cfg(feature = "sqlite")]
    if b == B::Lite {
        hung_sqlite_holder(b).await;
    }
    #[cfg(not(feature = "sqlite"))]
    let _ = b;
}

#[cfg(feature = "sqlite")]
async fn hung_sqlite_holder(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let crashing = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("crashed");
    raw_execute_pool(
        &format!(
            "UPDATE {} SET state = 'running', heartbeat_at = '2000-01-01 00:00:00' \
             WHERE id = '0002_bio'",
            Ledger::default_names().table
        ),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let (held_tx, held) = oneshot::channel::<()>();
    let (go_tx, go) = oneshot::channel::<()>();
    let hpool = Pool::connect(&db.url).await.unwrap();
    let url = db.url.clone();
    let holder = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(&hpool, &LockScope::Session, || async move {
            use crate::sql::sqlx::Connection as _;
            let mut unit = SqliteConnection::connect(&url).await.unwrap();
            crate::sql::sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut unit)
                .await
                .unwrap();
            held_tx.send(()).unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(30), go).await;
            drop(unit);
            Ok(())
        })
        .await
        .unwrap();
        hpool.close().await;
    });
    held.await.unwrap();
    let waiting = Options {
        stale_after: Some(Duration::from_secs(2)),
        ..Options::default()
    };
    let r = tokio::time::timeout(Duration::from_secs(20), migrate(pool, &dir, &waiting)).await;
    let _ = go_tx.send(());
    holder.await.unwrap();
    let e = r
        .expect("the waiter must not wait forever")
        .expect_err("gave up");
    assert!(e.to_string().contains("looks hung"), "{e}");
}

/// The lock's own connection is killed mid-move: another runner takes the
/// lock and the row, and fencing stops the first run at its next batch.
/// Every row moves once.
async fn a_killed_lock_backend_stops_the_run_by_fencing(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let ids: Vec<i64> = (1..=30).collect();
    let (_root, dir) = ed_project(&db.pool, &ids).await;
    let mut slow = batched_sql(1);
    slow["batch"]["sleep_ms"] = json!(150);
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([slow])),
    );
    let a_pool = Pool::connect(&db.url).await.unwrap();
    let da = dir.clone();
    let a = tokio::spawn(async move { migrate(&a_pool, &da, &Options::default()).await });
    while batch_events(&db.pool, "0002_mark").await < 3 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lock_backend = match b {
        B::Pg => {
            "SELECT pg_terminate_backend(pid) FROM pg_locks \
             WHERE locktype = 'advisory' AND granted AND pid <> pg_backend_pid() \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"
        }
        _ => {
            "SELECT CAST(t.PROCESSLIST_ID AS SIGNED) FROM performance_schema.metadata_locks m \
             JOIN performance_schema.threads t ON t.THREAD_ID = m.OWNER_THREAD_ID \
             WHERE m.OBJECT_TYPE = 'USER LEVEL LOCK' AND m.LOCK_STATUS = 'GRANTED' \
             AND t.PROCESSLIST_DB = DATABASE()"
        }
    };
    if b == B::Pg {
        raw_execute_pool(lock_backend, Vec::new(), &db.pool)
            .await
            .unwrap();
    } else {
        let ids: Vec<(i64,)> = sql::raw_query_pool(lock_backend, Vec::new(), &db.pool)
            .await
            .unwrap();
        assert_eq!(ids.len(), 1, "{ids:?}");
        raw_execute_pool(&format!("KILL {}", ids[0].0), Vec::new(), &db.pool)
            .await
            .unwrap();
    }
    let rep = migrate(&db.pool, &dir, &Options::default()).await.unwrap();
    assert_eq!(rep.applied, ["0002_mark"]);
    let e = a.await.unwrap().expect_err("fenced");
    assert!(e.to_string().contains("lock lost"), "{e}");
    assert_eq!(
        count(
            &db.pool,
            "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'"
        )
        .await,
        30
    );
    assert_eq!(batch_events(&db.pool, "0002_mark").await, 30);
}

/// The lock's session outlasts its 2 s checks on MySQL (`wait_timeout`)
/// but not a silent client by much, and a lock lost mid-run stops its
/// holder at once, with no second run needed.
async fn a_lost_lock_stops_its_holder(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let ids: Vec<i64> = (1..=60).collect();
    let (_root, dir) = ed_project(&db.pool, &ids).await;
    let mut slow = batched_sql(1);
    slow["batch"]["sleep_ms"] = json!(150);
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([slow])),
    );
    let a_pool = Pool::connect(&db.url).await.unwrap();
    let da = dir.clone();
    let a = tokio::spawn(async move { migrate(&a_pool, &da, &Options::default()).await });
    while batch_events(&db.pool, "0002_mark").await < 3 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if b == B::Pg {
        raw_execute_pool(
            "SELECT pg_terminate_backend(pid) FROM pg_locks \
             WHERE locktype = 'advisory' AND granted AND pid <> pg_backend_pid() \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            Vec::new(),
            &db.pool,
        )
        .await
        .unwrap();
    } else {
        let holder: Vec<(i64, String)> = sql::raw_query_pool(
            "SELECT CAST(t.PROCESSLIST_ID AS SIGNED), CAST(v.VARIABLE_VALUE AS CHAR) \
             FROM performance_schema.metadata_locks m \
             JOIN performance_schema.threads t ON t.THREAD_ID = m.OWNER_THREAD_ID \
             JOIN performance_schema.variables_by_thread v ON v.THREAD_ID = t.THREAD_ID \
             WHERE m.OBJECT_TYPE = 'USER LEVEL LOCK' AND m.LOCK_STATUS = 'GRANTED' \
             AND t.PROCESSLIST_DB = DATABASE() \
             AND v.VARIABLE_NAME = 'wait_timeout'",
            Vec::new(),
            &db.pool,
        )
        .await
        .unwrap();
        assert_eq!(holder.len(), 1, "{holder:?}");
        let idle = holder[0].1.parse::<u64>().unwrap();
        assert!(
            (30..=300).contains(&idle),
            "the lock session must outlast its checks and free a dead client's lock: {holder:?}"
        );
        raw_execute_pool(&format!("KILL {}", holder[0].0), Vec::new(), &db.pool)
            .await
            .unwrap();
    }
    let e = a.await.unwrap().expect_err("a lost lock stops the run");
    assert!(e.to_string().contains("lock lost"), "{e}");
    assert!(
        batch_events(&db.pool, "0002_mark").await < 60,
        "ran on unlocked"
    );
}

/// A gone thread of another login is gone to a login that sees every
/// thread (PROCESS): no rights refusal, so resume is not stuck.
async fn a_gone_thread_of_another_login_is_gone(b: B) {
    if b != B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let (server_uuid, server_started): (String, i64) = sql::raw_query_pool(
        "SELECT @@server_uuid, CAST(UNIX_TIMESTAMP() - VARIABLE_VALUE AS SIGNED) \
         FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'",
        Vec::new(),
        &db.pool,
    )
    .await
    .unwrap()
    .remove(0);
    let gone = Session::Mysql {
        id: 4_000_000_000,
        server_uuid,
        server_started,
        user: "some_old_tenant_login".to_owned(),
        statement: "ALTER TABLE t ADD COLUMN c INT".to_owned(),
    };
    let r = session::reap(&db.pool, &gone, Duration::from_secs(1), false).await;
    assert!(
        matches!(r, Ok(super::super::session::Reaped::Gone)),
        "{r:?}"
    );
}

/// A cut-off reverse unit refuses `--resume-forward` naming the v2 verb
/// that settles it.
async fn a_cut_reverse_unit_names_dbmigrate_down(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    put(
        &dir,
        "0002_ix",
        &v2("0002_ix", &["0001_author"], raw_index()),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    let cut = Options {
        crash: Some(Crash::AfterStart(0)),
        ..opts()
    };
    downgrade(pool, &dir, 1, &cut).await.expect_err("cut off");
    let again = Options {
        resume_forward: true,
        ..opts()
    };
    let e = migrate(pool, &dir, &again).await.expect_err("refused");
    let msg = e.to_string();
    assert!(msg.contains("`manage dbmigrate down`"), "{b:?}: {msg}");
    assert!(!msg.contains("`downgrade`"), "{b:?}: {msg}");
}

/// Session settings of the pool's connections, one line each.
async fn pool_sessions(pool: &Pool, n: usize) -> Vec<String> {
    let sql = match pool.dialect().kind() {
        DialectKind::Postgres => {
            "SELECT current_setting('lock_timeout') || ',' || current_setting('statement_timeout') \
             || ',' || current_setting('search_path') || ',' \
             || current_setting('client_connection_check_interval')"
        }
        DialectKind::Mysql => {
            "SELECT CONCAT(@@session.innodb_lock_wait_timeout, ',', @@session.lock_wait_timeout, \
             ',', @@session.max_execution_time, ',', @@session.sql_mode)"
        }
        _ => "SELECT CAST(timeout AS TEXT) FROM pragma_busy_timeout()",
    };
    let mut conns = Vec::new();
    for _ in 0..n {
        conns.push(pool.acquire().await.unwrap());
    }
    let mut out = Vec::new();
    for mut c in conns {
        let mut tx = c.begin().await.unwrap();
        let r: Vec<(String,)> = sql::raw_query_tx(sql, Vec::new(), &mut tx).await.unwrap();
        tx.rollback().await.unwrap();
        out.push(r[0].0.clone());
    }
    out.sort();
    out
}

/// After a run with data, DDL and autocommit units, every pooled connection
/// keeps its session settings (12): units run on connections closed after them.
async fn pool_session_state_is_unchanged_after_migrate(b: B) {
    let Some(db) = fresh(b).await else { return };
    // A pool of two: every connection the run could have touched is checked.
    let pool: Pool = match b {
        #[cfg(feature = "postgres")]
        B::Pg => crate::sql::PgPoolOptions::new()
            .max_connections(2)
            .connect(&db.url)
            .await
            .unwrap()
            .into(),
        #[cfg(feature = "mysql")]
        B::My => crate::sql::MySqlPoolOptions::new()
            .max_connections(2)
            .connect(&db.url)
            .await
            .unwrap()
            .into(),
        #[cfg(feature = "sqlite")]
        _ => crate::sql::SqlitePoolOptions::new()
            .max_connections(2)
            .connect(&db.url)
            .await
            .unwrap()
            .into(),
        #[cfg(not(feature = "sqlite"))]
        _ => unreachable!("the sqlite case runs only with the sqlite feature"),
    };
    let before = pool_sessions(&pool, 2).await;
    let ids: Vec<i64> = (1..=5).collect();
    let (_root, dir) = ed_project(&pool, &ids).await;
    let ix = json!({"op": "add_index", "v": 1, "table": "ed_user", "name": "ed_user_street_ix",
        "columns": ["street"]});
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([batched_sql(2), ix])),
    );
    let quick = Options {
        data_statement_timeout: Some(Duration::from_secs(30)),
        ..Options::default()
    };
    assert_eq!(
        migrate::with_table_lock_timeout(lock_secs(2), migrate(&pool, &dir, &quick))
            .await
            .unwrap()
            .applied,
        ["0002_mark"]
    );
    assert_eq!(pool_sessions(&pool, 2).await, before);
    pool.close().await;
}

/// A batched op over a table above the row threshold warns `MV2-W011` in
/// the run, and online `check` warns too (PG stats raised to 2M rows).
async fn a_long_move_warns_w011(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=30).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    match b {
        B::Pg => raw_execute_pool("ANALYZE ed_user", Vec::new(), pool)
            .await
            .unwrap(),
        B::My => raw_execute_pool("ANALYZE TABLE ed_user", Vec::new(), pool)
            .await
            .unwrap(),
        B::Lite => 0,
    };
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([batched_sql(10)])),
    );
    if b == B::Pg {
        raw_execute_pool(
            "UPDATE pg_class SET reltuples = 2000000 WHERE relname = 'ed_user'",
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
        let found = check::check(&dir, &[Backend::Postgres], None, Some(pool))
            .await
            .unwrap();
        assert!(
            found.iter().any(|f| f.msg.contains("MV2-W011")),
            "{found:#?}"
        );
        raw_execute_pool("ANALYZE ed_user", Vec::new(), pool)
            .await
            .unwrap();
    }
    let low = Options {
        long_move_rows: Some(10),
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &low).await.unwrap();
    assert!(
        rep.warnings.iter().any(|w| w.contains("MV2-W011")),
        "{rep:?}"
    );
}

/// The ledger heartbeat as the database stores it.
async fn heartbeat(pool: &Pool, id: &str) -> String {
    let col = match pool.dialect().kind() {
        DialectKind::Postgres => "CAST(heartbeat_at AS TEXT)",
        DialectKind::Mysql => "CAST(heartbeat_at AS CHAR)",
        _ => "heartbeat_at",
    };
    let sql = format!(
        "SELECT {col} FROM {} WHERE id = '{id}'",
        Ledger::default_names().table
    );
    let r: Vec<(String,)> = sql::raw_query_pool(&sql, Vec::new(), pool).await.unwrap();
    r[0].0.clone()
}

/// A long unit keeps the holder's heartbeat fresh, so boot waiters wait on
/// it. SQLite's one writer blocks the refresh during a data unit.
async fn the_heartbeat_ticks_during_a_long_unit(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = ed_project(&db.pool, &[1]).await;
    let slow = json!({"op": "data_rust", "v": 1, "id": "slow_v1",
        "tables": {"read": ["ed_user"]}, "down": {"noop": "test"}});
    put(
        &dir,
        "0002_slow",
        &vs("0002_slow", &["0001_user"], json!([slow])),
    );
    let ticking = Options {
        heartbeat_every: Some(Duration::from_millis(200)),
        ..Options::default()
    };
    let run_pool = Pool::connect(&db.url).await.unwrap();
    let d = dir.clone();
    let run = tokio::spawn(async move { migrate(&run_pool, &d, &ticking).await });
    // Wait for the row, then watch its heartbeat move while the step sleeps.
    let mut first = None;
    for _ in 0..100 {
        if Ledger::default_names()
            .rows(&db.pool)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == "0002_slow")
        {
            first = Some(heartbeat(&db.pool, "0002_slow").await);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = first.expect("the row appears");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let later = heartbeat(&db.pool, "0002_slow").await;
    assert_ne!(first, later, "the heartbeat did not move during the unit");
    assert_eq!(run.await.unwrap().unwrap().applied, ["0002_slow"]);
}

/// Long transactional units stamp the heartbeat when they commit, not when
/// their transaction began: a boot waiter does not take the holder for hung.
async fn a_long_tx_unit_does_not_age_the_heartbeat(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let sleep = |id: &str| {
        // `own`: three units, so the heartbeat is stamped between them.
        json!({"op": "raw_sql", "v": 1, "id": id, "state": [], "tx": "own", "up": {
            "postgres": "SELECT pg_sleep(3)", "mysql": "SELECT SLEEP(3)", "sqlite": "SELECT 1"}})
    };
    put(
        &dir,
        "0001_slow",
        &v2(
            "0001_slow",
            &[],
            json!([sleep("a"), sleep("b"), sleep("c")]),
        ),
    );
    // The loop beats at the lock only: the waiter sees the units' own stamps.
    let holding = Options {
        heartbeat_every: Some(Duration::from_secs(60)),
        ..opts()
    };
    let hpool = Pool::connect(&db.url).await.unwrap();
    let d = dir.clone();
    let holder = tokio::spawn(async move {
        let r = migrate(&hpool, &d, &holding).await;
        hpool.close().await;
        r
    });
    for _ in 0..250 {
        let rows = Ledger::default_names().rows(&db.pool).await;
        if rows.is_ok_and(|r| r.iter().any(|r| r.id == "0001_slow")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let booting = Options {
        stale_after: Some(Duration::from_secs(3)),
        ..opts()
    };
    let waited = migrate(&db.pool, &dir, &booting)
        .await
        .unwrap_or_else(|e| panic!("{b:?} waiter: {e}"));
    assert!(waited.applied.is_empty(), "{waited:?}");
    let held = holder
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{b:?} holder: {e}"));
    assert_eq!(held.applied, ["0001_slow"]);
}

/// A TCP proxy to `url`'s server that stops forwarding, its sockets left
/// open, once the flag is set: a black-holed path. Returns the proxied URL.
async fn freezing_proxy(url: &str) -> (String, Arc<AtomicBool>) {
    use std::sync::atomic::Ordering::SeqCst;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    async fn pump(
        mut r: tokio::net::tcp::OwnedReadHalf,
        mut w: tokio::net::tcp::OwnedWriteHalf,
        frozen: Arc<AtomicBool>,
    ) {
        let mut buf = vec![0_u8; 16 * 1024];
        loop {
            let read = r.read(&mut buf).await;
            // Frozen: no data and no FIN either way, as on a cut path.
            if frozen.load(SeqCst) {
                return future::pending().await;
            }
            let n = match read {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            if w.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
    }
    let (head, rest) = url.split_once('@').unwrap();
    let (upstream, path) = rest.split_once('/').unwrap();
    let upstream = upstream.to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxied = format!("{head}@{}/{path}", listener.local_addr().unwrap());
    let frozen = Arc::new(AtomicBool::new(false));
    let f = frozen.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(&upstream).await else {
                continue;
            };
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            tokio::spawn(pump(cr, sw, f.clone()));
            tokio::spawn(pump(sr, cw, f.clone()));
        }
    });
    (proxied, frozen)
}

/// A lock session whose path goes silent (no reset, no answer) stops its
/// run within the check's timeout instead of waiting on TCP for hours.
async fn a_silent_lock_session_stops_the_run(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let (url, frozen) = freezing_proxy(&db.url).await;
    let pool = Pool::connect(&url).await.unwrap();
    let (held_tx, held) = oneshot::channel::<()>();
    let run = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(&pool, &LockScope::Session, || async move {
            held_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_secs(100)).await;
            Ok(())
        })
        .await
    });
    held.await.unwrap();
    frozen.store(true, atomic::Ordering::SeqCst);
    let e = tokio::time::timeout(Duration::from_secs(40), run)
        .await
        .unwrap_or_else(|_| panic!("{b:?}: a silent lock session hung the run"))
        .unwrap()
        .expect_err("a silent lock session is a lost lock");
    assert!(e.to_string().contains("lock lost"), "{b:?}: {e}");
}

/// MySQL: the server ends a lock session whose client went silent within
/// its idle limit, so the next run takes the lock instead of waiting hours.
async fn a_silent_mysql_lock_session_frees_the_lock(b: B) {
    if b != B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let (url, frozen) = freezing_proxy(&db.url).await;
    let pool = Pool::connect(&url).await.unwrap();
    let (held_tx, held) = oneshot::channel::<()>();
    let run = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(&pool, &LockScope::Session, || async move {
            held_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_secs(300)).await;
            Ok(())
        })
        .await
    });
    held.await.unwrap();
    frozen.store(true, atomic::Ordering::SeqCst);
    let since = Instant::now();
    let next = Pool::connect(&db.url).await.unwrap();
    migrate::with_lock_timeout(
        Duration::from_secs(90),
        migrate::with_migrate_lock_held_v2(&next, &LockScope::Session, || async { Ok(()) }),
    )
    .await
    .unwrap_or_else(|e| panic!("a silent client's lock was not freed: {e}"));
    assert!(
        since.elapsed() < Duration::from_secs(90),
        "{:?}",
        since.elapsed()
    );
    run.abort();
}

/// PG never ends a recorded DDL session's backend that now runs another
/// statement: behind a pooler that backend serves another client.
async fn a_pg_backend_running_something_else_is_not_reaped(b: B) {
    #[cfg(feature = "postgres")]
    if b == B::Pg {
        pg_backend_running_something_else(b).await;
    }
    #[cfg(not(feature = "postgres"))]
    let _ = b;
}

#[cfg(feature = "postgres")]
async fn pg_backend_running_something_else(b: B) {
    let Some(db) = fresh(b).await else { return };
    use crate::sql::sqlx::Connection as _;
    let mut app = crate::sql::sqlx::PgConnection::connect(&db.url)
        .await
        .unwrap();
    let (pid, backend_start): (i32, String) = crate::sql::sqlx::query_as(
        "SELECT pid, backend_start::text FROM pg_stat_activity WHERE pid = pg_backend_pid()",
    )
    .fetch_one(&mut app)
    .await
    .unwrap();
    crate::sql::sqlx::query("SELECT 1")
        .execute(&mut app)
        .await
        .unwrap();
    let s = Session::Postgres {
        pid: i64::from(pid),
        backend_start,
        statements: vec!["CREATE INDEX CONCURRENTLY rv_ix ON rv_author (name)".to_owned()],
    };
    let r = session::reap(&db.pool, &s, Duration::from_secs(2), false).await;
    assert!(
        matches!(r, Err(super::super::session::ReapError::Mismatch(..))),
        "{r:?}"
    );
    crate::sql::sqlx::query("SELECT 1")
        .execute(&mut app)
        .await
        .expect("the app's session lives");
}

/// A transaction-mode pooler (PgBouncer) between the migrator and the
/// server: its session lock would leak and re-enter, so it is refused.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_transaction_pooler_is_refused() {
    let Some(url) = matrix::live_url("PGBOUNCER_TEST_URL", "pgbouncer") else {
        return;
    };
    bounded(async {
        let pool = Pool::connect(&url).await.unwrap();
        for _ in 0..2 {
            let e =
                migrate::with_migrate_lock_held_v2(&pool, &LockScope::Session, || async { Ok(()) })
                    .await
                    .expect_err("a transaction pooler is refused");
            assert!(
                matches!(e, crate::migrate::MigrateError::TransactionPooler),
                "{e}"
            );
        }
        pool.close().await;
    })
    .await;
}

/// MySQL never kills a thread it cannot prove is the unit's: a recorded id
/// now held by another connection (a recycled id), or a session from
/// another server, is refused with the diff and left running (14 item 15).
async fn a_recycled_thread_id_is_never_killed(b: B) {
    if b != B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    put(
        &dir,
        "0002_ix",
        &v2("0002_ix", &["0001_author"], raw_index()),
    );
    let crashing = Options {
        crash: Some(Crash::AfterStart(1)),
        ..Options::default()
    };
    migrate(pool, &dir, &crashing).await.expect_err("cut off");
    let recorded = ledger_row(pool, "0002_ix")
        .await
        .ddl_session()
        .unwrap()
        .unwrap();
    // A bystander connection, busy with something else.
    let bystander_pool = Pool::connect(&db.url).await.unwrap();
    let bystander = tokio::spawn(async move {
        let _: Vec<(i64,)> = sql::raw_query_pool("SELECT SLEEP(6)", Vec::new(), &bystander_pool)
            .await
            .unwrap_or_default();
    });
    let mut id = None;
    for _ in 0..100 {
        let r: Vec<(i64,)> = sql::raw_query_pool(
            "SELECT CAST(ID AS SIGNED) FROM information_schema.PROCESSLIST \
             WHERE INFO = 'SELECT SLEEP(6)'",
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
        if let Some(r) = r.first() {
            id = Some(u64::try_from(r.0).unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let id = id.expect("the bystander runs");
    let Session::Mysql {
        server_uuid,
        server_started,
        user,
        statement,
        ..
    } = recorded
    else {
        panic!("a MySQL session");
    };
    let alive = || async move {
        count(
            pool,
            &format!("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID = {id}"),
        )
        .await
    };
    for (uuid, why) in [
        (server_uuid.clone(), "now runs"),
        (
            "00000000-0000-0000-0000-000000000000".to_owned(),
            "the server is",
        ),
    ] {
        let forged = Session::Mysql {
            id,
            server_uuid: uuid,
            server_started,
            user: user.clone(),
            statement: statement.clone(),
        };
        raw_execute_pool(
            &format!(
                "UPDATE {} SET session = ? WHERE id = '0002_ix'",
                Ledger::default_names().table
            ),
            vec![SqlValue::String(serde_json::to_string(&forged).unwrap())],
            pool,
        )
        .await
        .unwrap();
        let e = migrate(pool, &dir, &opts()).await.expect_err("refused");
        assert!(
            e.to_string().contains("not provably") && e.to_string().contains(why),
            "{e}"
        );
        assert_eq!(alive().await, 1, "the bystander was killed");
    }
    bystander.await.unwrap();
}

/// NULLs written after a column was made nullable block its rollback: the
/// plan lists them with the query that finds them, and nothing runs.
async fn nulls_written_since_block_the_rollback(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "rv_nn", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "name", "ty": "string", "max_length": 20, "nullable": false}]}});
    put(&dir, "0001_nn", &v2("0001_nn", &[], json!([create])));
    let relax = json!({"op": "alter_column", "v": 1, "table": "rv_nn", "column": "name",
        "changes": {"nullable": {"from": false, "to": true}}});
    put(
        &dir,
        "0002_relax",
        &v2("0002_relax", &["0001_nn"], json!([relax])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO rv_nn (id, name) VALUES (1, 'a'), (2, NULL)",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let before = ledger_row(pool, "0002_relax").await;
    let e = downgrade(pool, &dir, 1, &opts())
        .await
        .expect_err("blocked");
    let msg = e.to_string();
    assert!(
        msg.contains("NOT NULL") && msg.contains("IS NULL") && msg.contains("1 row"),
        "{msg}"
    );
    // Zero statements: the row, its events and the column are as they were.
    let after = ledger_row(pool, "0002_relax").await;
    assert_eq!(
        (after.state, after.pos, &after.run_id),
        (before.state, before.pos, &before.run_id)
    );
    let kinds = Ledger::default_names()
        .event_kinds(pool, ("project", "0002_relax"))
        .await
        .unwrap();
    assert!(!kinds.iter().any(|k| k == "rolled_back"), "{kinds:?}");
    raw_execute_pool("UPDATE rv_nn SET name = 'b' WHERE id = 2", Vec::new(), pool)
        .await
        .unwrap();
    assert_eq!(
        downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
        ["0002_relax"]
    );
}

/// Example D whose backfill has a down that deletes its copies.
fn example_d_down(dir: &Path, size: u64) {
    example_d(dir, size);
    let backfill = json!({"op": "data_rust", "v": 1, "id": "move_address_v2",
        "tables": {"read": ["ed_user"], "write": ["ed_address"]},
        "batch": {"table": "ed_user", "key": "id", "size": size}, "down": "rust"});
    put(
        dir,
        "0003_backfill",
        &vs("0003_backfill", &["0002_address"], json!([backfill])),
    );
}

/// A progress row: `(effect_hi, done_hi, direction)`.
async fn progress_of(pool: &Pool, id: &str) -> (String, String, String) {
    let r: Vec<(String, String, String)> = sql::raw_query_pool(
        &format!(
            "SELECT effect_hi, done_hi, direction FROM {} WHERE id = '{id}'",
            Ledger::default_names().progress
        ),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    r[0].clone()
}

async fn progress_rows(pool: &Pool, id: &str) -> i64 {
    count(
        pool,
        &format!(
            "SELECT COUNT(*) FROM {} WHERE id = '{id}'",
            Ledger::default_names().progress
        ),
    )
    .await
}

/// Example D stopped mid-batch rolls back from where it stopped: the down
/// walks the moved range back by batch. Killed at every reverse unit and
/// mid reverse batch, the next `downgrade` finishes; nothing stale is left.
async fn example_d_rolls_back_from_mid_batch(b: B) {
    const ROWS: i64 = 10_000;
    for crash in [
        None,
        Some(Crash::BeforeUnit(0)),
        Some(Crash::BeforeUnit(1)),
        Some(Crash::MidBatch(0)),
        Some(Crash::MidBatch(1)),
    ] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let ids: Vec<i64> = (1..=ROWS).collect();
        let (_root, dir) = ed_project(pool, &ids).await;
        example_d_down(&dir, 2000);
        let forward = Options {
            crash: Some(Crash::MidBatch(2)),
            ..Options::default()
        };
        migrate(pool, &dir, &forward)
            .await
            .expect_err("stopped mid-batch");
        assert_eq!(count(pool, "SELECT COUNT(*) FROM ed_address").await, 4000);
        let killing = Options {
            crash,
            ..Options::default()
        };
        let first = downgrade_to(pool, &dir, "steps:0001_user", &killing).await;
        match crash {
            None => assert_eq!(
                first.unwrap().rolled_back,
                ["0003_backfill", "0002_address"]
            ),
            Some(c) => {
                first.expect_err("killed");
                let left = match c {
                    Crash::MidBatch(0) | Crash::BeforeUnit(0) => 4000,
                    Crash::MidBatch(_) => 2000,
                    _ => 0,
                };
                assert_eq!(
                    count(pool, "SELECT COUNT(*) FROM ed_address").await,
                    left,
                    "{c:?}"
                );
                if c == Crash::MidBatch(1) {
                    // A down batch shrinks `effect_hi` and keeps the forward `done_hi`.
                    assert_eq!(
                        progress_of(pool, "0003_backfill").await,
                        ("2000".to_owned(), "4000".to_owned(), "down".to_owned())
                    );
                }
                // Boot (the same run) never resumes a half rolled back row.
                let e = migrate(pool, &dir, &opts()).await.expect_err("refused");
                assert!(
                    e.to_string()
                        .contains("finish `manage dbmigrate down` first"),
                    "{c:?}: {e}"
                );
                downgrade_to(pool, &dir, "steps:0001_user", &opts())
                    .await
                    .unwrap_or_else(|e| panic!("{c:?}: {e}"));
            }
        }
        assert!(columns(pool, "ed_address").await.is_empty(), "{crash:?}");
        assert_eq!(
            rows(pool)
                .await
                .into_iter()
                .map(|r| r.0)
                .collect::<Vec<_>>(),
            ["0001_user"],
            "{crash:?}"
        );
        assert_eq!(progress_rows(pool, "0003_backfill").await, 0, "{crash:?}");
        // Applying again moves every row once.
        migrate(pool, &dir, &opts()).await.unwrap();
        assert_eq!(count(pool, "SELECT COUNT(*) FROM ed_address").await, ROWS);
    }
}

/// An N-1 binary on a database a newer one migrated: with nothing pending
/// it warns and serves; with a file pending it refuses (7.8).
async fn unknown_rows_from_a_newer_binary(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    // The older binary has no 0002.
    fs::remove_file(dir.join("0002_bio.json")).unwrap();
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert!(rep.applied.is_empty());
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.contains("ahead") && w.contains("project:0002_bio")),
        "{rep:?}"
    );
    // And a file of its own still pending: refused, nothing runs.
    let other = json!([{"op": "add_column", "v": 1, "table": "rv_author",
        "column": {"column": "nick", "ty": "string", "max_length": 20, "nullable": true}}]);
    put(&dir, "0002_nick", &v2("0002_nick", &["0001_author"], other));
    let e = migrate(pool, &dir, &opts()).await.expect_err("refused");
    assert!(e.to_string().contains("newer binary first"), "{e}");
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "bio"]);
}

/// Undo capture (7.4): rollback restores captured updates unless the
/// user edited the row since, deletes only captured inserts (rows the app
/// created stay) and re-inserts captured deletes. No undo row is left.
async fn undo_skips_edited_rows_and_keeps_app_rows(b: B) {
    for crash in [None, Some(Crash::LostAck(0)), Some(Crash::LostUnitAck(0))] {
        undo_restores_once(b, crash).await;
    }
}

/// [`undo_skips_edited_rows_and_keeps_app_rows`], the restore's commit
/// answer lost at `crash`: the restore still lands once.
async fn undo_restores_once(b: B, crash: Option<Crash>) {
    let lost = Options {
        crash,
        ..Options::default()
    };
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "ud_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "tag", "ty": "string", "max_length": 20, "nullable": true}]}});
    put(&dir, "0001_ud", &vs("0001_ud", &[], json!([create])));
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO ud_t (id, tag) VALUES (1, 'a'), (2, 'a'), (3, 'a'), (4, 'a')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let retag = json!({"op": "data_rust", "v": 1, "id": "retag_v1",
        "tables": {"write": ["ud_t"]}, "undo": true, "down": {"noop": "undo restores it"}});
    put(
        &dir,
        "0002_retag",
        &vs("0002_retag", &["0001_ud"], json!([retag])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    let tags = || async {
        let r: Vec<(i64, Option<String>)> =
            sql::raw_query_pool("SELECT id, tag FROM ud_t ORDER BY id", Vec::new(), pool)
                .await
                .unwrap();
        r.into_iter()
            .map(|(i, t)| format!("{i}={}", t.unwrap_or_default()))
            .collect::<Vec<_>>()
    };
    assert_eq!(tags().await, ["1=b", "2=b", "3=b", "100=new"]);
    let undo = Ledger::default_names().undo;
    let live = catalog::read_table(pool, &undo).await.unwrap().unwrap();
    assert!(
        live.indexes
            .iter()
            .any(|i| i.name == format!("{undo}_kh") && i.columns == ["key_hash"]),
        "{live:?}"
    );
    // Since then: a user edits row 2, the app creates row 200.
    raw_execute_pool(
        "UPDATE ud_t SET tag = 'user' WHERE id = 2",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    raw_execute_pool(
        "INSERT INTO ud_t (id, tag) VALUES (200, 'app')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(
        downgrade(pool, &dir, 1, &lost).await.unwrap().rolled_back,
        ["0002_retag"]
    );
    assert_eq!(tags().await, ["1=a", "2=user", "3=a", "4=a", "200=app"]);
    let left = count(
        pool,
        &format!("SELECT COUNT(*) FROM {}", Ledger::default_names().undo),
    )
    .await;
    assert_eq!(left, 0);
}

/// A shutdown stops the restore of a step without batches after the rows in
/// flight; the next `down` restores the rest.
async fn a_shutdown_stops_an_unbatched_undo(b: B) {
    const ROWS: i64 = 501;
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "ud_many",
        "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "tag", "ty": "string", "max_length": 20, "nullable": true}]}});
    put(&dir, "0001_ud", &vs("0001_ud", &[], json!([create])));
    migrate(pool, &dir, &opts()).await.unwrap();
    let values: Vec<String> = (1..=ROWS).map(|i| format!("({i}, 'a')")).collect();
    let sql = format!("INSERT INTO ud_many (id, tag) VALUES {}", values.join(", "));
    raw_execute_pool(&sql, Vec::new(), pool).await.unwrap();
    let retag = json!({"op": "data_rust", "v": 1, "id": "retag_many_v1",
        "tables": {"write": ["ud_many"]}, "undo": true, "down": {"noop": "undo restores it"}});
    put(
        &dir,
        "0002_retag",
        &vs("0002_retag", &["0001_ud"], json!([retag])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    let back = || count(pool, "SELECT COUNT(*) FROM ud_many WHERE tag = 'a'");
    assert_eq!(back().await, 0);
    let stopping = Options {
        stop: Some(Arc::new(AtomicBool::new(true))),
        ..opts()
    };
    let rep = downgrade(pool, &dir, 1, &stopping).await.unwrap();
    assert!(
        rep.stopped
            .as_deref()
            .is_some_and(|w| w.contains("between batches")),
        "{b:?}: {rep:?}"
    );
    let first = back().await;
    assert!(first > 0 && first < ROWS, "{b:?}: {first}");
    let rep = downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(rep.rolled_back, ["0002_retag"], "{b:?}");
    assert_eq!(back().await, ROWS, "{b:?}");
}

/// Two apps, each with a `0001_x`; `aa` also has a contract `0002_y`.
fn two_apps_sharing_an_id() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let table = |name: &str| {
        json!({"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                       {"column": "note", "ty": "string", "max_length": 20, "nullable": true}]}})
    };
    let file = |app: &str, id: &str, parents: &[&str], ops: Value| {
        let mut f = v2(id, parents, ops);
        f["app"] = json!(app);
        f
    };
    for app in ["aa", "bb"] {
        let folder = root.path().join(app).join("migrations");
        put(
            &folder,
            "0001_x",
            &file(app, "0001_x", &[], json!([table(&format!("{app}_t"))])),
        );
    }
    let mut drop = file(
        "aa",
        "0002_y",
        &["0001_x"],
        json!([{"op": "drop_column", "v": 1,
        "table": "aa_t", "column": "note",
        "was": {"column": "note", "ty": "string", "max_length": 20, "nullable": true}}]),
    );
    drop["phase"] = json!("contract");
    put(&root.path().join("aa/migrations"), "0002_y", &drop);
    fs::create_dir_all(&dir).unwrap();
    (root, dir)
}

/// `apply <app>:<id>` runs that file and its ancestors only: never another
/// app's files that sort before it, contract drops included.
async fn apply_one_app_runs_its_ancestors_only(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = two_apps_sharing_an_id();
    let one = Options {
        up_to: Some("bb:0001_x".into()),
        ..opts()
    };
    let rep = migrate(pool, &dir, &one).await.unwrap();
    assert_eq!(rep.applied, ["0001_x"]);
    assert_eq!(columns(pool, "bb_t").await, ["id", "note"]);
    assert!(
        columns(pool, "aa_t").await.is_empty(),
        "another app's file ran"
    );
    // `aa:0001_x` next: its contract child stays pending.
    let aa = Options {
        up_to: Some("aa:0001_x".into()),
        ..opts()
    };
    migrate(pool, &dir, &aa).await.unwrap();
    assert_eq!(columns(pool, "aa_t").await, ["id", "note"]);
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0002_y"]);
    assert_eq!(columns(pool, "aa_t").await, ["id"]);
}

/// A bare id two apps have is refused for `apply` and `down --to`, naming
/// both; `<app>:<id>` picks one.
async fn an_id_two_apps_share_is_refused(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = two_apps_sharing_an_id();
    let bare = Options {
        up_to: Some("0001_x".into()),
        ..opts()
    };
    let e = migrate(pool, &dir, &bare).await.expect_err("ambiguous");
    assert!(
        e.to_string().contains("aa:0001_x") && e.to_string().contains("bb:0001_x"),
        "{e}"
    );
    assert!(columns(pool, "aa_t").await.is_empty() && columns(pool, "bb_t").await.is_empty());
    migrate(pool, &dir, &opts()).await.unwrap();
    let e = downgrade_to(pool, &dir, "0001_x", &opts())
        .await
        .expect_err("ambiguous");
    assert!(
        e.to_string().contains("aa:0001_x") && e.to_string().contains("bb:0001_x"),
        "{e}"
    );
    let loss = Options {
        accept_data_loss: true,
        ..opts()
    };
    let rep = downgrade_to(pool, &dir, "aa:0001_x", &loss).await.unwrap();
    assert_eq!(rep.rolled_back, ["0002_y"]);
}

/// Undo restores every column type: a value the backend reads back in
/// another form (scale, nanoseconds, key order) still counts as unedited.
async fn undo_restores_every_column_type(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let cells = undo_type_cells();
    let mut fields =
        vec![json!({"column": "id", "ty": "i64", "primary_key": true, "nullable": false})];
    for (c, ty, _, _) in &cells {
        let mut f = json!({"column": c, "ty": ty, "nullable": true});
        if *ty == "string" {
            f["max_length"] = json!(20);
        }
        fields.push(f);
    }
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "ut_t",
        "scope": "tenant", "fields": fields}});
    put(&dir, "0001_ut", &vs("0001_ut", &[], json!([create])));
    let step = json!({"op": "data_rust", "v": 1, "id": "undo_types_v1",
        "tables": {"write": ["ut_t"]}, "undo": true, "down": {"noop": "undo restores it"}});
    put(
        &dir,
        "0002_types",
        &vs("0002_types", &["0001_ut"], json!([step])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(
        downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
        ["0002_types"]
    );
    let mut wrong = Vec::new();
    for (c, _, _, _) in &cells {
        let nulls = count(
            pool,
            &format!("SELECT COUNT(*) FROM ut_t WHERE id = 1 AND {c} IS NULL"),
        )
        .await;
        let same = count(
            pool,
            &format!(
                "SELECT COUNT(*) FROM ut_t r2, ut_t r3 WHERE r2.id = 2 AND r3.id = 3 AND r2.{c} = r3.{c}"
            ),
        )
        .await;
        if (nulls, same) != (1, 1) {
            wrong.push(format!("{c} (row 1 NULL: {nulls}, row 2 old: {same})"));
        }
    }
    assert!(wrong.is_empty(), "{b:?}: not restored: {wrong:?}");
}

/// A drop whose data an earlier op of the same migration `restores`
/// rolls back without --accept-data-loss: the re-added column is filled by
/// that op's down (7.5). Without `restores` it is a blocker.
async fn a_verified_restore_rolls_back_a_drop(b: B) {
    for declared in [true, false] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        let create = json!({"op": "create_table", "v": 1, "table": {"name": "rr_t",
            "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "a", "ty": "string", "max_length": 20, "nullable": true},
            {"column": "b", "ty": "string", "max_length": 20, "nullable": true}]}});
        put(&dir, "0001_rr", &v2("0001_rr", &[], json!([create])));
        migrate(pool, &dir, &opts()).await.unwrap();
        raw_execute_pool("INSERT INTO rr_t (id, a) VALUES (1, 'x')", Vec::new(), pool)
            .await
            .unwrap();
        let mut copy = json!({"op": "data_sql", "v": 1, "id": "keep_a_v1",
            "tables": {"write": ["rr_t.a", "rr_t.b"]},
            "up": {"any": "UPDATE {{t:rr_t}} SET {{c:b}} = {{c:a}}"},
            "down": {"any": "UPDATE {{t:rr_t}} SET {{c:a}} = {{c:b}}"}});
        if declared {
            copy["restores"] = json!(["rr_t.a"]);
        }
        let drop = json!({"op": "drop_column", "v": 1, "table": "rr_t", "column": "a",
            "was": {"column": "a", "ty": "string", "max_length": 20, "nullable": true}});
        put(
            &dir,
            "0002_drop",
            &v2("0002_drop", &["0001_rr"], json!([copy, drop])),
        );
        migrate(pool, &dir, &opts()).await.unwrap();
        let r = downgrade(pool, &dir, 1, &opts()).await;
        if !declared {
            assert_eq!(code(r), Code::Blocked);
            continue;
        }
        assert_eq!(r.unwrap().rolled_back, ["0002_drop"]);
        let a: Vec<(String,)> =
            sql::raw_query_pool("SELECT a FROM rr_t WHERE id = 1", Vec::new(), pool)
                .await
                .unwrap();
        assert_eq!(a[0].0, "x");
    }
}

/// A column added behind another session's open transaction on the table
/// gives up after the table lock timeout, naming the table and the setting,
/// and applies once the lock is free. SQLite waits its busy timeout instead.
async fn a_blocked_add_column_gives_up_after_the_lock_timeout(b: B) {
    if b == B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    fs::remove_file(dir.join("0002_bio.json")).unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    put(
        &dir,
        "0002_bio",
        &v2("0002_bio", &["0001_author"], add_bio()),
    );
    let holder = hold_author(b, &db.url, 8000).await;
    let started = Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(6),
        migrate::with_table_lock_timeout(lock_secs(1), migrate(pool, &dir, &opts())),
    )
    .await;
    let waited = started.elapsed();
    holder.await.unwrap();
    let e = r
        .unwrap_or_else(|_| panic!("{b:?}: the lock timeout did not end the wait"))
        .expect_err("blocked");
    let msg = e.to_string();
    assert!(
        msg.contains("table `rv_author`") && msg.contains("table_lock_timeout_secs"),
        "{b:?}: {msg}"
    );
    assert!(waited < Duration::from_secs(5), "{b:?}: {waited:?}");
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_bio"]
    );
}

/// A MySQL reverse DDL that fails (a lock wait timeout) leaves the row
/// `rolling_back`; the next `downgrade` probes the cut unit and finishes.
async fn a_failed_mysql_reverse_ddl_resumes_by_probe(b: B) {
    if b != B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let holder = hold_author(b, &db.url, 3000).await;
    let e = migrate::with_table_lock_timeout(lock_secs(1), downgrade(pool, &dir, 1, &opts()))
        .await
        .expect_err("lock wait timeout");
    assert!(e.to_string().to_lowercase().contains("lock"), "{e}");
    let row = ledger_row(pool, "0002_bio").await;
    assert_eq!(row.state, RowState::RollingBack);
    assert!(row.started_unit.is_some());
    holder.await.unwrap();
    assert_eq!(
        downgrade(pool, &dir, 0, &opts()).await.unwrap().rolled_back,
        ["0002_bio"]
    );
    assert_eq!(columns(pool, "rv_author").await, ["id", "name"]);
}

/// apply → rollback → apply → rollback: each rollback leaves no ledger,
/// progress or undo row behind, and each apply moves every row once (7.6).
async fn apply_rollback_cycles_leave_nothing_stale(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=300).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    example_d_down(&dir, 100);
    let lossy = Options {
        accept_data_loss: true,
        ..Options::default()
    };
    for round in 0..2 {
        migrate(pool, &dir, &opts()).await.unwrap();
        assert_eq!(
            count(pool, "SELECT COUNT(*) FROM ed_address").await,
            300,
            "{round}"
        );
        downgrade_to(pool, &dir, "steps:0001_user", &lossy)
            .await
            .unwrap();
        assert_eq!(
            rows(pool)
                .await
                .into_iter()
                .map(|r| r.0)
                .collect::<Vec<_>>(),
            ["0001_user"],
            "{round}"
        );
        for id in ["0002_address", "0003_backfill", "0004_contract"] {
            assert_eq!(progress_rows(pool, id).await, 0, "{round} {id}");
        }
        let undo = count(
            pool,
            &format!("SELECT COUNT(*) FROM {}", Ledger::default_names().undo),
        )
        .await;
        assert_eq!(undo, 0, "{round}");
        assert!(columns(pool, "ed_address").await.is_empty(), "{round}");
    }
}

/// `restore: "archive"` (7.5): the drop copies key and value aside; the
/// rollback re-adds the column, refills it and makes it NOT NULL again. A
/// row with no archived value is a blocker, and a big archive needs
/// `--accept-archive-size`.
async fn an_archived_drop_rolls_back_with_its_data(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "ar_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "code", "ty": "string", "max_length": 10, "nullable": false}]}});
    put(&dir, "0001_ar", &v2("0001_ar", &[], json!([create])));
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO ar_t (id, code) VALUES (1, 'a'), (2, 'b')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let drop = json!({"op": "drop_column", "v": 1, "table": "ar_t", "column": "code",
        "restore": "archive",
        "was": {"column": "code", "ty": "string", "max_length": 10, "nullable": false}});
    put(
        &dir,
        "0002_drop",
        &v2("0002_drop", &["0001_ar"], json!([drop])),
    );
    if b == B::Pg {
        // The estimate says 100M rows: refused before any statement.
        raw_execute_pool(
            "UPDATE pg_class SET reltuples = 100000000 WHERE relname = 'ar_t'",
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
        let e = migrate(pool, &dir, &opts()).await.expect_err("too big");
        assert!(e.to_string().contains("--accept-archive-size"), "{e}");
        assert_eq!(columns(pool, "ar_t").await, ["id", "code"]);
        raw_execute_pool("ANALYZE ar_t", Vec::new(), pool)
            .await
            .unwrap();
    }
    let archive = format::archive_name(("project", "0002_drop"), "ar_t", "code");
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(columns(pool, "ar_t").await, ["id"]);
    assert_eq!(columns(pool, &archive).await, ["k", "v"]);
    assert_eq!(
        downgrade(pool, &dir, 1, &opts()).await.unwrap().rolled_back,
        ["0002_drop"]
    );
    let r: Vec<(i64, String)> =
        sql::raw_query_pool("SELECT id, code FROM ar_t ORDER BY id", Vec::new(), pool)
            .await
            .unwrap();
    assert_eq!(r, [(1, "a".to_owned()), (2, "b".to_owned())]);
    let live = catalog::read_table(pool, "ar_t").await.unwrap().unwrap();
    assert!(
        live.columns.iter().any(|c| c.name == "code" && !c.nullable),
        "{live:?}"
    );
    assert!(columns(pool, &archive).await.is_empty());
    // A row added after the drop has no archived value: a blocker.
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool("INSERT INTO ar_t (id) VALUES (3)", Vec::new(), pool)
        .await
        .unwrap();
    let e = downgrade(pool, &dir, 1, &opts())
        .await
        .expect_err("blocked");
    assert!(e.to_string().contains("no archived value"), "{e}");
    assert_eq!(columns(pool, "ar_t").await, ["id"]);
}

/// The restore looks each row up in the archive, so a rollback indexes the
/// archive first: one an older version made has none, one with it is left.
async fn a_restore_indexes_its_archive_first(b: B) {
    for (key, has_index) in [("i64", false), ("i64", true), ("string", false)] {
        let what = format!("{b:?} {key} {has_index}");
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        let mut id = json!({"column": "id", "ty": key, "primary_key": true, "nullable": false});
        if key == "string" {
            id["max_length"] = json!(200);
        }
        let code = json!({"column": "code", "ty": "string", "max_length": 10, "nullable": false});
        let create = json!({"op": "create_table", "v": 1, "table": {"name": "ai_t",
            "scope": "tenant", "fields": [id, code]}});
        let drop = json!({"op": "drop_column", "v": 1, "table": "ai_t", "column": "code",
            "restore": "archive", "was": code});
        put(&dir, "0001_t", &v2("0001_t", &[], json!([create])));
        migrate(pool, &dir, &opts()).await.unwrap();
        let add = "INSERT INTO ai_t (id, code) VALUES ('1', 'a'), ('2', 'b')";
        raw_execute_pool(add, Vec::new(), pool).await.unwrap();
        put(
            &dir,
            "0002_drop",
            &v2("0002_drop", &["0001_t"], json!([drop])),
        );
        migrate(pool, &dir, &opts()).await.unwrap();
        let archive = format::archive_name(("project", "0002_drop"), "ai_t", "code");
        let index = format!("{archive}_k");
        let indexes = || async {
            let live = catalog::read_table(pool, &archive).await;
            let live = live.unwrap().expect("the archive");
            let names: Vec<String> = live.indexes.into_iter().map(|i| i.name).collect();
            names
        };
        assert!(indexes().await.is_empty(), "{what}: not made by the drop");
        if has_index {
            let sql = format!("CREATE INDEX {index} ON {archive} (k)");
            raw_execute_pool(&sql, Vec::new(), pool).await.unwrap();
        }

        // Postgres and SQLite undo it all in one transaction.
        if b == B::My {
            let mut stop = opts();
            stop.crash = Some(Crash::BeforeUnit(2));
            downgrade(pool, &dir, 1, &stop).await.expect_err("stopped");
            assert_eq!(indexes().await, [index.as_str()], "{what}");
        }
        let left = downgrade(pool, &dir, 1, &opts()).await;
        left.unwrap_or_else(|e| panic!("{what}: {e}"));
        let rows = "SELECT code FROM ai_t ORDER BY id";
        let rows: Vec<(String,)> = sql::raw_query_pool(rows, Vec::new(), pool).await.unwrap();
        assert_eq!(rows, [("a".to_owned(),), ("b".to_owned(),)], "{what}");
        assert!(columns(pool, &archive).await.is_empty(), "{what}");
    }
}

/// A batched data_sql's down walks back by batch from the top key its
/// open-ended last batch reached: 25 rows by 10, every row undone (7.3).
async fn a_batched_sql_down_undoes_every_batch(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=25).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    let mut mark = batched_sql(10);
    mark["down"] =
        json!({"any": "UPDATE {{t:ed_user}} SET {{c:street}} = NULL WHERE {{batch_range}}"});
    mark.as_object_mut().unwrap().remove("allow");
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([mark])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        25
    );
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street IS NULL").await,
        25
    );
    assert_eq!(progress_rows(pool, "0002_mark").await, 0);
}

/// `--resume-forward` (7.6): a half rolled back migration goes forward
/// again; the batched backfill walks up from where its down stopped, and
/// every row is moved once.
async fn resume_forward_goes_forward_again(b: B) {
    const ROWS: i64 = 10_000;
    for crash in [Crash::MidBatch(1), Crash::BeforeUnit(1)] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let ids: Vec<i64> = (1..=ROWS).collect();
        let (_root, dir) = ed_project(pool, &ids).await;
        example_d_down(&dir, 2000);
        let forward = Options {
            crash: Some(Crash::MidBatch(2)),
            ..Options::default()
        };
        migrate(pool, &dir, &forward)
            .await
            .expect_err("stopped mid-batch");
        let killing = Options {
            crash: Some(crash),
            ..Options::default()
        };
        downgrade_to(pool, &dir, "steps:0001_user", &killing)
            .await
            .expect_err("killed");
        let again = Options {
            resume_forward: true,
            ..Options::default()
        };
        // Its plan changes nothing: not the ledger, the rows or the schema.
        let state = || async {
            let ledger = Ledger::default_names();
            let events = format!("SELECT COUNT(*) FROM {}", ledger.events);
            (
                format!("{:?}", ledger.rows(pool).await.unwrap()),
                count(pool, &events).await,
                count(pool, "SELECT COUNT(*) FROM ed_address").await,
                columns(pool, "ed_user").await,
            )
        };
        let was = state().await;
        let preview = Options {
            dry_run: true,
            ..again.clone()
        };
        let rep = migrate(pool, &dir, &preview).await.unwrap();
        assert!(
            rep.planned.iter().any(|p| p.contains("0003_backfill")),
            "{b:?} {crash:?}: {rep:?}"
        );
        assert_eq!(state().await, was, "{b:?} {crash:?}: a plan wrote");
        let rep = migrate(pool, &dir, &again).await.unwrap();
        assert!(
            rep.applied.contains(&"0004_contract".to_owned()),
            "{crash:?}: {rep:?}"
        );
        assert_eq!(
            count(pool, "SELECT COUNT(*) FROM ed_address").await,
            ROWS,
            "{crash:?}"
        );
        assert!(
            rows(pool).await.iter().all(|r| r.1 == RowState::Applied),
            "{crash:?}"
        );
    }
}

/// Two added columns and a data step after (or before) them: PG and SQLite
/// run the columns as one unit, MySQL as two.
fn merged_columns(data_first: bool) -> Value {
    let add = |c: &str| {
        json!({"op": "add_column", "v": 1, "table": "rv_author",
            "column": {"column": c, "ty": "i64", "nullable": true}})
    };
    let step = json!({"op": "data_sql", "v": 1, "id": "touch_v1",
        "tables": {"write": ["rv_author.name"]},
        "up": {"any": "UPDATE {{t:rv_author}} SET {{c:name}} = NULL WHERE 1 = 0"},
        "down": {"any": "UPDATE {{t:rv_author}} SET {{c:name}} = NULL WHERE 1 = 0"}});
    if data_first {
        json!([step, add("a"), add("b")])
    } else {
        json!([add("a"), add("b"), step])
    }
}

/// Rewrite the stored plan of `id` as releases before 0.99 wrote it.
async fn age_plan(pool: &Pool, id: &str, change: impl Fn(&mut Vec<Value>)) {
    let ledger = migrate::v2_ledger(migrate::LEDGER_TABLE);
    let q: Vec<(String,)> = sql::raw_query_pool(
        &format!("SELECT unit_plan FROM {ledger} WHERE id = '{id}'"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let mut units: Vec<Value> = serde_json::from_str(&q[0].0).unwrap();
    for u in &mut units {
        u.as_object_mut().unwrap().remove("last");
    }
    change(&mut units);
    let sql = format!(
        "UPDATE {ledger} SET unit_plan = {} WHERE id = '{id}'",
        pool.dialect().placeholder(1)
    );
    let plan = serde_json::to_string(&units).unwrap();
    raw_execute_pool(&sql, vec![SqlValue::String(plan)], pool)
        .await
        .unwrap();
}

/// A run that stopped after a merged unit rolls back every op in it, also
/// from a plan an older release stored.
async fn a_merged_unit_rolls_back_whole(b: B) {
    for old in [false, true] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let (_root, dir) = author_only();
        migrate(pool, &dir, &opts()).await.unwrap();
        put(
            &dir,
            "0002_ab",
            &v2("0002_ab", &["0001_author"], merged_columns(false)),
        );
        let before = columns(pool, "rv_author").await;
        let crashing = Options {
            crash: Some(Crash::BeforeUnit(if b == B::My { 2 } else { 1 })),
            ..opts()
        };
        migrate(pool, &dir, &crashing).await.expect_err("stopped");
        assert_eq!(columns(pool, "rv_author").await.len(), before.len() + 2);
        if old {
            age_plan(pool, "0002_ab", |_| {}).await;
        }
        downgrade(pool, &dir, 1, &opts()).await.unwrap();
        assert_eq!(columns(pool, "rv_author").await, before, "old plan: {old}");
        migrate(pool, &dir, &opts()).await.unwrap();
        assert_eq!(columns(pool, "rv_author").await.len(), before.len() + 2);
    }
}

/// An older plan that is not the one this release makes is not guessed at.
async fn an_unreadable_old_plan_is_refused(b: B) {
    if b == B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    put(
        &dir,
        "0002_ab",
        &v2("0002_ab", &["0001_author"], merged_columns(false)),
    );
    let crashing = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..opts()
    };
    migrate(pool, &dir, &crashing).await.expect_err("stopped");
    let had = columns(pool, "rv_author").await;
    age_plan(pool, "0002_ab", |units| {
        units[0]["sql"]
            .as_array_mut()
            .unwrap()
            .push(json!("SELECT 1"));
    })
    .await;
    let e = downgrade(pool, &dir, 1, &opts())
        .await
        .expect_err("refused");
    assert!(e.to_string().contains("dbmigrate apply"), "{e}");
    assert_eq!(columns(pool, "rv_author").await, had);
    // What the message says to do works.
    migrate(pool, &dir, &opts()).await.unwrap();
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
}

/// `--resume-forward` runs a merged forward unit again when its rollback
/// undid it, whichever op names the unit.
async fn resume_forward_brings_a_merged_unit_back(b: B) {
    for old in [false, true] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let (_root, dir) = author_only();
        put(
            &dir,
            "0002_ab",
            &v2("0002_ab", &["0001_author"], merged_columns(true)),
        );
        migrate(pool, &dir, &opts()).await.unwrap();
        let after = columns(pool, "rv_author").await;
        let crashing = Options {
            crash: Some(Crash::BeforeUnit(if b == B::My { 2 } else { 1 })),
            ..opts()
        };
        downgrade(pool, &dir, 1, &crashing)
            .await
            .expect_err("stopped");
        assert_eq!(columns(pool, "rv_author").await.len(), after.len() - 2);
        if old {
            age_plan(pool, "0002_ab", |_| {}).await;
        }
        let again = Options {
            resume_forward: true,
            ..opts()
        };
        migrate(pool, &dir, &again).await.unwrap();
        assert_eq!(columns(pool, "rv_author").await, after, "old plan: {old}");
    }
}

/// A rollback an older release planned short: going forward is refused, and
/// finishing it says which ops stay.
async fn a_short_old_rollback_says_what_stays(b: B) {
    if b == B::My {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    put(
        &dir,
        "0002_ab",
        &v2("0002_ab", &["0001_author"], merged_columns(false)),
    );
    let stop = |n| Options {
        crash: Some(Crash::BeforeUnit(n)),
        ..opts()
    };
    migrate(pool, &dir, &stop(1)).await.expect_err("stopped");
    downgrade(pool, &dir, 1, &stop(0))
        .await
        .expect_err("stopped");
    // As 0.98 planned it: only op 0 in effect, only column `a` dropped.
    age_plan(pool, "0002_ab", |units| {
        units[0]["op"] = json!(0);
        units[0]["sql"].as_array_mut().unwrap().remove(0);
    })
    .await;
    raw_execute_pool(
        &format!(
            "UPDATE {}_events SET reason = '1' WHERE kind = '{ROLLBACK_BEGAN}'",
            migrate::v2_ledger(migrate::LEDGER_TABLE)
        ),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let again = Options {
        resume_forward: true,
        ..opts()
    };
    let e = migrate(pool, &dir, &again).await.expect_err("refused");
    assert!(e.to_string().contains("ops 0 to 1"), "{e}");
    let rep = downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.contains("left out ops 1 to 1")),
        "{rep:?}"
    );
    assert_eq!(columns(pool, "rv_author").await, ["id", "name", "b"]);
}

/// A MySQL session from before a server restart is gone; one from another
/// server (a failover) runs the probe only with `--accept-failover`, which
/// is logged (14 item 16).
async fn a_restart_or_accepted_failover_is_not_reaped(b: B) {
    if b != B::My {
        return;
    }
    for (shift, uuid, accept) in [
        (-1000, None, false),
        (0, Some("00000000-0000-0000-0000-000000000000"), true),
    ] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        put(
            &dir,
            "0001_author",
            &v2("0001_author", &[], json!([author()])),
        );
        put(
            &dir,
            "0002_ix",
            &v2("0002_ix", &["0001_author"], raw_index()),
        );
        let crashing = Options {
            crash: Some(Crash::AfterStart(1)),
            ..Options::default()
        };
        migrate(pool, &dir, &crashing).await.expect_err("cut off");
        let Session::Mysql {
            id,
            server_uuid,
            server_started,
            user,
            statement,
        } = ledger_row(pool, "0002_ix")
            .await
            .ddl_session()
            .unwrap()
            .unwrap()
        else {
            panic!("a MySQL session");
        };
        let forged = Session::Mysql {
            id,
            server_uuid: uuid.map_or(server_uuid, str::to_owned),
            server_started: server_started + shift,
            user,
            statement,
        };
        raw_execute_pool(
            &format!(
                "UPDATE {} SET session = ? WHERE id = '0002_ix'",
                Ledger::default_names().table
            ),
            vec![SqlValue::String(serde_json::to_string(&forged).unwrap())],
            pool,
        )
        .await
        .unwrap();
        let o = Options {
            accept_failover: accept.then(|| "old primary is gone".to_owned()),
            ..Options::default()
        };
        assert_eq!(migrate(pool, &dir, &o).await.unwrap().applied, ["0002_ix"]);
        let kinds = Ledger::default_names()
            .event_kinds(pool, ("project", "0002_ix"))
            .await
            .unwrap();
        assert_eq!(
            kinds.iter().any(|k| k == "accept_failover"),
            accept,
            "{kinds:?}"
        );
    }
}

/// Lock scopes from one pool (its session schema is `public` for both):
/// tenant t2's run does not wait on t1's, and a second t1 run does (6.6).
async fn schema_scopes_on_one_pool_lock_apart(b: B) {
    if b != B::Pg {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let scope = |s: &str| LockScope::Schema(s.to_owned());
    let (held_tx, held) = oneshot::channel();
    let hpool = Pool::connect(&db.url).await.unwrap();
    let holder = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(
            &hpool,
            &LockScope::Schema("t1".into()),
            || async move {
                held_tx.send(()).unwrap();
                tokio::time::sleep(Duration::from_millis(1500)).await;
                Ok(())
            },
        )
        .await
        .unwrap();
        hpool.close().await;
    });
    held.await.unwrap();
    let started = Instant::now();
    migrate::with_migrate_lock_held_v2(&db.pool, &scope("t2"), || async { Ok(()) })
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "t2 waited on t1"
    );
    let again = migrate::with_lock_timeout(
        Duration::from_millis(300),
        migrate::with_migrate_lock_held_v2(&db.pool, &scope("t1"), || async { Ok(()) }),
    )
    .await;
    assert!(again.is_err(), "a second t1 run did not wait");
    holder.await.unwrap();
}

/// A shutdown signal stops between batches; the next start resumes at the
/// stored cursor and moves every row once.
async fn a_shutdown_stops_between_batches(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=30).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([batched_sql(10)])),
    );
    let stopping = Options {
        stop: Some(Arc::new(AtomicBool::new(true))),
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &stopping).await.unwrap();
    assert!(
        rep.stopped.as_deref().unwrap().contains("between batches"),
        "{rep:?}"
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        10
    );
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_mark"]
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        30
    );
    assert_eq!(batch_events(pool, "0002_mark").await, 3);
}

/// A lock taken between batches and held past the lock timeout: the next
/// batch times out, is retried, and goes through once the lock is released.
async fn a_held_lock_is_retried(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = ed_project(pool, &[1, 2, 3]).await;
    let mut slow = batched_sql(1);
    slow["batch"]["sleep_ms"] = json!(300);
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([slow])),
    );
    // After the first batch, another session holds the last row (SQLite:
    // the write lock) for 2.5 s, well past the 1 s lock timeout.
    let url = db.url.clone();
    let holder = tokio::spawn(async move {
        let hp = Pool::connect(&url).await.unwrap();
        for _ in 0..500 {
            if batch_events(&hp, "0002_mark").await >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut hconn = hp.acquire().await.unwrap();
        let mut htx = hconn.begin().await.unwrap();
        sql::raw_execute_tx(
            "UPDATE ed_user SET street = 'held' WHERE id = 3",
            Vec::new(),
            &mut htx,
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        htx.rollback().await.unwrap();
        drop(hconn);
        hp.close().await;
    });
    let rep = migrate::with_table_lock_timeout(lock_secs(1), migrate(pool, &dir, &opts())).await;
    holder.await.unwrap();
    assert_eq!(rep.unwrap().applied, ["0002_mark"]);
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'").await,
        3
    );
}

/// Two replicas: the one migrating dies mid-move, the waiter takes the
/// lock and finishes it, every row once.
async fn a_waiter_finishes_a_killed_move(b: B) {
    let Some(db) = fresh(b).await else { return };
    let ids: Vec<i64> = (1..=40).collect();
    let (_root, dir) = ed_project(&db.pool, &ids).await;
    let mut slow = batched_sql(5);
    slow["batch"]["sleep_ms"] = json!(150);
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([slow])),
    );
    let a_pool = Pool::connect(&db.url).await.unwrap();
    let b_pool = Pool::connect(&db.url).await.unwrap();
    let (da, dbb) = (dir.clone(), dir.clone());
    let a = tokio::spawn(async move { migrate(&a_pool, &da, &Options::default()).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    let waiter = tokio::spawn(async move { migrate(&b_pool, &dbb, &Options::default()).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    a.abort();
    let _ = a.await;
    let rep = waiter.await.unwrap().unwrap();
    assert_eq!(rep.applied, ["0002_mark"]);
    assert_eq!(
        count(
            &db.pool,
            "SELECT COUNT(*) FROM ed_user WHERE street = 'moved'"
        )
        .await,
        40
    );
    assert_eq!(
        batch_events(&db.pool, "0002_mark").await,
        8,
        "each batch once"
    );
}

/// The target of [`MtPost`]'s `tags`.
#[allow(dead_code)]
#[derive(crate::Model, Debug, Clone)]
#[rustango(table = "mt_tag")]
pub struct MtTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub name: String,
}

/// `tags` routes through [`MtPostTag`], which owns `mt_post_tag`.
#[allow(dead_code)]
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "mt_post",
    m2m(name = "tags", to = "mt_tag", through = MtPostTag, src = "post_id", dst = "tag_id")
)]
pub struct MtPost {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub title: String,
}

/// A through model: a unique pair, a defaulted extra column, and an `id`
/// and `created_at` the manager stamps (no database default fills a v7 id).
#[allow(dead_code)]
#[derive(crate::Model, Debug, Clone)]
#[rustango(table = "mt_post_tag", unique_together = "post_id, tag_id")]
pub struct MtPostTag {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<uuid::Uuid>,
    #[rustango(fk = "mt_post", on = "id", on_delete = "cascade")]
    pub post_id: i64,
    #[rustango(fk = "mt_tag", on = "id", on_delete = "cascade")]
    pub tag_id: i64,
    #[rustango(max_length = 20, default = "'member'")]
    pub role: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}

/// A model named in `through = Model` owns the table: `make` writes the
/// model's table, the model and the `<name>_m2m()` manager both write it,
/// and `set` leaves kept links' rows alone.
async fn a_model_on_the_through_table_owns_it(b: B) {
    use crate::core::Model as _;
    use crate::migrate::v2::make::{make, MakeOptions};
    use crate::migrate::v2::state::Backend;
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let models = SchemaSnapshot::from_models(&[MtTag::SCHEMA, MtPost::SCHEMA, MtPostTag::SCHEMA]);
    let o = MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        ..MakeOptions::default()
    };
    make(&dir, &dir, &models, &o).unwrap().unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    let mut cols = columns(pool, "mt_post_tag").await;
    cols.sort();
    assert_eq!(
        cols,
        ["created_at", "id", "post_id", "role", "tag_id"],
        "{b:?}"
    );
    let mut post = MtPost {
        id: Auto::default(),
        title: "p".into(),
    };
    post.insert(pool).await.unwrap();
    let mut tags = Vec::new();
    for name in ["t", "u", "v"] {
        let mut tag = MtTag {
            id: Auto::default(),
            name: name.into(),
        };
        tag.insert(pool).await.unwrap();
        tags.push(*tag.id.get().unwrap());
    }
    let pid = *post.id.get().unwrap();
    let mut link = MtPostTag {
        id: Auto::default(),
        post_id: pid,
        tag_id: tags[0],
        role: "owner".into(),
        created_at: Auto::default(),
    };
    link.insert(pool).await.expect("insert through the model");
    let kept = *link.id.get().unwrap();
    post.tags_m2m().add(tags[1], pool).await.unwrap();
    post.tags_m2m().add(tags[1], pool).await.unwrap();
    async fn rows(pool: &Pool) -> Vec<MtPostTag> {
        use crate::sql::FetcherPool as _;
        let mut r: Vec<MtPostTag> = MtPostTag::objects().fetch(pool).await.unwrap();
        r.sort_by_key(|l| l.tag_id);
        r
    }
    let got = rows(pool).await;
    assert_eq!(got.len(), 2, "{b:?}: a second add stores nothing");
    assert_eq!(got[1].role, "member", "{b:?}: the SQL default fills `role`");
    assert!(
        got[1].created_at.get().is_some(),
        "{b:?}: `add` stamps created_at"
    );
    assert!(got[1].id.get().is_some(), "{b:?}: `add` stamps the v7 id");
    post.tags_m2m()
        .set(&[tags[0], tags[2]], pool)
        .await
        .unwrap();
    let got = rows(pool).await;
    let ids: Vec<i64> = got.iter().map(|l| l.tag_id).collect();
    assert_eq!(ids, [tags[0], tags[2]], "{b:?}");
    assert_eq!(
        *got[0].id.get().unwrap(),
        kept,
        "{b:?}: a kept link keeps its row"
    );
    assert_eq!(
        got[0].role, "owner",
        "{b:?}: a kept link keeps its extra columns"
    );
}

/// `make --fill` live: code that leaves the new NOT NULL column out keeps
/// inserting until the contract file drops the fill default.
async fn old_writer_survives_expand(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let models = |fields: Value| -> crate::migrate::snapshot::SchemaSnapshot {
        serde_json::from_value(json!({"tables": [{"name": "ow_item", "model": "OwItem",
            "fields": fields}]}))
        .unwrap()
    };
    let field = |name: &str, extra: Value| {
        let mut f = json!({"name": name, "column": name, "ty": "i64", "nullable": false,
            "primary_key": false});
        for (k, v) in extra.as_object().unwrap() {
            f[k] = v.clone();
        }
        f
    };
    let id = field("id", json!({"primary_key": true}));
    let name = field(
        "name",
        json!({"ty": "string", "max_length": 40, "nullable": true}),
    );
    let qty = field("qty", json!({}));
    let mut mk = super::super::make::MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        ..super::super::make::MakeOptions::default()
    };
    let stem = |p: &Path| p.file_stem().unwrap().to_str().unwrap().to_owned();
    let first = super::super::make::make(&dir, &dir, &models(json!([id, name])), &mk)
        .unwrap()
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    let exec = |sql: &'static str| raw_execute_pool(sql, Vec::new(), pool);
    exec("INSERT INTO ow_item (id, name) VALUES (1, 'before')")
        .await
        .unwrap();
    mk.fills.insert("ow_item.qty".into(), "5".into());
    let made = super::super::make::make(&dir, &dir, &models(json!([id, name, qty])), &mk)
        .unwrap()
        .unwrap();
    let expand = stem(&made.path);
    let up_to = Options {
        up_to: Some(expand.clone()),
        ..opts()
    };
    migrate(pool, &dir, &up_to).await.unwrap();
    // The old release's insert: it knows no `qty`.
    exec("INSERT INTO ow_item (id, name) VALUES (2, 'old code')")
        .await
        .unwrap_or_else(|e| panic!("{b:?}: an old writer fails after expand: {e}"));
    let qty_of = || async {
        raw_query_pool::<(i64, i64)>("SELECT id, qty FROM ow_item ORDER BY id", Vec::new(), pool)
            .await
            .unwrap()
    };
    assert_eq!(qty_of().await, [(1, 5), (2, 5)], "{b:?}");
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, [stem(&made.written[1])], "{b:?}");
    let e = exec("INSERT INTO ow_item (id, name) VALUES (3, 'old code')").await;
    assert!(e.is_err(), "{b:?}: the contract file left a default");
    exec("INSERT INTO ow_item (id, name, qty) VALUES (3, 'new code', 9)")
        .await
        .unwrap();
    // Rolling the contract back puts the default back.
    downgrade_to(pool, &dir, &expand, &opts()).await.unwrap();
    exec("INSERT INTO ow_item (id, name) VALUES (4, 'old again')")
        .await
        .unwrap_or_else(|e| panic!("{b:?}: the contract's rollback left no default: {e}"));
    assert_eq!(qty_of().await, [(1, 5), (2, 5), (3, 9), (4, 5)], "{b:?}");
    downgrade_to(pool, &dir, &stem(&first.path), &opts())
        .await
        .unwrap();
    assert_eq!(columns(pool, "ow_item").await, ["id", "name"], "{b:?}");
    let ids: Vec<(i64,)> = raw_query_pool("SELECT id FROM ow_item ORDER BY id", Vec::new(), pool)
        .await
        .unwrap();
    assert_eq!(ids, [(1,), (2,), (3,), (4,)], "{b:?}: window rows survive");
}

/// `--fill` on a nullable and on a defaulted column fills the rows already
/// there in the expand file; a NOT NULL column with no default still keeps
/// its fill default until the contract file.
async fn a_fill_on_nullable_and_defaulted_columns_applies(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let models = |fields: Value| -> crate::migrate::snapshot::SchemaSnapshot {
        serde_json::from_value(json!({"tables": [{"name": "fn_item", "model": "FnItem",
            "fields": fields}]}))
        .unwrap()
    };
    let field = |name: &str, extra: Value| {
        let mut f = json!({"name": name, "column": name, "ty": "i64", "nullable": false,
            "primary_key": false});
        for (k, v) in extra.as_object().unwrap() {
            f[k] = v.clone();
        }
        f
    };
    let id = field("id", json!({"primary_key": true}));
    let src = field(
        "src",
        json!({"ty": "string", "max_length": 20, "nullable": true}),
    );
    let st = field(
        "st",
        json!({"ty": "string", "max_length": 20, "default": "'new'"}),
    );
    let qty = field("qty", json!({}));
    let mut mk = super::super::make::MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        ..super::super::make::MakeOptions::default()
    };
    super::super::make::make(&dir, &dir, &models(json!([id])), &mk)
        .unwrap()
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    let exec = |sql: &'static str| raw_execute_pool(sql, Vec::new(), pool);
    exec("INSERT INTO fn_item (id) VALUES (1)").await.unwrap();
    mk.fills.insert("fn_item.src".into(), "'legacy'".into());
    mk.fills.insert("fn_item.st".into(), "'old'".into());
    let made = super::super::make::make(&dir, &dir, &models(json!([id, src, st])), &mk)
        .unwrap_or_else(|e| panic!("{b:?}: {e}"))
        .unwrap();
    assert_eq!(made.written.len(), 1, "{b:?}: no contract file: {made:?}");
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    exec("INSERT INTO fn_item (id) VALUES (2)").await.unwrap();
    mk.fills.clear();
    mk.fills.insert("fn_item.qty".into(), "5".into());
    let made = super::super::make::make(&dir, &dir, &models(json!([id, src, st, qty])), &mk)
        .unwrap()
        .unwrap();
    assert_eq!(made.written.len(), 2, "{b:?}: qty still splits: {made:?}");
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    exec("INSERT INTO fn_item (id, qty) VALUES (3, 9)")
        .await
        .unwrap();
    let rows: Vec<(i64, Option<String>, String, i64)> = raw_query_pool(
        "SELECT id, src, st, qty FROM fn_item ORDER BY id",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (1, Some("legacy".to_owned()), "old".to_owned(), 5),
            (2, None, "new".to_owned(), 5),
            (3, None, "new".to_owned(), 9)
        ],
        "{b:?}"
    );
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// A fill on a column whose model default is `now()` fills the rows
/// already there with the fill, not today; new rows get today.
async fn a_fill_beats_a_typed_model_default(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let models = |fields: Value| -> crate::migrate::snapshot::SchemaSnapshot {
        serde_json::from_value(json!({"tables": [{"name": "fd_item", "model": "FdItem",
            "fields": fields}]}))
        .unwrap()
    };
    let id = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false,
        "primary_key": true});
    let d = json!({"name": "d", "column": "d", "ty": "date", "nullable": false,
        "primary_key": false, "default": "now()"});
    let mut mk = super::super::make::MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        ..super::super::make::MakeOptions::default()
    };
    super::super::make::make(&dir, &dir, &models(json!([id])), &mk)
        .unwrap()
        .unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool("INSERT INTO fd_item (id) VALUES (1)", Vec::new(), pool)
        .await
        .unwrap();
    mk.fills.insert("fd_item.d".into(), "'2020-01-01'".into());
    super::super::make::make(&dir, &dir, &models(json!([id, d])), &mk)
        .unwrap_or_else(|e| panic!("{b:?}: {e}"))
        .unwrap();
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    raw_execute_pool("INSERT INTO fd_item (id) VALUES (2)", Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: the model default is back: {e}"));
    let rows: Vec<(i64, String)> = raw_query_pool(
        "SELECT id, CAST(d AS CHAR(10)) FROM fd_item ORDER BY id",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(rows[0], (1, "2020-01-01".to_owned()), "{b:?}");
    assert_ne!(rows[1].1, "2020-01-01", "{b:?}: new rows get today");
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

// ---- library chains ----

/// The library's `lb_item` and the project's `lb_order` pointing at it;
/// `note` comes in a second engine v1 file.
fn lb_models(note: bool) -> crate::migrate::snapshot::SchemaSnapshot {
    let id = v1_field(
        "id",
        "i64",
        json!({"primary_key": true, "auto": true, "nullable": false}),
    );
    let mut item = vec![
        id.clone(),
        v1_field(
            "name",
            "string",
            json!({"max_length": 40, "nullable": false, "default": "'x'"}),
        ),
        v1_field(
            "doc",
            "json",
            json!({"nullable": false, "default": "'{}'::jsonb"}),
        ),
    ];
    if note {
        item.push(v1_field("note", "string", json!({"max_length": 40})));
    }
    serde_json::from_value(json!({"tables": [
        {"name": "lb_item", "model": "LbItem", "fields": item},
        {"name": "lb_order", "model": "LbOrder", "fields": [id,
            v1_field("item_id", "i64", json!({"nullable": false,
                "fk": {"kind": "fk", "to": "lb_item", "on": "id", "on_delete": "CASCADE"}}))]},
    ]}))
    .unwrap()
}

/// The library's chain as its author writes it: `make --adopt` over its
/// own models, in a checkout of its own.
fn lb_library(models: &crate::migrate::snapshot::SchemaSnapshot) -> Library {
    let author = tempfile::tempdir().unwrap();
    let folder = author.path().join("lb").join("migrations");
    fs::create_dir_all(&folder).unwrap();
    let mut mine = models.clone();
    mine.tables.retain(|t| t.name.starts_with("lb_item"));
    let o = super::super::make::MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        adopt: true,
        ..super::super::make::MakeOptions::default()
    };
    let made = super::super::make::make(&author.path().join("migrations"), &folder, &mine, &o)
        .unwrap()
        .unwrap();
    let files: Vec<(&'static str, &'static str)> = made
        .written
        .iter()
        .map(|p| {
            let stem = p.file_stem().unwrap().to_str().unwrap().to_owned();
            let text = fs::read_to_string(p).unwrap();
            (&*stem.leak(), &*text.leak())
        })
        .collect();
    Library::new("lb-lib", "1.0.0", &files).unwrap()
}

/// A v1 project whose chain made a library's table file by file: the
/// marker keeps it out of `adopt`'s checkpoint, the library's first file
/// adopts it with no drift, and the project's FK waits for it.
async fn a_library_chain_takes_over_after_v1(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    crate::migrate::make::make_migrations_from(&dir, &lb_models(false), None).unwrap();
    crate::migrate::make::make_migrations_from(&dir, &lb_models(true), None).unwrap();
    migrate::migrate(pool, &dir).await.unwrap();
    let lib = lb_library(&lb_models(true));
    assert!(lib.sync(&dir).unwrap().marker_only);
    let report = adopt::adopt(&dir, backend_of(pool)).unwrap();
    let cp: Value = serde_json::from_str(&fs::read_to_string(&report.written[0]).unwrap()).unwrap();
    assert!(
        cp["state"]["tables"].get("lb_item").is_none(),
        "{b:?}: {cp:#}"
    );
    assert_eq!(cp["depends_on"], json!(["lb:0001_initial"]), "{b:?}");
    lib.sync(&dir).unwrap();
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(
        rep.applied.iter().any(|a| a.contains("0001_initial")),
        "{b:?}: {rep:?}"
    );
    let kinds = Ledger::default_names()
        .event_kinds(pool, ("lb", "0001_initial"))
        .await
        .unwrap();
    assert!(kinds.contains(&"applied".to_owned()), "{b:?}: {kinds:?}");
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    // The next run has nothing to do.
    assert!(migrate(pool, &dir, &opts())
        .await
        .unwrap()
        .applied
        .is_empty());
}

const LB_NOTE: &str = r#"{"engine": 2, "format": 1, "id": "0001_initial", "app": "lbr", "target": "tenant",
  "parents": [], "operations": [{"op": "adopt_table", "v": 1, "table": {"name": "lbr_note",
  "scope": "tenant", "fields": [{"column": "id", "ty": "i64", "primary_key": true,
  "nullable": false}]}}]}"#;

// The library this test binary links for app `lbr`.
crate::register_library!(&[("0001_initial", LB_NOTE)]);

/// Migrate a project with an app folder (`library`: the linked `lbr`
/// library's, synced; else a project app `pa`), delete it, add a project
/// file: the run's result.
async fn run_after_deleting_a_folder(b: B, library: bool) -> Option<Result<Report, RunError>> {
    let db = fresh(b).await?;
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let t = json!([{"op": "create_table", "v": 1, "table": {"name": "lb_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(&dir, "0001_t", &v2("0001_t", &[], t));
    if library {
        let lib = Library::registered("lbr").unwrap().unwrap();
        lib.sync(&dir).unwrap();
    } else {
        let f = LB_NOTE
            .replace("lbr", "pa")
            .replace("adopt_table", "create_table");
        let f: Value = serde_json::from_str(&f).unwrap();
        put(
            &root.path().join("pa").join("migrations"),
            "0001_initial",
            &f,
        );
    }
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let app = if library { "lbr" } else { "pa" };
    fs::remove_dir_all(root.path().join(app)).unwrap();
    let n = json!([{"op": "add_column", "v": 1, "table": "lb_t",
        "column": {"column": "n", "ty": "i32", "nullable": true}}]);
    put(&dir, "0002_n", &v2("0002_n", &["0001_t"], n));
    Some(migrate(pool, &dir, &opts()).await)
}

/// A linked library whose folder is gone leaves rows no file names: the run
/// warns and goes on with the project's own pending files.
async fn a_removed_library_only_warns(b: B) {
    let Some(rep) = run_after_deleting_a_folder(b, true).await else {
        return;
    };
    let rep = rep.unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0002_n"], "{b:?}");
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.contains("lbr:0001_initial") && w.contains("left alone")),
        "{b:?}: {:?}",
        rep.warnings
    );
}

/// A project app's deleted folder is no library: its rows still refuse the run.
async fn a_deleted_app_folder_still_refuses(b: B) {
    let Some(rep) = run_after_deleting_a_folder(b, false).await else {
        return;
    };
    let e = rep.expect_err("a deleted project app refuses");
    assert!(
        e.to_string().contains("pa:0001_initial") && e.to_string().contains("pending"),
        "{b:?}: {e}"
    );
}

per_backend!(
    a_library_chain_takes_over_after_v1,
    a_removed_library_only_warns,
    a_deleted_app_folder_still_refuses,
    old_writer_survives_expand,
    a_fill_on_nullable_and_defaulted_columns_applies,
    a_fill_beats_a_typed_model_default,
    a_model_on_the_through_table_owns_it,
    apply_rollback_reapply,
    embedded_runs_system_chain_and_apps,
    embedded_refusals_write_nothing,
    edited_file_and_stored_body,
    crash_and_resume,
    runs_exclude_each_other,
    adopt_and_switch,
    adopt_refuses_a_stopped_v1_run,
    adopt_switch_cases,
    switch_renames_and_fresh_matches,
    three_replicas_one_migrates,
    stop_mid_run_then_resume,
    defaults_pass_check_online,
    two_apps_two_ledgers,
    project_owns_a_framework_table,
    a_range_check_on_a_reserved_name,
    a_generic_pivot_applies_and_rolls_back,
    a_rename_keeps_the_data,
    an_fk_target_column_change_moves_the_fk,
    example_a_upgrade_downgrade_fresh,
    a_failure_after_the_data_write_rolls_back,
    missing_steps_run_nothing,
    a_swallowed_error_rolls_the_unit_back,
    the_escape_guard_refuses_pools,
    a_blocked_data_unit_times_out,
    dry_runs_never_write,
    down_to_follows_the_ledger,
    a_cut_off_rollback_resumes_by_probe,
    a_cut_before_rollback_begins_keeps_its_count,
    a_crash_while_forgetting_keeps_the_row,
    a_resumed_failed_row_runs,
    a_newer_plan_leaves_boot_and_status_working,
    a_newer_plan_refuses_resume_and_rollback,
    a_newer_state_is_left_alone_and_refused,
    rollback_is_planned_up_front,
    custom_ledgers_keep_their_names,
    an_invalid_index_left_by_a_drop_is_dropped_again,
    drift_sees_a_constraint_kind,
    a_rolled_back_drop_keeps_its_pg_names,
    an_fk_over_orphan_rows_is_refused,
    a_hand_made_table_names_adopt_table,
    drift_sees_an_fk_on_update,
    a_dropped_run_frees_the_lock,
    a_rust_step_runs_both_ways,
    rust_step_guards,
    unit_scoped_statements_run,
    a_panicking_step_is_resumable,
    a_missing_rust_step_runs_nothing,
    a_changed_step_is_warned_or_refused,
    a_changed_step_is_accepted_in_its_own_database,
    an_old_step_hash_is_renewed,
    the_testing_helper_runs_a_step,
    the_testing_helper_runs_a_step_of_each_target,
    a_required_column_on_a_table_of_the_same_file,
    a_generated_column_on_a_table_with_rows,
    drift_covers_every_chain_of_the_database,
    the_testing_helper_after_a_squash_and_in_parallel,
    example_d_unit_kills,
    example_d_mid_batch_kills,
    example_d_lost_acks,
    sparse_keys_take_two_batches,
    a_batch_must_advance,
    a_string_key_advances_by_collation,
    a_uuid_key_walks_every_row,
    max_duration_stops_between_batches,
    a_shutdown_stops_between_batches,
    a_lost_unit_ack_counts_as_done,
    a_dead_ddl_session_is_reaped_with_the_migrate_roles_rights,
    a_cut_off_validate_runs_again,
    any_other_partial_is_refused_and_the_ledger_untouched,
    a_waiter_exits_when_the_holders_heartbeat_is_stale,
    a_hung_sqlite_holder_with_the_write_lock_stops_the_waiter,
    a_killed_lock_backend_stops_the_run_by_fencing,
    a_lost_lock_stops_its_holder,
    a_gone_thread_of_another_login_is_gone,
    a_cut_reverse_unit_names_dbmigrate_down,
    pool_session_state_is_unchanged_after_migrate,
    a_long_move_warns_w011,
    the_heartbeat_ticks_during_a_long_unit,
    a_long_tx_unit_does_not_age_the_heartbeat,
    a_silent_lock_session_stops_the_run,
    a_silent_mysql_lock_session_frees_the_lock,
    a_pg_backend_running_something_else_is_not_reaped,
    a_recycled_thread_id_is_never_killed,
    nulls_written_since_block_the_rollback,
    example_d_rolls_back_from_mid_batch,
    unknown_rows_from_a_newer_binary,
    undo_skips_edited_rows_and_keeps_app_rows,
    undo_restores_every_column_type,
    apply_one_app_runs_its_ancestors_only,
    an_id_two_apps_share_is_refused,
    a_verified_restore_rolls_back_a_drop,
    a_failed_mysql_reverse_ddl_resumes_by_probe,
    a_blocked_add_column_gives_up_after_the_lock_timeout,
    apply_rollback_cycles_leave_nothing_stale,
    an_archived_drop_rolls_back_with_its_data,
    a_restore_indexes_its_archive_first,
    a_batched_sql_down_undoes_every_batch,
    resume_forward_goes_forward_again,
    a_merged_unit_rolls_back_whole,
    an_unreadable_old_plan_is_refused,
    resume_forward_brings_a_merged_unit_back,
    a_short_old_rollback_says_what_stays,
    a_restart_or_accepted_failover_is_not_reaped,
    schema_scopes_on_one_pool_lock_apart,
    max_batches_per_run_binds_the_cli_only,
    a_held_lock_is_retried,
    a_waiter_finishes_a_killed_move,
    squash_a_thirty_file_chain,
    squash_rollback_stops_at_the_checkpoint,
    commuting_branches_in_either_order,
    fast_fresh_matches_full_replay,
    random_ops_render_to_their_state,
    adopt_table_verifies_or_creates,
    portable_defaults_render_per_backend,
    v1_framework_tables_adopt_cleanly,
    old_framework_fks_repair_then_switch,
    v1_repairs_old_framework_fks,
    adopt_column_verifies_adds_or_refuses,
    adopt_column_indexes_verify_or_create,
    every_database_and_database_targets,
    aliases_run_in_dependency_order,
    down_to_on_an_empty_database_creates_no_ledger,
    fresh_skip_survives_resume_and_rollback,
    a_view_is_not_read_as_a_table,
    a_hand_added_column_gets_its_missing_index,
    upgrade_from_0_69_runs_no_ddl,
    the_staff_seed_grants_only_the_managed_staff_role,
    a_v1_upgrade_copies_joined_at,
    cli_apply_stops_on_a_shutdown,
    a_targeted_apply_resumes_a_stopped_file,
    previews_a_batch_before_its_table_exists,
    a_boot_waiter_outlasts_the_flat_lock_timeout,
    a_squash_marker_rolls_back_what_follows,
    rollback_preflight_sees_narrowing_and_partial_uniques,
    every_rollback_blocker_is_printed,
    a_raw_op_with_a_state_probe_rolls_back,
    a_second_squash_replaces_only_real_files,
    a_default_only_change_checks_the_real_type,
    a_v1_many_to_many_project_adopts_and_makes,
    a_composite_fk_applies_and_rolls_back,
    a_marker_over_another_apps_row_rolls_back,
    down_into_a_kept_squash_applies_again,
    rollback_preflight_follows_renames_and_data_steps,
    a_case_insensitive_rollback_probes_folded_duplicates,
    a_squash_with_a_cross_app_fk_installs_fresh,
    a_cut_off_fast_fresh_install_finishes,
    a_rolled_back_fast_fresh_install_applies_with_sql,
    a_new_file_before_a_fast_fresh_tip_runs_its_sql,
    a_boot_waiter_waits_while_a_dead_row_is_taken_over,
    a_lock_waiter_stops_on_a_shutdown,
    a_shutdown_stops_an_unbatched_undo,
    a_rebuild_keeps_triggers_and_views,
    a_case_insensitive_column_has_no_drift,
    a_batched_delete_step_advances,
    a_partial_unranged_batched_down_is_refused,
    a_column_archived_twice_gets_two_archives,
    an_adopt_with_a_cross_app_fk_installs_fresh,
    a_squash_over_an_existing_table_is_refused_before_any_write,
    a_squash_installs_its_extension_and_raw_sql_fresh,
    a_missing_dir_never_boots_engine_v1,
    down_stops_on_a_shutdown_and_records_it,
    cli_exit_codes_tell_retry_from_fix,
    a_ddl_unit_outlives_the_database_statement_timeout,
    boot_wait_opens_once_another_pool_applies,
    boot_wait_waits_for_each_configured_database,
    a_failed_data_step_is_a_failure_not_a_refusal,
    undo_restores_generated_and_sealed_columns,
    every_insert_moves_the_sequence,
    a_step_refuses_a_value_past_its_limit,
    a_mysql_trigger_needs_super_under_the_binary_log,
);

// ---- bug hunt round 2 (item 31) ----

/// Holds the lock a while before the holder reaches a dead run's row.
#[crate::data_step(app = "aslow", id = "sleep_v1")]
impl SleepV1 {
    async fn up(_ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        // Well past the waiter's staleness plus its confirm window.
        tokio::time::sleep(Duration::from_millis(5000)).await;
        Ok(batch.done())
    }
}

/// A killed run left `0002_bio` running with an old heartbeat; the next
/// holder works on another app first. A booting waiter keeps waiting: the
/// holder keeps the dead row's heartbeat fresh from the lock on (6.11), and
/// on SQLite its long unit, which blocks the beat, holds the write lock.
async fn a_boot_waiter_waits_while_a_dead_row_is_taken_over(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (root, dir) = author_only();
    crashed_bio(pool, &dir).await;
    raw_execute_pool(
        &format!(
            "UPDATE {} SET state = 'running', heartbeat_at = '2000-01-01 00:00:00' \
             WHERE id = '0002_bio'",
            Ledger::default_names().table
        ),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let slow = json!({"engine": 2, "format": 1, "id": "0001_slow", "app": "aslow",
        "parents": [], "target": "tenant",
        "operations": [{"op": "data_rust", "v": 1, "id": "sleep_v1",
            "tables": {"read": []}, "down": {"noop": "test"},
            "allow": [{"code": "MV2-E028", "reason": "test"}]}]});
    put(
        &root.path().join("aslow").join("migrations"),
        "0001_slow",
        &slow,
    );
    let hpool = Pool::connect(&db.url).await.unwrap();
    // Beats well inside the waiter's staleness, as 30 s does inside 120 s.
    let plain = Options {
        heartbeat_every: Some(Duration::from_millis(200)),
        ..opts()
    };
    let holder = migrate(&hpool, &dir, &plain);
    let booting = Options {
        stale_after: Some(Duration::from_secs(2)),
        ..opts()
    };
    let waiter = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        migrate(pool, &dir, &booting).await
    };
    let (held, waited) = tokio::join!(holder, waiter);
    let held = held.unwrap_or_else(|e| panic!("{b:?} holder: {e}"));
    assert!(
        held.applied.iter().any(|a| a.ends_with("0002_bio")),
        "{held:?}"
    );
    let waited = waited.unwrap_or_else(|e| panic!("{b:?} waiter: {e}"));
    assert!(waited.applied.is_empty(), "{waited:?}");
    hpool.close().await;
}

/// A shutdown signal while waiting for the lock ends the wait at once and
/// runs nothing, boot waiter or CLI (6.11).
async fn a_lock_waiter_stops_on_a_shutdown(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = project();
    for stale_after in [Some(Duration::from_secs(60)), None] {
        let (held_tx, held) = oneshot::channel::<()>();
        let (go_tx, go) = oneshot::channel::<()>();
        let hpool = Pool::connect(&db.url).await.unwrap();
        let holder = tokio::spawn(async move {
            migrate::with_migrate_lock_held_v2(&hpool, &LockScope::Session, || async move {
                held_tx.send(()).unwrap();
                let _ = go.await;
                Ok(())
            })
            .await
            .unwrap();
            hpool.close().await;
        });
        held.await.unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let o = Options {
            stale_after,
            stop: Some(stop.clone()),
            ..opts()
        };
        let signal = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.store(true, atomic::Ordering::SeqCst);
        };
        let waited = async {
            tokio::time::timeout(
                Duration::from_secs(5),
                migrate::with_lock_timeout(Duration::from_secs(30), migrate(&db.pool, &dir, &o)),
            )
            .await
        };
        let ((), waited) = tokio::join!(signal, waited);
        let rep = waited
            .unwrap_or_else(|_| panic!("{b:?} {stale_after:?}: still waiting after the signal"))
            .unwrap();
        assert!(
            rep.stopped
                .as_deref()
                .is_some_and(|w| w.contains("waited for the lock")),
            "{rep:?}"
        );
        assert!(rep.applied.is_empty(), "{rep:?}");
        go_tx.send(()).unwrap();
        holder.await.unwrap();
    }
    assert!(columns(&db.pool, "rv_author").await.is_empty());
}

/// A SQLite rebuild keeps the table's triggers and a view naming it, as
/// engine v1 does.
async fn a_rebuild_keeps_triggers_and_views(b: B) {
    if b != B::Lite {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    for sql in [
        "CREATE TABLE rv_log (name TEXT)",
        "CREATE TRIGGER rv_author_log AFTER INSERT ON rv_author \
         BEGIN INSERT INTO rv_log (name) VALUES (new.name); END",
    ] {
        raw_execute_pool(sql, Vec::new(), pool).await.unwrap();
    }
    let check = |id: &str, parent: &str, name: &str, expr: &str| {
        v2(
            id,
            &[parent],
            json!([{"op": "add_check", "v": 1, "table": "rv_author", "name": name, "expr": expr}]),
        )
    };
    put(
        &dir,
        "0002_chk",
        &check("0002_chk", "0001_author", "rv_author_id_ck", "id > 0"),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    let triggers = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'";
    assert_eq!(
        count(pool, triggers).await,
        1,
        "the rebuild dropped the trigger"
    );
    raw_execute_pool(
        "CREATE VIEW rv_names AS SELECT name FROM rv_author",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    put(
        &dir,
        "0003_chk",
        &check(
            "0003_chk",
            "0002_chk",
            "rv_author_id_max_ck",
            "id < 1000000",
        ),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("a view naming the table: {e}"));
    raw_execute_pool(
        "INSERT INTO rv_author (id, name) VALUES (1, 'a')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(count(pool, "SELECT COUNT(*) FROM rv_log").await, 1);
    assert_eq!(count(pool, "SELECT COUNT(*) FROM rv_names").await, 1);
}

/// A case-insensitive string column reads back as the type it was made
/// with: no drift (MySQL's charset and collation comments are no type).
async fn a_case_insensitive_column_has_no_drift(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_ci",
        &v2(
            "0001_ci",
            &[],
            json!([{"op": "create_extension", "v": 1, "name": "citext",
                    "skipped_on": ["mysql", "sqlite"]},
                {"op": "create_table", "v": 1, "table": {"name": "ci_d", "scope": "tenant",
                    "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                               {"column": "email", "ty": "string", "max_length": 100,
                                "nullable": true, "case_insensitive": true},
                               {"column": "bio", "ty": "string", "nullable": true,
                                "case_insensitive": true}]}}]),
        ),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// Deletes the rows of its batch: the next cursor has no row below it.
#[crate::data_step(app = "steps", id = "purge_v1")]
impl PurgeV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("ed_user")?;
        let mut q = t.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q
            .limit(i64::try_from(batch.size()).unwrap_or(i64::MAX))
            .fetch(ctx)
            .await?;
        let last = rows.last().and_then(|r| r.key("id"));
        if let Some(hi) = &last {
            let mut d = t.query().filter_lte("id", hi.clone());
            if let Some(lo) = batch.lo() {
                d = d.filter_gt("id", lo.clone());
            }
            d.delete(ctx).await?;
        }
        Ok(batch.advance_to(last))
    }
}

/// A batched step that deletes what it read advances by key, not by the
/// rows left in its range.
async fn a_batched_delete_step_advances(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = ed_project(pool, &[1, 2, 3, 4, 5]).await;
    let purge = json!({"op": "data_rust", "v": 1, "id": "purge_v1",
        "tables": {"read": ["ed_user"], "write": ["ed_user"]},
        "batch": {"table": "ed_user", "key": "id", "size": 2},
        "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]});
    put(
        &dir,
        "0002_purge",
        &vs("0002_purge", &["0001_user"], json!([purge])),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(count(pool, "SELECT COUNT(*) FROM ed_user").await, 0);
}

/// A batched data_sql stopped part way whose down has no `{{batch_range}}`
/// does not roll back: it would undo rows the forward never reached.
async fn a_partial_unranged_batched_down_is_refused(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=5).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    let mut mark = batched_sql(1);
    mark["batch"]["max_batches_per_run"] = json!(2);
    mark["down"] = json!({"any": "UPDATE {{t:ed_user}} SET {{c:street}} = NULL"});
    mark.as_object_mut().unwrap().remove("allow");
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([mark])),
    );
    let cli = Options {
        per_run_limits: true,
        ..Options::default()
    };
    let rep = migrate(pool, &dir, &cli).await.unwrap();
    assert!(rep.stopped.is_some(), "{rep:?}");
    let e = downgrade(pool, &dir, 1, &opts())
        .await
        .expect_err("an unranged down after a partial forward");
    assert!(e.to_string().contains("batch_range"), "{e}");
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM ed_user WHERE street IS NULL").await,
        0,
        "{b:?}: untouched rows were changed"
    );
}

/// A column dropped with an archive, re-added and dropped again gets a
/// second archive; rolling back the second drop refills its own values.
async fn a_column_archived_twice_gets_two_archives(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let code = json!({"column": "code", "ty": "string", "max_length": 10, "nullable": true});
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "a2_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}, code]}});
    let drop = json!({"op": "drop_column", "v": 1, "table": "a2_t", "column": "code",
        "restore": "archive", "was": code});
    let add = json!({"op": "add_column", "v": 1, "table": "a2_t", "column": code});
    put(&dir, "0001_t", &v2("0001_t", &[], json!([create])));
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO a2_t (id, code) VALUES (1, 'old')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    put(
        &dir,
        "0002_drop",
        &v2("0002_drop", &["0001_t"], json!([drop])),
    );
    put(
        &dir,
        "0003_add",
        &v2("0003_add", &["0002_drop"], json!([add])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "UPDATE a2_t SET code = 'new' WHERE id = 1",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    put(
        &dir,
        "0004_drop",
        &v2("0004_drop", &["0003_add"], json!([drop])),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    let r: Vec<(String,)> =
        sql::raw_query_pool("SELECT code FROM a2_t WHERE id = 1", Vec::new(), pool)
            .await
            .unwrap();
    assert_eq!(r, [("new".to_owned(),)], "{b:?}");
}

/// Legacy SQLite datetime text is swept before the first data unit, so a
/// range filter in the step sees it (5.5).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_sweep_runs_before_the_first_data_unit() {
    let Some(db) = fresh(B::Lite).await else {
        return;
    };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let ev = json!({"op": "create_table", "v": 1, "table": {"name": "sw_ev", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "at", "ty": "datetime", "nullable": true},
                   {"column": "late", "ty": "bool", "nullable": true}]}});
    put(&dir, "0001_ev", &v2("0001_ev", &[], json!([ev])));
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO sw_ev (id, at) VALUES (1, '2024-01-01 10:00:00')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let step = json!({"op": "data_sql", "v": 1, "id": "late_v1",
        "tables": {"read": ["sw_ev"], "write": ["sw_ev.late"]},
        "up": {"any": "UPDATE {{t:sw_ev}} SET {{c:late}} = TRUE WHERE {{c:at}} >= {{?}}"},
        "binds": [{"ty": "datetime", "value": "2024-01-01T00:00:00Z"}],
        "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]});
    put(
        &dir,
        "0002_late",
        &v2("0002_late", &["0001_ev"], json!([step])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM sw_ev WHERE late = 1").await,
        1
    );
}

/// A 30-file chain with data ops: five tables, columns and indexes, a seed
/// kept for fresh installs, and backfills that fresh installs skip.
fn thirty_files(dir: &Path) {
    let mut parent: Option<String> = None;
    for i in 1..=30usize {
        let id = format!("{i:04}_s{i}");
        let t = format!("sq_t{}", (i - 1) % 5);
        let ops = match i {
            1..=5 => json!([{"op": "create_table", "v": 1, "table": {"name": t, "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                           {"column": "code", "ty": "string", "max_length": 20, "nullable": true}]}}]),
            6 => {
                json!([{"op": "create_table", "v": 1, "table": {"name": "sq_lookup", "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                           {"column": "label", "ty": "string", "max_length": 20, "nullable": true}]}},
                {"op": "data_sql", "v": 1, "id": "seed_v1", "tables": {"write": ["sq_lookup"]},
                 "up": {"any": "INSERT INTO {{t:sq_lookup}} ({{c:id}}, {{c:label}}) VALUES (1, 'one'), (2, 'two')"},
                 "down": {"any": "DELETE FROM {{t:sq_lookup}}"}}])
            }
            i if i % 3 == 0 => json!([{"op": "add_column", "v": 1, "table": t,
                "column": {"column": format!("c{i}"), "ty": "i32", "nullable": true}},
                {"op": "data_sql", "v": 1, "id": format!("fill{i}_v1"), "tables": {"write": [format!("{t}.c{i}")]},
                 "up": {"any": format!("UPDATE {{{{t:{t}}}}} SET {{{{c:c{i}}}}} = 1")},
                 "down": {"noop": "the column goes with the rollback"}, "on_fresh": "skip",
                 "allow": [{"code": "MV2-E028", "reason": "test"}]}]),
            i if i % 3 == 1 => json!([{"op": "add_index", "v": 1, "table": t,
                "name": format!("sq_ix{i}"), "columns": ["code"]}]),
            i => json!([{"op": "add_column", "v": 1, "table": t,
                "column": {"column": format!("c{i}"), "ty": "string", "max_length": 10, "nullable": true}}]),
        };
        let parents: Vec<&str> = parent.iter().map(String::as_str).collect();
        put(dir, &id, &v2(&id, &parents, ops));
        parent = Some(id);
    }
}

/// Every table's columns, indexes and checks, column order ignored (4.5).
async fn catalog(pool: &Pool, tables: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for t in tables {
        let mut live = shape(pool, t).await;
        live.columns.sort_by(|a, b| a.name.cmp(&b.name));
        out.push(format!("{live:?}"));
    }
    out
}

/// Squash (9.6): an existing database records the checkpoint with no SQL;
/// a fresh one installs it and runs the kept seed, with the same catalog
/// as the full replay; a partial one is refused with the missing ids;
/// after prune, rollback stops at the checkpoint.
async fn squash_a_thirty_file_chain(b: B) {
    let Some(full) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    thirty_files(&dir);
    migrate(&full.pool, &dir, &opts()).await.unwrap();
    let partial = fresh(b).await.unwrap();
    migrate(
        &partial.pool,
        &dir,
        &Options {
            up_to: Some("0010_s10".into()),
            ..opts()
        },
    )
    .await
    .unwrap();
    let path = squash::squash(&dir, &dir, "project", "0001_s1", "0030_s30").unwrap();
    assert_eq!(path, dir.join("0030_squash.json"));
    // The existing database: the checkpoint is recorded, nothing runs.
    let rep = migrate(&full.pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0030_squash"]);
    let row = Ledger::default_names()
        .rows(&full.pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == "0030_squash")
        .unwrap();
    assert!(row.units().unwrap().is_empty(), "{:?}", row.unit_plan);
    // A fresh database: the checkpoint installs the same catalog and the seed.
    let installed = fresh(b).await.unwrap();
    assert_eq!(
        migrate(&installed.pool, &dir, &opts())
            .await
            .unwrap()
            .applied,
        ["0030_squash"]
    );
    let tables = ["sq_t0", "sq_t1", "sq_t2", "sq_t3", "sq_t4", "sq_lookup"];
    assert_eq!(
        catalog(&full.pool, &tables).await,
        catalog(&installed.pool, &tables).await,
        "{b:?}"
    );
    let seeded = |p: &Pool| {
        let p = p.clone();
        async move {
            let r: Vec<(i64,)> =
                sql::raw_query_pool("SELECT COUNT(*) FROM sq_lookup", Vec::new(), &p)
                    .await
                    .unwrap();
            r[0].0
        }
    };
    assert_eq!(seeded(&installed.pool).await, 2);
    // Part of the range applied, files kept: the rest runs from them, then
    // the marker (item 30); after prune it is refused.
    let rep = migrate(&partial.pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied.len(), 21, "{:?}", rep.applied);
    assert_eq!(rep.applied.last().map(String::as_str), Some("0030_squash"));
    assert_eq!(
        catalog(&full.pool, &tables).await,
        catalog(&partial.pool, &tables).await,
        "{b:?}"
    );
}

/// After squash and prune, a database that ran the replaced files and one
/// installed from the checkpoint roll back the later file, then stop at
/// the checkpoint (the squash floor).
async fn squash_rollback_stops_at_the_checkpoint(b: B) {
    let Some(full) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    thirty_files(&dir);
    migrate(&full.pool, &dir, &opts()).await.unwrap();
    squash::squash(&dir, &dir, "project", "0001_s1", "0030_s30").unwrap();
    let installed = fresh(b).await.unwrap();
    put(
        &dir,
        "0031_more",
        &v2(
            "0031_more",
            &["0030_s30"],
            json!([{"op": "add_column", "v": 1, "table": "sq_t0",
                "column": {"column": "late", "ty": "i32", "nullable": true}}]),
        ),
    );
    for db in [&full, &installed] {
        migrate(&db.pool, &dir, &opts()).await.unwrap();
    }
    let removed = squash::prune(&dir, &dir, "0030_squash", &PruneGate::Assumed).unwrap();
    assert_eq!(removed.len(), 30);
    for db in [&full, &installed] {
        assert_eq!(
            downgrade(&db.pool, &dir, 1, &opts())
                .await
                .unwrap()
                .rolled_back,
            ["0031_more"]
        );
        assert_eq!(
            code(downgrade(&db.pool, &dir, 1, &opts()).await),
            Code::Floor
        );
    }
}

/// Branches that commute, merged, applied in either order give one catalog
/// (column order ignored, 4.5).
async fn commuting_branches_in_either_order(b: B) {
    let base = || {
        v2(
            "0001_base",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "cm_t", "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        )
    };
    let side = |id: &str, c: &str| {
        v2(
            id,
            &["0001_base"],
            json!([{"op": "add_column", "v": 1, "table": "cm_t",
                "column": {"column": c, "ty": "i32", "nullable": true}},
                {"op": "add_index", "v": 1, "table": "cm_t", "name": format!("cm_{c}_idx"),
                 "columns": [c]}]),
        )
    };
    let root = tempfile::tempdir().unwrap();
    let only = |name: &str, extra: &[(&str, Value)]| {
        let d = root.path().join(name).join("migrations");
        put(&d, "0001_base", &base());
        for (id, v) in extra {
            put(&d, id, v);
        }
        d
    };
    let left = only("l", &[("0002_left", side("0002_left", "lc"))]);
    let right = only("r", &[("0002_right", side("0002_right", "rc"))]);
    let merged = only(
        "m",
        &[
            ("0002_left", side("0002_left", "lc")),
            ("0002_right", side("0002_right", "rc")),
            (
                "0003_merge",
                v2("0003_merge", &["0002_left", "0002_right"], json!([])),
            ),
        ],
    );
    let Some(one) = fresh(b).await else { return };
    let two = fresh(b).await.unwrap();
    migrate(&one.pool, &left, &opts()).await.unwrap();
    migrate(&two.pool, &right, &opts()).await.unwrap();
    for db in [&one, &two] {
        migrate(&db.pool, &merged, &opts()).await.unwrap();
    }
    assert_eq!(
        catalog(&one.pool, &["cm_t"]).await,
        catalog(&two.pool, &["cm_t"]).await,
        "{b:?}"
    );
}

/// The fresh fast path (8.5): a fresh database installs the tip state and
/// runs the fresh seeds, with the same catalog and rows as a full replay;
/// a seed before a later change of its table keeps the full replay.
async fn fast_fresh_matches_full_replay(b: B) {
    let Some(full) = fresh(b).await else { return };
    let fast = fresh(b).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    thirty_files(&dir);
    migrate(&full.pool, &dir, &opts()).await.unwrap();
    let rep = migrate(
        &fast.pool,
        &dir,
        &Options {
            fast_fresh: true,
            ..opts()
        },
    )
    .await
    .unwrap();
    assert_eq!(rep.applied.len(), 30);
    let kinds = Ledger::default_names()
        .event_kinds(&fast.pool, ("project", "0001_s1"))
        .await
        .unwrap();
    assert!(kinds.contains(&"fast_fresh".to_owned()), "{kinds:?}");
    let tables = ["sq_t0", "sq_t1", "sq_t2", "sq_t3", "sq_t4", "sq_lookup"];
    assert_eq!(
        catalog(&full.pool, &tables).await,
        catalog(&fast.pool, &tables).await,
        "{b:?}"
    );
    let dump = |p: &Pool| {
        let p = p.clone();
        async move {
            let r: Vec<(i64, Option<String>)> = sql::raw_query_pool(
                "SELECT id, label FROM sq_lookup ORDER BY id",
                Vec::new(),
                &p,
            )
            .await
            .unwrap();
            r
        }
    };
    assert_eq!(dump(&full.pool).await, dump(&fast.pool).await);
    // Every file is recorded: the next file applies and rolls back as usual.
    put(
        &dir,
        "0031_more",
        &v2(
            "0031_more",
            &["0030_s30"],
            json!([{"op": "add_column", "v": 1, "table": "sq_lookup",
                "column": {"column": "late", "ty": "i32", "nullable": true}}]),
        ),
    );
    migrate(&fast.pool, &dir, &opts()).await.unwrap();
    downgrade(&fast.pool, &dir, 2, &opts()).await.unwrap();
    // A seed that a later file changes the table of: full replay.
    let late = fresh(b).await.unwrap();
    put(
        &dir,
        "0032_lookup",
        &v2(
            "0032_lookup",
            &["0031_more"],
            json!([{"op": "data_sql", "v": 1, "id": "seed2_v1", "tables": {"write": ["sq_t0"]},
                "up": {"any": "INSERT INTO {{t:sq_t0}} ({{c:id}}) VALUES (7)"},
                "down": {"any": "DELETE FROM {{t:sq_t0}} WHERE {{c:id}} = 7"}}]),
        ),
    );
    put(
        &dir,
        "0033_after",
        &v2(
            "0033_after",
            &["0032_lookup"],
            json!([{"op": "add_column", "v": 1, "table": "sq_t0",
                "column": {"column": "later", "ty": "i32", "nullable": true}}]),
        ),
    );
    migrate(
        &late.pool,
        &dir,
        &Options {
            fast_fresh: true,
            ..opts()
        },
    )
    .await
    .unwrap();
    let kinds = Ledger::default_names()
        .event_kinds(&late.pool, ("project", "0001_s1"))
        .await
        .unwrap();
    assert!(!kinds.contains(&"fast_fresh".to_owned()), "{kinds:?}");
}

/// One random op on `tables` (name → columns `(name, max_length)`),
/// updating the model; `None` when the pick does not fit.
fn random_op(
    rng: &mut Rng,
    tables: &mut Vec<(String, Vec<(String, u32)>, Vec<String>)>,
    n: usize,
) -> Option<Value> {
    let col =
        |c: &str, w: u32| json!({"column": c, "ty": "string", "max_length": w, "nullable": true});
    let kind = if tables.is_empty() { 0 } else { rng.next(8) };
    if kind == 0 {
        let t = format!("pr_t{n}");
        tables.push((t.clone(), vec![("a".into(), 20)], Vec::new()));
        return Some(
            json!({"op": "create_table", "v": 1, "table": {"name": t, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                       col("a", 20)]}}),
        );
    }
    let ti = rng.next(tables.len());
    let (t, cols, idx) = &mut tables[ti];
    let t = t.clone();
    match kind {
        1 | 2 => {
            let c = format!("c{n}");
            cols.push((c.clone(), 30));
            Some(json!({"op": "add_column", "v": 1, "table": t, "column": col(&c, 30)}))
        }
        3 if cols.len() > 1 => {
            let ci = rng.next(cols.len());
            let (c, w) = cols[ci].clone();
            if idx.iter().any(|i| i.ends_with(&format!("_{c}_ix"))) {
                return None;
            }
            cols.remove(ci);
            Some(json!({"op": "drop_column", "v": 1, "table": t, "column": c, "was": col(&c, w)}))
        }
        4 => {
            let ci = rng.next(cols.len());
            let (c, _) = cols[ci].clone();
            if idx.iter().any(|i| i.ends_with(&format!("_{c}_ix"))) {
                return None;
            }
            let to = format!("r{n}");
            cols[ci].0.clone_from(&to);
            Some(json!({"op": "rename_column", "v": 1, "table": t, "from": c, "to": to}))
        }
        5 => {
            let ci = rng.next(cols.len());
            let (c, w) = cols[ci].clone();
            cols[ci].1 = w + 10;
            Some(
                json!({"op": "alter_column", "v": 1, "table": t, "column": c,
                "changes": {"max_length": {"from": w, "to": w + 10}}}),
            )
        }
        6 => {
            let ci = rng.next(cols.len());
            let c = cols[ci].0.clone();
            let name = format!("{t}_{c}_ix");
            if idx.contains(&name) {
                return None;
            }
            idx.push(name.clone());
            Some(json!({"op": "add_index", "v": 1, "table": t, "name": name, "columns": [c]}))
        }
        7 if !idx.is_empty() => {
            let name = idx.remove(rng.next(idx.len()));
            let c = name
                .strip_prefix(&format!("{t}_"))
                .and_then(|r| r.strip_suffix("_ix"))
                .unwrap()
                .to_owned();
            Some(json!({"op": "drop_index", "v": 1, "table": t, "name": name,
                "was": {"name": name, "columns": [c], "unique": false, "method": "btree"}}))
        }
        _ => None,
    }
}

/// The renderer property (OR16): random ops, one file each, applied; the
/// catalog equals the replayed state; rolled all back, the tables are gone.
async fn random_ops_render_to_their_state(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let mut rng = Rng(42);
    let mut tables = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut n = 0;
    while ids.len() < 40 {
        n += 1;
        let Some(op) = random_op(&mut rng, &mut tables, n) else {
            continue;
        };
        let id = format!("{:04}_p{n}", ids.len() + 1);
        let parents: Vec<&str> = ids.last().map(String::as_str).into_iter().collect();
        put(&dir, &id, &v2(&id, &parents, json!([op])));
        ids.push(id);
    }
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let p = load::load_project(&dir).unwrap();
    let state = load::replay(&p).unwrap().states[&Target::Tenant].clone();
    let diff = probe::drift(pool, &state, Place::Logical).await.unwrap();
    assert!(diff.is_empty(), "{b:?}: {diff:?}");
    let back = Options {
        accept_data_loss: true,
        ..opts()
    };
    downgrade(pool, &dir, ids.len(), &back)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    for (t, _, _) in &tables {
        assert!(
            catalog::read_table(pool, t).await.unwrap().is_none(),
            "{b:?}: {t} left"
        );
    }
}

/// Adopt (design item 20): a framework table a v1 chain touched becomes an
/// `extern_table` of the checkpoint, never a table the project owns.
#[test]
fn adopt_lists_touched_framework_tables_as_extern() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let t = json!({"name": "ad_note", "model": "AdNote", "fields": [
        v1_field("id", "i64", json!({"primary_key": true, "auto": true, "nullable": false}))]});
    let fw = json!({"name": "rustango_widgets", "model": "Widget", "fields": [
        v1_field("id", "i64", json!({"primary_key": true, "auto": true, "nullable": false})),
        v1_field("label", "string", json!({"max_length": 20}))]});
    put(
        &dir,
        "0001_initial",
        &json!({"name": "0001_initial", "created_at": "",
        "snapshot": {"tables": [t, fw]},
        "forward": [{"schema": {"CreateTable": "ad_note"}}, {"schema": {"CreateTable": "rustango_widgets"}}]}),
    );
    adopt::adopt(&dir, Backend::Postgres).unwrap();
    let v: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("0002_adopt.json")).unwrap()).unwrap();
    assert!(
        v["state"]["tables"].get("rustango_widgets").is_none(),
        "{v}"
    );
    let ext = &v["state"]["externs"]["rustango_widgets"];
    assert_eq!(ext["owner"], "system", "{v}");
    assert_eq!(ext["columns"].as_array().unwrap().len(), 2, "{v}");
    load::load_project(&dir).unwrap();
}

/// Typed portable defaults (design item 21): one file, each backend's own
/// spelling; the catalog matches state and a row takes the defaults.
async fn portable_defaults_render_per_backend(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!([{"op": "create_table", "v": 1, "table": {"name": "pd_t", "scope": "tenant",
        "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "active", "ty": "bool", "nullable": false, "portable_default": "true"},
            {"column": "off", "ty": "bool", "nullable": false, "portable_default": "false"},
            {"column": "seen_at", "ty": "datetime", "nullable": false, "portable_default": "now"},
            {"column": "prefs", "ty": "json", "nullable": false, "portable_default": "empty_object"},
            {"column": "tags", "ty": "json", "nullable": false, "portable_default": "empty_array"}]}}]);
    put(&dir, "0001_pd", &v2("0001_pd", &[], create));
    let add = json!([{"op": "add_column", "v": 1, "table": "pd_t",
        "column": {"column": "late", "ty": "datetime", "nullable": false, "portable_default": "now"}}]);
    put(&dir, "0002_late", &v2("0002_late", &["0001_pd"], add));
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let p = load::load_project(&dir).unwrap();
    let state = load::replay(&p).unwrap().states[&Target::Tenant].clone();
    let diff = probe::drift(pool, &state, Place::Logical).await.unwrap();
    assert!(diff.is_empty(), "{b:?}: {diff:?}");
    raw_execute_pool("INSERT INTO pd_t (id) VALUES (1)", Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let n: Vec<(i64,)> = sql::raw_query_pool(
        "SELECT COUNT(*) FROM pd_t WHERE seen_at IS NOT NULL AND late IS NOT NULL",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(n[0].0, 1, "{b:?}");
    downgrade(pool, &dir, 2, &opts()).await.unwrap();
}

/// Every framework table as engine v2 state, from today's models: what the
/// shipped system files hold.
fn framework_state(b: B) -> State {
    let snap = crate::migrate::snapshot::SchemaSnapshot::from_registry();
    let backends = [Backend::Postgres, Backend::Mysql, Backend::Sqlite];
    let _ = b;
    let mut st = State::default();
    // A single database holds the tenant-scoped ones; registry ones live
    // in a tenancy registry.
    let tenant = |name: &str| {
        crate::core::ModelEntry::for_table(name)
            .map_or(true, |e| e.schema.scope == ModelScope::Tenant)
    };
    for t in snap
        .tables
        .iter()
        .filter(|t| crate::migrate::library::TableOwner::is_framework(&t.name) && tenant(&t.name))
    {
        let ts = super::super::make::table_of(t, &snap, &backends, "framework").unwrap();
        st.tables.insert(Arc::from(ts.name.as_str()), Arc::new(ts));
    }
    st
}

/// The 0.69 upgrade premise (design item 20): framework tables the v1
/// system chain made match today's definitions, so `adopt_table` takes
/// them over with no DDL.
async fn v1_framework_tables_adopt_cleanly(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    let mut out = Vec::new();
    crate::manage::migrate::run_with_writer(pool, &dir, vec!["migrate".to_owned()], &mut out)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let state = framework_state(b);
    assert!(!state.tables.is_empty());
    let diff = probe::drift(pool, &state, Place::Logical).await.unwrap();
    let list: Vec<String> = diff.iter().map(ToString::to_string).collect();
    assert!(
        list.is_empty(),
        "{b:?}: {} differences:\n{}",
        list.len(),
        list.join("\n")
    );
}

/// The system chain a release before 0.61.4 wrote: 0001 makes the tenant
/// framework tables with no FK actions, 0002 moves the snapshot to today's
/// models with no op. Returns the FKs it left without their action.
fn old_system_chain(sys: &Path) -> Vec<(String, String)> {
    use crate::migrate::file::Operation;
    let current = SchemaSnapshot::from_registry_system_for_scope(ModelScope::Tenant);
    let mut old = current.clone();
    let mut fks = Vec::new();
    for t in &mut old.tables {
        for f in &mut t.fields {
            let acts = |r: &crate::migrate::RelationSnapshot| {
                r.on_delete
                    .as_deref()
                    .is_some_and(|a| !a.eq_ignore_ascii_case("NO ACTION"))
            };
            if let Some(r) = f.fk.as_mut().filter(|r| acts(r)) {
                r.on_delete = None;
                fks.push((t.name.clone(), f.column.clone()));
            }
        }
    }
    let create = migrate::detect_changes(&SchemaSnapshot::default(), &old);
    let step = |name: &str, prev: Option<&str>, snapshot, forward| Migration {
        name: name.into(),
        created_at: String::new(),
        prev: prev.map(Into::into),
        atomic: true,
        scope: MigrationScope::Tenant,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot,
        forward,
    };
    fs::create_dir_all(sys).unwrap();
    let made = step(
        "0001_initial",
        None,
        old,
        create.into_iter().map(Operation::Schema).collect(),
    );
    let moved = step("0002_slow", Some("0001_initial"), current, Vec::new());
    for m in [made, moved] {
        file::write(&sys.join(format!("{}.json", m.name)), &m).unwrap();
    }
    fks
}

/// The live `ON DELETE` of `table.column`'s FK.
async fn on_delete_of(pool: &Pool, table: &str, column: &str) -> String {
    let live = catalog::read_table(pool, table)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no table {table}"));
    live.fks
        .iter()
        .find(|f| f.columns == [column])
        .unwrap_or_else(|| panic!("no FK on {table}.{column}"))
        .on_delete
        .clone()
}

/// What changes when DDL touches `table`'s FKs: PG constraint oids, the
/// SQLite root page (a rebuild), the InnoDB table id (a copy).
async fn fk_identity(pool: &Pool, table: &str) -> String {
    let sql = match pool.dialect().kind() {
        DialectKind::Postgres => format!(
            "SELECT CAST(string_agg(CAST(oid AS TEXT), ',' ORDER BY oid) AS TEXT) FROM pg_constraint \
             WHERE conrelid = CAST('{table}' AS regclass) AND contype = 'f'"
        ),
        DialectKind::Mysql => {
            let v: Vec<(String,)> =
                sql::raw_query_pool("SELECT CAST(VERSION() AS CHAR)", Vec::new(), pool)
                    .await
                    .unwrap();
            let innodb = if mysql::is_mariadb(&v[0].0) {
                "INNODB_SYS_TABLES"
            } else {
                "INNODB_TABLES"
            };
            format!(
                "SELECT CAST(TABLE_ID AS CHAR) FROM information_schema.{innodb} \
                 WHERE NAME = CONCAT(DATABASE(), '/{table}')"
            )
        }
        _ => format!("SELECT CAST(rootpage AS TEXT) FROM sqlite_master WHERE name = '{table}'"),
    };
    let rows: Vec<(String,)> = sql::raw_query_pool(&sql, Vec::new(), pool).await.unwrap();
    rows.into_iter().next().map(|r| r.0).unwrap_or_default()
}

async fn fk_identities(pool: &Pool, fks: &[(String, String)]) -> Vec<String> {
    let mut v = Vec::new();
    for (t, _) in fks {
        v.push(format!("{t}={}", fk_identity(pool, t).await));
    }
    v
}

/// A database an older release left (QA B1): framework FKs with no action
/// where the models say CASCADE. Writes that v1 project under `root` and
/// returns the FKs; `None` in builds with no such FK.
async fn old_framework_fks(b: B, pool: &Pool, root: &Path) -> Option<Vec<(String, String)>> {
    fs::create_dir_all(root.join("migrations")).unwrap();
    let sys = root.join("system").join("migrations");
    let fks = old_system_chain(&sys);
    if fks.is_empty() {
        // Narrow builds (plain `sqlite`) compile no framework model with an FK.
        eprintln!("skip: no framework FK with an action in this build");
        return None;
    }
    // What the older release ran: that chain as shipped, no catch-up step.
    let shipped = SystemChain::shipped(sys.clone());
    runner::with_migrate_lock_held(pool, |held| {
        runner::migrate_system_chain(held, pool, &shipped, &sys, None)
    })
    .await
    .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    for (t, c) in &fks {
        // MariaDB reports no action as RESTRICT.
        let got = on_delete_of(pool, t, c).await;
        assert!(
            matches!(got.as_str(), "NO ACTION" | "RESTRICT"),
            "{b:?}: {t}.{c} is {got}"
        );
    }
    Some(fks)
}

/// Engine v1 `migrate` repairs those FKs in place; on a database that has
/// the actions, the pending repair step is recorded with no DDL.
async fn v1_repair_of_old_fks(b: B, pool: &Pool, root: &Path, fks: &[(String, String)]) {
    let dir = root.join("migrations");
    let sys = root.join("system").join("migrations");
    let shipped = fk_identities(pool, fks).await;
    let mut out = Vec::new();
    crate::manage::migrate::run_with_writer(pool, &dir, vec!["migrate".to_owned()], &mut out)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    for (t, c) in fks {
        assert_eq!(on_delete_of(pool, t, c).await, "CASCADE", "{b:?}: {t}.{c}");
    }
    // Safe on large tables: MySQL re-adds each FK in place, never copying the table.
    if b == B::My {
        assert_eq!(
            fk_identities(pool, fks).await,
            shipped,
            "a table was copied"
        );
    }
    let repair = file::list_dir(&sys)
        .unwrap()
        .into_iter()
        .find(|m| m.name.ends_with("_repair_on_delete"))
        .unwrap_or_else(|| panic!("{b:?}: no repair step written"));
    let before = fk_identities(pool, fks).await;
    let ledger = runner::SYSTEM_LEDGER_TABLE;
    raw_execute_pool(
        &format!("DELETE FROM {ledger} WHERE name = '{}'", repair.name),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let mut plan = Vec::new();
    let dry = vec!["migrate".to_owned(), "--dry-run".to_owned()];
    crate::manage::migrate::run_with_writer(pool, &dir, dry, &mut plan)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let plan = String::from_utf8(plan).unwrap();
    assert!(
        plan.contains("its end state is already present") && !plan.contains("FOREIGN KEY"),
        "{b:?}: {plan}"
    );
    crate::manage::migrate::run_with_writer(pool, &dir, vec!["migrate".to_owned()], &mut out)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(runner::applied_or_empty(pool, ledger)
        .await
        .unwrap()
        .contains(&repair.name));
    assert_eq!(fk_identities(pool, fks).await, before, "{b:?}: DDL ran");
}

/// Engine v1 alone repairs old framework FKs; MariaDB too, which engine v2
/// refuses (CI's mariadb shards run this one).
async fn v1_repairs_old_framework_fks(b: B) {
    let Some(db) = fresh(b).await else { return };
    let v1 = tempfile::tempdir().unwrap();
    let Some(fks) = old_framework_fks(b, &db.pool, v1.path()).await else {
        return;
    };
    v1_repair_of_old_fks(b, &db.pool, v1.path(), &fks).await;
}

/// The v2 switch refuses a database with old framework FKs, naming the
/// FK; engine v1 `migrate` repairs it; then the switch passes.
async fn old_framework_fks_repair_then_switch(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let v1 = tempfile::tempdir().unwrap();
    let Some(fks) = old_framework_fks(b, pool, v1.path()).await else {
        return;
    };
    let v2root = tempfile::tempdir().unwrap();
    let v2dir = v2root.path().join("migrations");
    put(
        &v2dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    let e = migrate(pool, &v2dir, &opts())
        .await
        .expect_err("drifted FKs");
    assert_eq!(e.code(), Some(Code::Drift), "{b:?}: {e}");
    let msg = e.to_string();
    assert!(
        msg.contains("on_delete") && msg.contains("manage migrate"),
        "{b:?}: {msg}"
    );
    v1_repair_of_old_fks(b, pool, v1.path(), &fks).await;
    migrate(pool, &v2dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
}

/// `adopt_column` (design item 22): a base `adopt_table` and a feature
/// app's `adopt_column`. A table that already has the column is adopted
/// with no DDL, the column checked by its own definition; one without it
/// gets the column; a column that differs is refused.
async fn adopt_column_verifies_adds_or_refuses(b: B) {
    let base = json!({"name": "ac_t", "scope": "tenant", "fields": [
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]});
    let email = json!({"column": "email", "ty": "string", "max_length": 254, "nullable": true});
    let root = tempfile::tempdir().unwrap();
    let adopt = root.path().join("adopt").join("migrations");
    put(
        &adopt,
        "0001_base",
        &v2(
            "0001_base",
            &[],
            json!([{"op": "adopt_table", "v": 1, "table": base.clone()}]),
        ),
    );
    put(
        &adopt,
        "0002_email",
        &v2(
            "0002_email",
            &["0001_base"],
            json!([{"op": "adopt_column", "v": 1, "table": "ac_t", "column": email}]),
        ),
    );
    let made = |cols: Value| {
        let d = root
            .path()
            .join(format!("made{}", cols.as_array().unwrap().len()))
            .join("migrations");
        let mut fields =
            vec![json!({"column": "id", "ty": "i64", "primary_key": true, "nullable": false})];
        fields.extend(cols.as_array().unwrap().iter().cloned());
        put(
            &d,
            "0001_t",
            &v2(
                "0001_t",
                &[],
                json!([{"op": "create_table", "v": 1,
            "table": {"name": "ac_t", "scope": "tenant", "fields": fields}}]),
            ),
        );
        d
    };
    let other = Options {
        ledger: Some("__made_migrations__".into()),
        ..opts()
    };
    // Present and the same: recorded, no units at all.
    let Some(with) = fresh(b).await else { return };
    migrate(&with.pool, &made(json!([email])), &other)
        .await
        .unwrap();
    migrate(&with.pool, &adopt, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let rows = Ledger::default_names().rows(&with.pool).await.unwrap();
    assert!(
        rows.iter().all(|r| r.units().unwrap().is_empty()),
        "{b:?}: {rows:?}"
    );
    // Absent: added.
    let without = fresh(b).await.unwrap();
    migrate(&without.pool, &made(json!([])), &other)
        .await
        .unwrap();
    migrate(&without.pool, &adopt, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(columns(&without.pool, "ac_t").await, ["id", "email"]);
    // Rolling the column app back forgets it: the column stays.
    downgrade(&without.pool, &adopt, 1, &opts()).await.unwrap();
    assert_eq!(columns(&without.pool, "ac_t").await, ["id", "email"]);
    // Present but different: refused.
    let differs = fresh(b).await.unwrap();
    // NOT NULL where the feature's column is nullable: every backend reports it.
    let narrow = json!({"column": "email", "ty": "string", "max_length": 254, "nullable": false});
    migrate(&differs.pool, &made(json!([narrow])), &other)
        .await
        .unwrap();
    assert_eq!(
        code(migrate(&differs.pool, &adopt, &opts()).await),
        Code::Drift
    );
    // The base app ran first; a column made by hand since differs: the
    // `adopt_column` check alone refuses it.
    let late = fresh(b).await.unwrap();
    migrate(&late.pool, &made(json!([])), &other).await.unwrap();
    let base_only = root.path().join("base_only").join("migrations");
    put(
        &base_only,
        "0001_base",
        &v2(
            "0001_base",
            &[],
            json!([{"op": "adopt_table", "v": 1, "table": base}]),
        ),
    );
    migrate(&late.pool, &base_only, &opts()).await.unwrap();
    raw_execute_pool(
        "ALTER TABLE ac_t ADD COLUMN email VARCHAR(254) NOT NULL DEFAULT ''",
        Vec::new(),
        &late.pool,
    )
    .await
    .unwrap();
    assert_eq!(
        code(migrate(&late.pool, &adopt, &opts()).await),
        Code::Drift
    );
}

/// `adopt_column` with `indexes` (design items 23-24): on a column the base
/// `adopt_table` already took over, an index that exists is verified with no
/// DDL, a missing one is created, and one that differs is refused.
async fn adopt_column_indexes_verify_or_create(b: B) {
    let fields = json!([
        {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"column": "a", "ty": "string", "max_length": 50, "nullable": false},
        {"column": "b", "ty": "string", "max_length": 50, "nullable": false}]);
    let a = fields[1].clone();
    let uq = json!({"name": "ai_t_ab", "columns": ["a", "b"], "unique": true});
    let root = tempfile::tempdir().unwrap();
    let adopt = root.path().join("adopt").join("migrations");
    let base = json!([{"op": "adopt_table", "v": 1,
        "table": {"name": "ai_t", "scope": "tenant", "fields": fields.clone()}}]);
    put(&adopt, "0001_base", &v2("0001_base", &[], base.clone()));
    let side = |column: Value| {
        json!([{"op": "adopt_column", "v": 1, "table": "ai_t", "column": column,
            "indexes": [uq.clone()]}])
    };
    put(
        &adopt,
        "0002_key",
        &v2("0002_key", &["0001_base"], side(a.clone())),
    );
    let made = |tag: &str, indexes: Value| {
        let d = root.path().join(tag).join("migrations");
        put(
            &d,
            "0001_t",
            &v2(
                "0001_t",
                &[],
                json!([{"op": "create_table", "v": 1, "indexes": indexes,
                    "table": {"name": "ai_t", "scope": "tenant", "fields": fields.clone()}}]),
            ),
        );
        d
    };
    let other = Options {
        ledger: Some("__made_migrations__".into()),
        ..opts()
    };
    let index_names = |pool: &Pool| {
        let pool = pool.clone();
        async move {
            catalog::read_table(&pool, "ai_t")
                .await
                .unwrap()
                .map(|l| l.indexes.into_iter().map(|i| i.name).collect::<Vec<_>>())
                .unwrap_or_default()
        }
    };
    // Present and the same: recorded, no units at all.
    let Some(with) = fresh(b).await else { return };
    migrate(&with.pool, &made("with", json!([uq.clone()])), &other)
        .await
        .unwrap();
    migrate(&with.pool, &adopt, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let rows = Ledger::default_names().rows(&with.pool).await.unwrap();
    assert!(
        rows.iter().all(|r| r.units().unwrap().is_empty()),
        "{b:?}: {rows:?}"
    );
    // Absent: created; rolling the side app back forgets it.
    let without = fresh(b).await.unwrap();
    migrate(&without.pool, &made("without", json!([])), &other)
        .await
        .unwrap();
    migrate(&without.pool, &adopt, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(index_names(&without.pool)
        .await
        .contains(&"ai_t_ab".to_owned()));
    downgrade(&without.pool, &adopt, 1, &opts()).await.unwrap();
    assert!(index_names(&without.pool)
        .await
        .contains(&"ai_t_ab".to_owned()));
    // Present but not unique: refused.
    let differs = fresh(b).await.unwrap();
    let plain = json!([{"name": "ai_t_ab", "columns": ["a", "b"]}]);
    migrate(&differs.pool, &made("differs", plain), &other)
        .await
        .unwrap();
    assert_eq!(
        code(migrate(&differs.pool, &adopt, &opts()).await),
        Code::Drift,
        "{b:?}"
    );
    // The base app ran first; an index made by hand since differs: the
    // `adopt_column` check alone refuses it.
    let late = fresh(b).await.unwrap();
    migrate(&late.pool, &made("late", json!([])), &other)
        .await
        .unwrap();
    let base_only = root.path().join("base_only").join("migrations");
    put(&base_only, "0001_base", &v2("0001_base", &[], base.clone()));
    migrate(&late.pool, &base_only, &opts()).await.unwrap();
    raw_execute_pool(
        "CREATE INDEX ai_t_ab ON ai_t (a, b)",
        Vec::new(),
        &late.pool,
    )
    .await
    .unwrap();
    assert_eq!(
        code(migrate(&late.pool, &adopt, &opts()).await),
        Code::Drift,
        "{b:?}"
    );
    // A column already in state is taken over only as it is.
    let wide = root.path().join("wide").join("migrations");
    put(&wide, "0001_base", &v2("0001_base", &[], base));
    let mut a_wide = a;
    a_wide["max_length"] = json!(80);
    put(
        &wide,
        "0002_key",
        &v2("0002_key", &["0001_base"], side(a_wide)),
    );
    let e = load::load_project(&wide)
        .and_then(|p| load::replay(&p).map(drop))
        .expect_err("a different column");
    assert!(
        e.to_string().contains("differs from the column in state"),
        "{e}"
    );
}

/// `every_database` and `database` targets (design item 20): the first runs
/// on this database before the tenant chain, in the same ledger, and rolls
/// back with it; the second runs once on the configured database it names,
/// in that database's ledger, and an unconfigured name is refused.
async fn every_database_and_database_targets(b: B) {
    let Some(db) = fresh(b).await else { return };
    let other = fresh(b).await.unwrap();
    let alias = format!("mv2_other_{b:?}").to_lowercase();
    databases::register(alias.clone(), other.pool.clone());
    let table = |name: &str, target: &str| {
        json!([{"op": "create_table", "v": 1, "table": {"name": name, "scope": target,
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
    };
    let on = |id: &str, target: &str, ops: Value| {
        let mut v = v2(id, &[], ops);
        v["target"] = json!(target);
        v
    };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_marks",
        &on(
            "0001_marks",
            "every_database",
            table("ed_marks", "every_database"),
        ),
    );
    put(
        &dir,
        "0002_items",
        &v2("0002_items", &[], table("ed_items", "tenant")),
    );
    let elsewhere = root.path().join("reports").join("migrations");
    let mut far = on("0001_far", "database", table("ed_far", "database"));
    far["app"] = json!("reports");
    far["database"] = json!(alias);
    put(&elsewhere, "0001_far", &far);
    let rep = migrate(&db.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(
        rep.applied,
        ["0001_marks", "0002_items", "0001_far"],
        "{b:?}"
    );
    let has = |pool: &Pool, t: &'static str| {
        let pool = pool.clone();
        async move { catalog::read_table(&pool, t).await.unwrap().is_some() }
    };
    assert!(has(&db.pool, "ed_marks").await && has(&db.pool, "ed_items").await);
    assert!(!has(&db.pool, "ed_far").await, "{b:?}");
    assert!(has(&other.pool, "ed_far").await && !has(&other.pool, "ed_items").await);
    let ids = |rows: Vec<Row>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    let ledger = Ledger::default_names();
    assert_eq!(
        ids(ledger.rows(&db.pool).await.unwrap()),
        ["0001_marks", "0002_items"]
    );
    assert_eq!(ids(ledger.rows(&other.pool).await.unwrap()), ["0001_far"]);
    // A second run applies nothing anywhere.
    assert!(migrate(&db.pool, &dir, &opts())
        .await
        .unwrap()
        .applied
        .is_empty());
    // Rollback on each database, as a single database rolls back.
    let far_opts = Options {
        database: Some(alias.clone()),
        ..opts()
    };
    let back = downgrade(&other.pool, &dir, 1, &far_opts).await.unwrap();
    assert_eq!(back.rolled_back, ["0001_far"], "{b:?}");
    assert!(!has(&other.pool, "ed_far").await);
    let back = downgrade(&db.pool, &dir, 2, &opts()).await.unwrap();
    assert_eq!(back.rolled_back, ["0002_items", "0001_marks"], "{b:?}");
    // A database nobody configured is refused.
    let mut lost = far;
    lost["database"] = json!("mv2_nowhere");
    put(&elsewhere, "0001_far", &lost);
    assert_eq!(code(migrate(&db.pool, &dir, &opts()).await), Code::State);
}

/// A database as 0.69.0 left it: its v1 system chain (built without the
/// `sso` and `admin-sso` columns when `email` is false), the boot-time
/// bootstrap tables and content-type index, and the project's v1 files.
/// The framework models are unchanged since 0.69.0, so today's v1 chain
/// is that release's.
async fn v069_database(pool: &Pool, root: &Path, dir: &Path, email: bool) {
    rustango_v1_system_chain(root, if email { &[] } else { &["email"] });
    v1_system_migrate(pool, root).await;
    ensure::ensure_bootstrap_tables(pool).await.unwrap();
    ensure::ensure_tenant_bootstrap_tables(pool).await.unwrap();
    crate::orm::contenttypes::ensure_table(pool).await.unwrap();
    v1_project(dir);
    migrate::migrate(pool, dir).await.unwrap();
}

/// `migrate`'s v1 system chain under `root`, applied.
async fn v1_system_migrate(pool: &Pool, root: &Path) {
    let sys = root.join("system").join("migrations");
    let chain = SystemChain::shipped(sys.clone());
    super::super::super::runner::with_migrate_lock_held(pool, |held| async move {
        super::super::super::runner::migrate_system_chain(held, pool, &chain, &sys, None).await
    })
    .await
    .unwrap();
}

/// Today's tenant-scope v1 system chain under `root`, without the user
/// tables' `without` columns, as an older release made it.
fn rustango_v1_system_chain(root: &Path, without: &[&str]) {
    migrate::make_migrations_system(root, ModelScope::Tenant, None).unwrap();
    if without.is_empty() {
        return;
    }
    let sys = root.join("system").join("migrations");
    for e in std::fs::read_dir(&sys).unwrap() {
        let p = e.unwrap().path();
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        for t in v["snapshot"]["tables"].as_array_mut().unwrap() {
            if matches!(
                t["name"].as_str(),
                Some("rustango_users" | "rustango_admin_users")
            ) {
                t["fields"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|f| !without.iter().any(|c| f["column"] == *c));
            }
        }
        fs::write(&p, v.to_string()).unwrap();
    }
}

/// The staff seed grants `auth.access_admin` only to the managed role named
/// exactly `staff`: a hand-made `staff` or a managed `Staff` gets nothing.
async fn the_staff_seed_grants_only_the_managed_staff_role(b: B) {
    #[cfg(not(feature = "admin-staff"))]
    let _ = b;
    #[cfg(feature = "admin-staff")]
    for (name, managed) in [("staff", false), ("Staff", true)] {
        use crate::admin::staff::{AdminRole, AdminRolePermission};
        use crate::sql::FetcherPool as _;
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        crate::admin::staff::ensure_tables(pool).await.unwrap();
        // Admin roles are audited.
        crate::orm::audit::ensure_table(pool).await.unwrap();
        let mut role = AdminRole::new(name, "");
        role.managed = managed;
        role.insert(pool).await.unwrap();
        let (_root, dir) = project();
        migrate(pool, &dir, &opts())
            .await
            .unwrap_or_else(|e| panic!("{b:?} {name}: {e}"));
        let held: Vec<String> = AdminRolePermission::objects()
            .filter("role_id", *role.id.get().unwrap())
            .fetch(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.codename)
            .collect();
        assert!(
            held.is_empty(),
            "{b:?}: `{name}` (managed: {managed}) got {held:?}"
        );
    }
}

/// The 0.69.0 upgrade (13.1 row 7): adopt, then the first v2 run takes over
/// every framework table with no DDL on a database built with every
/// feature; one built without `sso`/`admin-sso` gets just those columns
/// and their indexes.
async fn upgrade_from_0_69_runs_no_ddl(b: B) {
    for email in [true, false] {
        let Some(db) = fresh(b).await else { return };
        let pool = &db.pool;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        v069_database(pool, root.path(), &dir, email).await;
        adopt::adopt(&dir, backend_of(pool)).unwrap();
        let rep = migrate(pool, &dir, &opts())
            .await
            .unwrap_or_else(|e| panic!("{b:?} email={email}: {e}"));
        assert!(!rep.system.is_empty(), "{b:?}");
        let ran: Vec<String> = Ledger::system()
            .rows(pool)
            .await
            .unwrap()
            .into_iter()
            // Data steps (the staff role seed) change no schema.
            .filter(|r| {
                r.units()
                    .unwrap()
                    .iter()
                    .any(|u| u.kind != super::super::render::UnitKind::Data)
            })
            .map(|r| r.app)
            .collect();
        // Only the email columns this build compiles have a system app.
        let gated: Vec<(&str, &str)> = [
            ("rustango_admin_users", "rustango_admin_sso"),
            ("rustango_users", "rustango_sso"),
        ]
        .into_iter()
        .filter(|(t, _)| super::super::system::compiled(t, Some("email")))
        .collect();
        let want: Vec<&str> = if email {
            Vec::new()
        } else {
            gated.iter().map(|(_, app)| *app).collect()
        };
        assert_eq!(ran, want, "{b:?} email={email}");
        // MySQL renames the project's v1 check to its v2 name, nothing else.
        let project = Ledger::default_names().rows(pool).await.unwrap();
        assert!(
            project
                .iter()
                .flat_map(|r| r.units().unwrap())
                .all(|u| b == B::My && u.sql.iter().all(|s| s.contains("DROP CHECK"))),
            "{b:?}: {project:?}"
        );
        for (t, _) in &gated {
            assert!(
                columns(pool, t).await.contains(&"email".to_owned()),
                "{b:?} {t}"
            );
        }
        let again = migrate(pool, &dir, &opts()).await.unwrap();
        assert!(again.system.is_empty() && again.applied.is_empty(), "{b:?}");
    }
}

/// A v1 database made before `joined_at`: the v1 step that adds it copies
/// `created_at` into old rows, so their SSO links stay; new rows get now.
async fn a_v1_upgrade_copies_joined_at(b: B) {
    // Both backfilled tables come from `tenancy` or `admin`.
    if cfg!(not(any(feature = "tenancy", feature = "admin"))) {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    rustango_v1_system_chain(root.path(), &["joined_at"]);
    v1_system_migrate(pool, root.path()).await;
    let mut tables = Vec::new();
    for (t, ..) in super::super::system::BACKFILLED {
        if migrate::try_table_exists_here(pool, t).await.unwrap() {
            tables.push(*t);
        }
    }
    assert!(!tables.is_empty(), "{b:?}");
    let insert = |t: &str, name: &str| {
        format!(
            "INSERT INTO {t} (username, password_hash, is_superuser, active, created_at) \
             VALUES ('{name}', '', FALSE, TRUE, '2020-01-02 03:04:05')"
        )
    };
    for t in &tables {
        raw_execute_pool(&insert(t, "old"), Vec::new(), pool)
            .await
            .unwrap();
    }
    let made = migrate::make_migrations_system(root.path(), ModelScope::Tenant, None)
        .unwrap()
        .expect("a step adds joined_at");
    assert!(
        made.forward.iter().any(|op| matches!(op,
            crate::migrate::Operation::Schema(crate::migrate::SchemaChange::AddColumn { column, .. })
                if column == "joined_at")),
        "{b:?}: {made:?}"
    );
    v1_system_migrate(pool, root.path()).await;
    let count = |sql: String| async move {
        raw_query_pool::<(i64,)>(&sql, Vec::new(), pool)
            .await
            .unwrap()[0]
            .0
    };
    for t in &tables {
        raw_execute_pool(&insert(t, "new"), Vec::new(), pool)
            .await
            .unwrap();
        assert_eq!(
            count(format!(
                "SELECT COUNT(*) FROM {t} WHERE username = 'old' AND joined_at = created_at"
            ))
            .await,
            1,
            "{b:?} {t}: the old row's link would be dropped"
        );
        assert_eq!(
            count(format!(
                "SELECT COUNT(*) FROM {t} WHERE username = 'new' AND joined_at > created_at"
            ))
            .await,
            1,
            "{b:?} {t}: a new row gets the default"
        );
    }
}

/// FK checks are on and no table is locked on `conn`.
#[cfg(feature = "mysql")]
async fn checks_and_locks_back(conn: &mut sqlx::MySqlConnection) {
    let checks: i64 = sqlx::query_scalar("SELECT CAST(@@foreign_key_checks AS SIGNED)")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(checks, 1, "FK checks left off");
    // A table outside the lock reads only once the lock is released.
    sqlx::query("SELECT COUNT(*) FROM rl_x")
        .execute(&mut *conn)
        .await
        .expect("tables left locked");
}

/// A replaced MySQL FK is swapped with writes to its table held off: an
/// insert from another session waits instead of slipping an orphan in, and
/// FK checks and table locks come back, also after a failed swap.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_replaced_mysql_fk_holds_writes_off() {
    bounded(async {
        use sqlx::Connection as _;
        let Some(db) = fresh(B::My).await else { return };
        let pool = &db.pool;
        for sql in [
            "CREATE TABLE rl_p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE rl_x (id BIGINT PRIMARY KEY)",
            "CREATE TABLE rl_c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL, \
             CONSTRAINT rl_c_p_id_fkey FOREIGN KEY (p_id) REFERENCES rl_p (id))",
            "INSERT INTO rl_p VALUES (1)",
        ] {
            raw_execute_pool(sql, Vec::new(), pool).await.unwrap();
        }
        #[allow(irrefutable_let_patterns)] // One variant in MySQL-only builds.
        let Pool::Mysql(my) = pool
        else {
            unreachable!("a MySQL database")
        };
        let mut conn = my.acquire().await.unwrap();
        let lock = "LOCK TABLES `rl_c` WRITE, `rl_p` READ";
        let drop = ["ALTER TABLE `rl_c` DROP FOREIGN KEY `rl_c_p_id_fkey`".to_owned()];
        let add = [
            "ALTER TABLE `rl_c` ADD CONSTRAINT `rl_c_p_id_fkey` FOREIGN KEY (`p_id`) \
                    REFERENCES `rl_p` (`id`) ON DELETE CASCADE"
                .to_owned(),
        ];
        let url = db.url.clone();
        let insert_waits = async move {
            let mut other = sqlx::MySqlConnection::connect(&url).await.unwrap();
            sqlx::query("SET SESSION lock_wait_timeout = 1")
                .execute(&mut other)
                .await
                .unwrap();
            let r = sqlx::query("INSERT INTO rl_c (id, p_id) VALUES (9, 99)")
                .execute(&mut other)
                .await;
            let _ = other.close().await;
            let e = r.expect_err("an orphan slipped in while the FK was off");
            assert!(e.to_string().contains("Lock wait timeout"), "{e}");
        };
        runner::replace_fk_locked(&mut conn, lock, &drop, &add, insert_waits)
            .await
            .unwrap();
        checks_and_locks_back(&mut conn).await;
        let orphan = raw_execute_pool(
            "INSERT INTO rl_c (id, p_id) VALUES (8, 98)",
            Vec::new(),
            pool,
        )
        .await;
        assert!(orphan.is_err(), "the FK is enforced again");
        // A failed swap still puts checks and locks back.
        let bad = ["ALTER TABLE `rl_c` ADD CONSTRAINT nope".to_owned()];
        let e = runner::replace_fk_locked(&mut conn, lock, &drop, &bad, future::ready(())).await;
        assert!(e.is_err());
        checks_and_locks_back(&mut conn).await;
    })
    .await;
}

// ---- QA stage 3 (item 28) ----

async fn drift_of(pool: &Pool) -> Option<Vec<String>> {
    let project = super::super::load::Project::default();
    cli::drift_report(pool, &project, RunAs::Single)
        .await
        .unwrap()
        .map(|d| d.found)
}

/// A squash checkpoint recorded over files the database ran is a marker
/// (item 28): `down 1` and `--to` it roll back what follows, drift reads
/// the history; past it, with the files kept, it goes with them.
async fn a_squash_marker_rolls_back_what_follows(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    thirty_files(&dir);
    migrate(pool, &dir, &opts()).await.unwrap();
    let mid = fresh(b).await.unwrap();
    let to_ten = Options {
        up_to: Some("0010_s10".into()),
        ..opts()
    };
    migrate(&mid.pool, &dir, &to_ten).await.unwrap();
    let behind = fresh(b).await.unwrap();
    migrate(&behind.pool, &dir, &to_ten).await.unwrap();
    squash::squash(&dir, &dir, "project", "0001_s1", "0020_s20").unwrap();
    // Between squash and apply, drift compares the history.
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0020_squash"]);
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    let back = downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(back.rolled_back, ["0030_s30"], "{b:?}");
    let back = downgrade_to(pool, &dir, "0020_squash", &opts())
        .await
        .unwrap();
    assert_eq!(back.rolled_back.len(), 9, "{:?}", back.rolled_back);
    assert_eq!(back.rolled_back[0], "0029_s29");
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied.len(),
        10
    );
    // Past the marker, with the replaced files on disk: it goes too.
    let back = downgrade_to(pool, &dir, "0019_s19", &opts()).await.unwrap();
    assert!(
        back.rolled_back
            .ends_with(&["0020_squash".into(), "0020_s20".into()]),
        "{:?}",
        back.rolled_back
    );
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    // Mid-range with the files kept: the rest runs from them (item 30).
    let rep = migrate(&mid.pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied.len(), 21, "{:?}", rep.applied);
    assert_eq!(rep.applied[9], "0020_s20");
    assert_eq!(rep.applied[10], "0020_squash");
    // After prune it still compares what ran, from the stored bodies.
    squash::prune(&dir, &dir, "0020_squash", &PruneGate::Assumed).unwrap();
    // Mid-range without the files: refused, naming the release to use (9.6).
    let e = migrate(&behind.pool, &dir, &opts()).await.unwrap_err();
    assert_eq!(e.code(), Some(Code::Behind), "{e}");
    assert!(e.to_string().contains("last release of your app"), "{e}");
    assert_eq!(drift_of(&mid.pool).await, Some(Vec::new()), "{b:?}");
    raw_execute_pool("ALTER TABLE sq_t3 DROP COLUMN c9", Vec::new(), &mid.pool)
        .await
        .unwrap();
    assert!(
        drift_of(&mid.pool).await.is_some_and(|d| !d.is_empty()),
        "{b:?}"
    );
    let empty = fresh(b).await.unwrap();
    assert_eq!(drift_of(&empty.pool).await, None, "nothing compared");
}

/// Rollback preflight (7.1): an integer narrowing back and a partial unique
/// coming back are blockers before any statement, every one printed.
async fn rollback_preflight_sees_narrowing_and_partial_uniques(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let ix = json!({"name": "pf_code_live", "columns": ["code"], "unique": true,
        "where": "n > 0", "skipped_on": ["mysql"]});
    let mut add = ix.clone();
    add["op"] = json!("add_index");
    add["v"] = json!(1);
    add["table"] = json!("pf_t");
    put(
        &dir,
        "0001_t",
        &v2(
            "0001_t",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "pf_t", "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                       {"column": "n", "ty": "i32", "nullable": true},
                       {"column": "code", "ty": "string", "max_length": 20, "nullable": true}]}},
            add]),
        ),
    );
    put(
        &dir,
        "0002_wide",
        &v2(
            "0002_wide",
            &["0001_t"],
            json!([{"op": "alter_column", "v": 1, "table": "pf_t", "column": "n",
            "changes": {"ty": {"from": "i32", "to": "i64"}}}]),
        ),
    );
    put(
        &dir,
        "0003_free",
        &v2(
            "0003_free",
            &["0002_wide"],
            json!([{"op": "drop_index", "v": 1, "table": "pf_t", "name": "pf_code_live",
            "was": ix}]),
        ),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO pf_t (id, n, code) VALUES (1, 5000000000, 'a'), (2, 1, 'b'), (3, 2, 'b')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    for dry_run in [true, false] {
        let o = Options { dry_run, ..opts() };
        let e = downgrade(pool, &dir, 3, &o).await.unwrap_err();
        assert_eq!(e.code(), Some(Code::Blocked), "{b:?}: {e}");
        let msg = e.to_string();
        assert!(msg.contains("narrows back to i32"), "{msg}");
        if b != B::My {
            assert!(msg.contains("unique `pf_code_live`"), "{msg}");
        }
    }
    assert_eq!(rows(pool).await.len(), 3, "nothing ran");
}

/// A pending MySQL trigger, run by a login without `SUPER` while the binary
/// log is on and function creators are not trusted, is refused before any
/// statement (error 1419 otherwise); a login with `SUPER`, other backends and
/// plans with no trigger are not affected.
async fn a_mysql_trigger_needs_super_under_the_binary_log(b: B) {
    let trigger = json!({"op": "raw_sql", "v": 1, "id": "rv_trg", "state": [],
        "tx": "autocommit",
        "probe": {"sql": {"mysql": "SELECT 1 FROM information_schema.triggers \
                                    WHERE trigger_schema = DATABASE() \
                                    AND trigger_name = 'rv_author_bi'",
                          "postgres": null, "sqlite": null}},
        "up": {"mysql": "CREATE TRIGGER rv_author_bi BEFORE INSERT ON rv_author \
                         FOR EACH ROW SET NEW.name = 'x'",
               "postgres": null, "sqlite": null}});
    let trigger_dir = || {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        put(
            &dir,
            "0001_trg",
            &v2("0001_trg", &[], json!([author(), trigger.clone()])),
        );
        (root, dir)
    };
    // A login with SUPER (the test admin), and PG and SQLite, run it.
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = trigger_dir();
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    if b != B::My {
        return;
    }
    let Some(restricted) = fresh(b).await else {
        return;
    };
    let (admin_url, name) = restricted.drop.clone().expect("a server database");
    let admin = Pool::connect(&admin_url).await.unwrap();
    let d = admin.dialect();
    let vars: Vec<(i64, i64)> =
        raw_query_pool(d.binlog_routine_trust_sql().unwrap(), Vec::new(), &admin)
            .await
            .unwrap();
    if vars != [(1, 0)] {
        eprintln!("binary log off or function creators trusted here: nothing to refuse");
        return;
    }
    let user = format!("u_{}", name.trim_start_matches("rustango_v2run_"));
    let account = format!("{}@'%'", d.quote_literal(&user));
    for sql in [
        format!("CREATE USER {account} IDENTIFIED BY 'pw'"),
        format!("GRANT ALL ON {}.* TO {account}", d.quote_ident(&name)),
    ] {
        raw_execute_pool(&sql, Vec::new(), &admin).await.unwrap();
    }
    let (scheme_and_creds, rest) = restricted.url.rsplit_once('@').unwrap();
    let scheme = scheme_and_creds.split("://").next().unwrap();
    let limited = Pool::connect(&format!("{scheme}://{user}:pw@{rest}"))
        .await
        .unwrap();
    let (_root2, dir2) = trigger_dir();
    let refused = migrate(&limited, &dir2, &opts()).await;
    let nothing_ran = rows_if_any(&restricted.pool).await.is_empty()
        && columns(&restricted.pool, "rv_author").await.is_empty();
    let (_root3, dir3) = project();
    let control = migrate(&limited, &dir3, &opts()).await;
    limited.close().await;
    let _ = raw_execute_pool(&format!("DROP USER {account}"), Vec::new(), &admin).await;
    admin.close().await;
    let e = match refused {
        Ok(rep) => panic!("expected a refusal, got {rep:?}"),
        Err(e) => e,
    };
    assert_eq!(e.code(), Some(Code::BinlogRoutine), "{e}");
    assert!(
        e.to_string()
            .contains("SET PERSIST log_bin_trust_function_creators = ON"),
        "{e}"
    );
    assert!(nothing_ran, "the refused run left no ledger and no table");
    assert!(
        columns(&restricted.pool, "rv_author").await.len() > 2,
        "the control ran: {control:?}"
    );
    control.unwrap();
}

/// The ledger's rows, none when its table is not there yet.
async fn rows_if_any(pool: &Pool) -> Vec<String> {
    Ledger::default_names()
        .rows(pool)
        .await
        .map(|r| r.into_iter().map(|r| r.id).collect())
        .unwrap_or_default()
}

/// Every static blocker is printed, not the first.
async fn every_rollback_blocker_is_printed(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    let raw = json!([{"op": "raw_sql", "v": 1, "id": "x_raw", "state": [],
        "up": {"any": "UPDATE rv_author SET name = name WHERE 1 = 0"}}]);
    let drop = json!([{"op": "drop_column", "v": 1, "table": "rv_author", "column": "bio",
        "was": {"column": "bio", "ty": "string", "max_length": 80, "nullable": true}}]);
    put(&dir, "0003_x", &v2("0003_x", &["0002_bio"], raw));
    put(&dir, "0004_y", &v2("0004_y", &["0003_x"], drop));
    migrate(pool, &dir, &opts()).await.unwrap();
    let e = downgrade(pool, &dir, 2, &opts()).await.unwrap_err();
    let msg = e.to_string();
    assert!(
        msg.contains("x_raw") && msg.contains("rv_author.bio"),
        "{msg}"
    );
}

/// A raw op with `tx: autocommit` and `probe: "state"` rolls back: its
/// inverse reverses the declared state, which the probe then checks.
async fn a_raw_op_with_a_state_probe_rolls_back(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_author",
        &v2("0001_author", &[], json!([author()])),
    );
    put(
        &dir,
        "0002_ix",
        &v2("0002_ix", &["0001_author"], raw_index()),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let t = catalog::read_table(pool, "rv_author")
        .await
        .unwrap()
        .unwrap();
    assert!(!t.indexes.iter().any(|i| i.name == "rv_raw_ix"), "{b:?}");
}

/// A second squash over the first lists only real files, so a database
/// that ran them one by one records it; its kept data ops follow the rule.
async fn a_second_squash_replaces_only_real_files(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let seed = json!({"op": "data_sql", "v": 1, "id": "seed_v1", "tables": {"write": ["s2_a"]},
        "up": {"any": "INSERT INTO {{t:s2_a}} ({{c:id}}) VALUES (1)"},
        "down": {"any": "DELETE FROM {{t:s2_a}}"}});
    let create = |t: &str| {
        json!({"op": "create_table", "v": 1, "table": {"name": t, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}})
    };
    let col = |t: &str, c: &str| {
        json!({"op": "add_column", "v": 1, "table": t,
            "column": {"column": c, "ty": "i32", "nullable": true}})
    };
    let files = [
        ("0001_a", json!([create("s2_a"), seed])),
        ("0002_b", json!([create("s2_b")])),
        ("0003_c", json!([col("s2_b", "c")])),
        ("0004_d", json!([col("s2_b", "d")])),
        ("0005_e", json!([col("s2_a", "e")])),
    ];
    let mut parent: Vec<&str> = Vec::new();
    for (id, ops) in &files {
        put(&dir, id, &v2(id, &parent, ops.clone()));
        parent = vec![id];
    }
    migrate(pool, &dir, &opts()).await.unwrap();
    squash::squash(&dir, &dir, "project", "0001_a", "0003_c").unwrap();
    // The first checkpoint's kept seed meets a later change to its table.
    let refused = squash::squash(&dir, &dir, "project", "0003_squash", "0005_e").unwrap_err();
    assert_eq!(refused.code, Code::Checkpoint, "{refused}");
    let path = squash::squash(&dir, &dir, "project", "0003_squash", "0004_d").unwrap();
    let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        v["replaces"],
        json!(["0001_a", "0002_b", "0003_c", "0004_d"]),
        "{b:?}"
    );
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0004_squash"]);
    let removed = squash::prune(&dir, &dir, "0004_squash", &PruneGate::Assumed).unwrap();
    assert_eq!(
        removed.len(),
        5,
        "the older checkpoint goes too: {removed:?}"
    );
    load::load_project(&dir).unwrap();
}

/// Online `check` reads a default-only change against the column's type.
async fn a_default_only_change_checks_the_real_type(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_item",
        &v2(
            "0001_item",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "ck_item", "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                       {"column": "qty", "ty": "i32", "nullable": true, "default": "1"}]}}]),
        ),
    );
    put(
        &dir,
        "0002_qty",
        &v2(
            "0002_qty",
            &["0001_item"],
            json!([{"op": "alter_column", "v": 1, "table": "ck_item", "column": "qty",
            "changes": {"default": {"from": "1", "to": "2"}}}]),
        ),
    );
    let found = check::check(&dir, &[backend_of(pool)], None, Some(pool))
        .await
        .unwrap();
    assert!(
        found.iter().all(|f| f.severity != Severity::Error),
        "{b:?}: {found:?}"
    );
}

/// A v1 project with a many-to-many field adopts (the junction as v1 made
/// it), then `make` a change, apply, roll back, drift clean throughout.
async fn a_v1_many_to_many_project_adopts_and_makes(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let table = |name: &str| {
        json!({"name": name, "model": name, "fields": [
            v1_field("id", "i64", json!({"primary_key": true, "auto": true, "nullable": false}))]})
    };
    let m2m = json!({"through": "mm_post_tags", "src_table": "mm_post", "src_col": "post_id",
        "dst_table": "mm_tag", "dst_col": "tag_id"});
    let snap = json!({"tables": [table("mm_post"), table("mm_tag")], "m2m_tables": [m2m.clone()]});
    put(
        &dir,
        "0001_initial",
        &json!({"name": "0001_initial", "created_at": "", "snapshot": snap,
        "forward": [{"schema": {"CreateTable": "mm_post"}}, {"schema": {"CreateTable": "mm_tag"}},
                    {"schema": {"CreateM2MTable": m2m}}]}),
    );
    migrate::migrate(pool, &dir).await.unwrap();
    adopt::adopt(&dir, backend_of(pool)).unwrap();
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0002_adopt"]);
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    let mut models: crate::migrate::snapshot::SchemaSnapshot =
        serde_json::from_value(snap).unwrap();
    models.tables[0].fields.push(
        serde_json::from_value(v1_field("title", "string", json!({"max_length": 40}))).unwrap(),
    );
    let mk = super::super::make::MakeOptions {
        backends: vec![backend_of(pool)],
        ..super::super::make::MakeOptions::default()
    };
    super::super::make::make(&dir, &dir, &models, &mk)
        .unwrap()
        .unwrap();
    assert_eq!(migrate(pool, &dir, &opts()).await.unwrap().applied.len(), 1);
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    assert_eq!(columns(pool, "mm_post_tags").await, ["post_id", "tag_id"]);
}

/// `add_composite_fk` applies, matches the catalog, probes its orphans on
/// rollback and rolls back on every backend.
async fn a_composite_fk_applies_and_rolls_back(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let i64c =
        |c: &str, pk: bool| json!({"column": c, "ty": "i64", "primary_key": pk, "nullable": !pk});
    put(
        &dir,
        "0001_t",
        &v2(
            "0001_t",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "cf_parent", "scope": "tenant",
                "fields": [i64c("a", true), i64c("b", true)]}},
            {"op": "create_table", "v": 1, "table": {"name": "cf_child", "scope": "tenant",
                "fields": [i64c("id", true), i64c("pa", false), i64c("pb", false)]},
             "indexes": [{"name": "cf_child_pa_pb_idx", "columns": ["pa", "pb"]}]}]),
        ),
    );
    let fk = json!({"name": "cf_child_parent_fkey", "columns": ["pa", "pb"], "to": "cf_parent",
        "on": ["a", "b"]});
    put(
        &dir,
        "0002_fk",
        &v2(
            "0002_fk",
            &["0001_t"],
            json!([{"op": "add_composite_fk", "v": 1, "table": "cf_child", "fk": fk}]),
        ),
    );
    put(
        &dir,
        "0003_free",
        &v2(
            "0003_free",
            &["0002_fk"],
            json!([{"op": "drop_composite_fk", "v": 1, "table": "cf_child", "was": fk}]),
        ),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    raw_execute_pool(
        "INSERT INTO cf_child (id, pa, pb) VALUES (1, 7, 7)",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let e = downgrade(pool, &dir, 1, &opts()).await.unwrap_err();
    assert!(e.to_string().contains("point nowhere"), "{b:?}: {e}");
    raw_execute_pool("DELETE FROM cf_child", Vec::new(), pool)
        .await
        .unwrap();
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    downgrade(pool, &dir, 1, &opts()).await.unwrap();
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

// ---- bug hunt on develop (item 30) ----

/// A table with an `id` key and, with `fk_to`, a covered FK column `p_id`.
fn hb_table(name: &str, fk_to: Option<&str>) -> Value {
    let mut fields =
        vec![json!({"column": "id", "ty": "i64", "primary_key": true, "nullable": false})];
    let mut v = json!({"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant"}});
    if let Some(to) = fk_to {
        fields.push(json!({"column": "p_id", "ty": "i64", "nullable": true,
            "fk": {"name": format!("{name}_p_id_fkey"), "to": to, "on": "id"}}));
        v["indexes"] = json!([{"name": format!("{name}_p_id_idx"), "columns": ["p_id"]}]);
    }
    v["table"]["fields"] = json!(fields);
    v
}

fn in_app(app: &str, id: &str, parents: &[&str], ops: Value) -> Value {
    let mut v = v2(id, parents, ops);
    v["app"] = json!(app);
    v
}

/// A squash marker over rows with another app's row between them (it
/// points at a squashed table): drift and rollback replay it, and the
/// rolled-back file applies again.
async fn a_marker_over_another_apps_row_rolls_back(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_a",
        &v2("0001_a", &[], json!([hb_table("hb_post", None)])),
    );
    let mut x = in_app(
        "comments",
        "0001_x",
        &[],
        json!([hb_table("hb_comment", Some("hb_post"))]),
    );
    x["depends_on"] = json!(["project:0001_a"]);
    put(&root.path().join("comments/migrations"), "0001_x", &x);
    put(
        &dir,
        "0002_b",
        &v2("0002_b", &["0001_a"], json!([hb_table("hb_tag", None)])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    let ids: Vec<String> = rows(pool).await.into_iter().map(|r| r.0).collect();
    assert_eq!(ids, ["0001_a", "0001_x", "0002_b"], "{b:?}");
    squash::squash(&dir, &dir, "project", "0001_a", "0002_b").unwrap();
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0002_squash"]);
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    let back = downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(back.rolled_back.contains(&"0002_b".to_owned()), "{back:?}");
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0002_b", "0002_squash"], "{b:?}");
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// Rolling back into a squashed range whose files are kept leaves a
/// database this release applies again: it runs the missing files, then
/// records the marker.
async fn down_into_a_kept_squash_applies_again(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_a",
        &v2("0001_a", &[], json!([hb_table("dk_a", None)])),
    );
    put(
        &dir,
        "0002_b",
        &v2("0002_b", &["0001_a"], json!([hb_table("dk_b", None)])),
    );
    put(
        &dir,
        "0003_c",
        &v2("0003_c", &["0002_b"], json!([hb_table("dk_c", None)])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    squash::squash(&dir, &dir, "project", "0001_a", "0002_b").unwrap();
    assert_eq!(
        migrate(pool, &dir, &opts()).await.unwrap().applied,
        ["0002_squash"]
    );
    let back = downgrade(pool, &dir, 2, &opts()).await.unwrap();
    assert!(back.rolled_back.contains(&"0002_b".to_owned()), "{back:?}");
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0002_b", "0002_squash", "0003_c"], "{b:?}");
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    downgrade_to(pool, &dir, "0001_a", &opts()).await.unwrap();
    let ids: Vec<String> = rows(pool).await.into_iter().map(|r| r.0).collect();
    assert_eq!(ids, ["0001_a"], "{b:?}");
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// Rollback preflight probes each need under the names the rows have now:
/// a later rename is followed back, and a need on a column an earlier
/// reverse data step writes is probed after that step.
async fn rollback_preflight_follows_renames_and_data_steps(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let string = |c: &str| json!({"column": c, "ty": "string", "max_length": 50, "nullable": true});
    let id = json!({"column": "id", "ty": "i64", "primary_key": true, "nullable": false});
    let wide = |t: &str, c: &str| {
        json!({"op": "alter_column", "v": 1, "table": t, "column": c,
            "changes": {"max_length": {"from": 50, "to": 200}}})
    };
    put(
        &dir,
        "0001_t",
        &v2(
            "0001_t",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "pr_t", "scope": "tenant",
                    "fields": [id, string("name")]}},
                {"op": "create_table", "v": 1, "table": {"name": "pr_d", "scope": "tenant",
                    "fields": [id, string("code")]}}]),
        ),
    );
    put(
        &dir,
        "0002_wide",
        &v2("0002_wide", &["0001_t"], json!([wide("pr_t", "name")])),
    );
    put(
        &dir,
        "0003_ren",
        &v2(
            "0003_ren",
            &["0002_wide"],
            json!([{"op": "rename_column", "v": 1, "table": "pr_t", "from": "name", "to": "title"}]),
        ),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    let long = "x".repeat(120);
    raw_execute_pool(
        &format!("INSERT INTO pr_t (id, title) VALUES (1, '{long}')"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    for dry_run in [true, false] {
        let o = Options { dry_run, ..opts() };
        let e = downgrade(pool, &dir, 2, &o).await.unwrap_err();
        assert_eq!(e.code(), Some(Code::Blocked), "{b:?}: {e}");
        assert!(e.to_string().contains("narrows back to 50"), "{e}");
    }
    assert_eq!(columns(pool, "pr_t").await, ["id", "title"], "nothing ran");
    raw_execute_pool("DELETE FROM pr_t", Vec::new(), pool)
        .await
        .unwrap();
    downgrade(pool, &dir, 2, &opts()).await.unwrap();
    // A reverse data step that writes the column runs first; its probe after it.
    let touch = json!({"op": "data_sql", "v": 1, "id": "touch_v1",
        "tables": {"write": ["pr_d.code"]},
        "up": {"any": "UPDATE {{t:pr_d}} SET {{c:code}} = {{c:code}} WHERE 1 = 0"},
        "down": {"any": "UPDATE {{t:pr_d}} SET {{c:code}} = {{c:code}} WHERE 1 = 0"}});
    put(
        &dir,
        "0002_wide",
        &v2(
            "0002_wide",
            &["0001_t"],
            json!([wide("pr_d", "code"), touch]),
        ),
    );
    fs::remove_file(dir.join("0003_ren.json")).unwrap();
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        &format!("INSERT INTO pr_d (id, code) VALUES (1, '{long}')"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let e = downgrade(pool, &dir, 1, &opts()).await.unwrap_err();
    assert_eq!(e.code(), Some(Code::Blocked), "{b:?}: {e}");
    assert!(e.to_string().contains("narrows back to 50"), "{e}");
    raw_execute_pool("UPDATE pr_d SET code = 'short'", Vec::new(), pool)
        .await
        .unwrap();
    downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rows(pool).await.len(), 1);
}

/// Rolling back `case_insensitive: true -> false` probes the unique index
/// on the folded values before any statement.
async fn a_case_insensitive_rollback_probes_folded_duplicates(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_u",
        &v2(
            "0001_u",
            &[],
            json!([{"op": "create_extension", "v": 1, "name": "citext",
                    "skipped_on": ["mysql", "sqlite"]},
                {"op": "create_table", "v": 1, "table": {"name": "ci_users", "scope": "tenant",
                    "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                               {"column": "email", "ty": "string", "max_length": 100,
                                "nullable": true, "case_insensitive": true}]},
                 "indexes": [{"name": "ci_users_email_key", "columns": ["email"], "unique": true}]}]),
        ),
    );
    put(
        &dir,
        "0002_cs",
        &v2(
            "0002_cs",
            &["0001_u"],
            json!([{"op": "alter_column", "v": 1, "table": "ci_users", "column": "email",
                "changes": {"case_insensitive": {"from": true, "to": false}}}]),
        ),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    if b == B::My {
        // MySQL's default collation folds case too: no such rows can exist.
        return;
    }
    raw_execute_pool(
        "INSERT INTO ci_users (id, email) VALUES (1, 'A@x'), (2, 'a@x')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let e = downgrade(pool, &dir, 1, &opts()).await.unwrap_err();
    assert_eq!(e.code(), Some(Code::Blocked), "{b:?}: {e}");
    assert!(e.to_string().contains("ci_users_email_key"), "{e}");
    assert_eq!(rows(pool).await.len(), 2, "nothing ran");
    raw_execute_pool("DELETE FROM ci_users WHERE id = 2", Vec::new(), pool)
        .await
        .unwrap();
    downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
}

/// A squash of an app with an FK into another app installs on a fresh
/// database with the fast path off: the checkpoint keeps the range's
/// cross-app `depends_on`, and its FK order sees the other app's tables.
async fn a_squash_with_a_cross_app_fk_installs_fresh(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let blog = root.path().join("blog/migrations");
    put(
        &dir,
        "0001_a",
        &v2("0001_a", &[], json!([hb_table("sx_a", None)])),
    );
    put(
        &dir,
        "0002_b",
        &v2("0002_b", &["0001_a"], json!([hb_table("sx_b", None)])),
    );
    let mut post = in_app(
        "blog",
        "0001_post",
        &[],
        json!([hb_table("sx_post", Some("sx_b"))]),
    );
    post["depends_on"] = json!(["project:0002_b"]);
    put(&blog, "0001_post", &post);
    let col = |c: &str| {
        json!([{"op": "add_column", "v": 1, "table": "sx_post",
            "column": {"column": c, "ty": "i32", "nullable": true}}])
    };
    put(
        &blog,
        "0002_x",
        &in_app("blog", "0002_x", &["0001_post"], col("x")),
    );
    put(
        &blog,
        "0003_y",
        &in_app("blog", "0003_y", &["0002_x"], col("y")),
    );
    let path = squash::squash(&dir, &blog, "blog", "0001_post", "0003_y").unwrap();
    let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(v["depends_on"], json!(["project:0002_b"]));
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// A fresh install from a squash checkpoint creates the extension before
/// the table that uses it, then runs the kept raw SQL (a trigger); drift
/// reports the extension once it is gone (PG only).
async fn a_squash_installs_its_extension_and_raw_sql_fresh(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let ci = json!({"column": "name", "ty": "string", "max_length": 50, "nullable": true,
                    "case_insensitive": true});
    put(
        &dir,
        "0001_a",
        &v2(
            "0001_a",
            &[],
            json!([
        {"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]},
        {"op": "create_table", "v": 1, "table": {"name": "sq_item", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}, ci]}},
        {"op": "create_table", "v": 1, "table": {"name": "sq_log", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false},
            {"column": "name", "ty": "string", "max_length": 50, "nullable": true}]}}]),
        ),
    );
    put(
        &dir,
        "0002_trg",
        &v2(
            "0002_trg",
            &["0001_a"],
            json!([
        {"op": "raw_sql", "v": 1, "id": "sq_fn", "state": [],
         "up": {"postgres": "CREATE FUNCTION sq_log_fn() RETURNS trigger LANGUAGE plpgsql AS $$ \
                BEGIN INSERT INTO sq_log (name) VALUES (NEW.name); RETURN NEW; END $$",
                "mysql": null, "sqlite": null},
         "down": {"postgres": "DROP FUNCTION sq_log_fn()", "mysql": null, "sqlite": null}},
        {"op": "raw_sql", "v": 1, "id": "sq_trg", "state": [], "tx": "autocommit",
         "up": {"postgres": "CREATE TRIGGER sq_t AFTER INSERT ON sq_item FOR EACH ROW \
                EXECUTE FUNCTION sq_log_fn()",
                "mysql": "CREATE TRIGGER sq_t AFTER INSERT ON sq_item FOR EACH ROW \
                INSERT INTO sq_log (name) VALUES (NEW.name)",
                "sqlite": "CREATE TRIGGER sq_t AFTER INSERT ON sq_item \
                BEGIN INSERT INTO sq_log (name) VALUES (new.name); END"},
         "down": {"postgres": "DROP TRIGGER sq_t ON sq_item", "mysql": "DROP TRIGGER sq_t",
                  "sqlite": "DROP TRIGGER sq_t"},
         "probe": {"sql": {
            "postgres": "SELECT 1 FROM pg_trigger WHERE tgname = 'sq_t'",
            "mysql": "SELECT 1 FROM information_schema.triggers \
                      WHERE trigger_schema = DATABASE() AND trigger_name = 'sq_t'",
            "sqlite": "SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'sq_t'"}}}]),
        ),
    );
    put(
        &dir,
        "0003_x",
        &v2(
            "0003_x",
            &["0002_trg"],
            json!([
        {"op": "add_column", "v": 1, "table": "sq_item",
         "column": {"column": "x", "ty": "i32", "nullable": true}}]),
        ),
    );
    squash::squash(&dir, &dir, "project", "0001_a", "0003_x").unwrap();
    for id in ["0001_a", "0002_trg", "0003_x"] {
        fs::remove_file(dir.join(format!("{id}.json"))).unwrap();
    }
    let rep = migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0003_squash"], "{b:?}");
    raw_execute_pool(
        "INSERT INTO sq_item (id, name) VALUES (1, 'Ab')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM sq_log").await,
        1,
        "{b:?}: the trigger"
    );
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
    if b == B::Pg {
        let ext = "SELECT COUNT(*) FROM pg_extension WHERE extname = 'citext'";
        assert_eq!(count(pool, ext).await, 1);
        // Under tenancy it belongs in `extensions`; here it went to `public`.
        let name = ["citext".to_owned()];
        let off = probe::missing_extensions(pool, &name, Some("extensions"))
            .await
            .unwrap();
        assert_eq!(off.len(), 1, "{off:?}");
        assert_eq!(off[0].what, probe::EXTENSION_SCHEMA);
        raw_execute_pool("DROP EXTENSION citext CASCADE", Vec::new(), pool)
            .await
            .unwrap();
        let diff = drift_of(pool).await.unwrap();
        assert!(
            diff.iter().any(|l| l.contains("citext extension")),
            "{diff:?}"
        );
    }
}

/// A fast fresh install cut off after its first unit finishes on the next
/// run: the rest of the install resumes, the later files record no SQL.
async fn a_cut_off_fast_fresh_install_finishes(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_a",
        &v2("0001_a", &[], json!([hb_table("ff_a", None)])),
    );
    put(
        &dir,
        "0002_b",
        &v2(
            "0002_b",
            &["0001_a"],
            json!([hb_table("ff_b", Some("ff_a"))]),
        ),
    );
    put(
        &dir,
        "0003_c",
        &v2("0003_c", &["0002_b"], json!([hb_table("ff_c", None)])),
    );
    let fast = Options {
        fast_fresh: true,
        ..opts()
    };
    let cut = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..fast.clone()
    };
    migrate(pool, &dir, &cut).await.unwrap_err();
    let rep = migrate(pool, &dir, &fast)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0001_a", "0002_b", "0003_c"], "{b:?}");
    assert!(rows(pool).await.iter().all(|r| r.1 == RowState::Applied));
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// A finished fast fresh install rolled back part way: the next apply runs
/// the files' SQL again, the old event records nothing.
async fn a_rolled_back_fast_fresh_install_applies_with_sql(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_a",
        &v2("0001_a", &[], json!([hb_table("fr_a", None)])),
    );
    put(
        &dir,
        "0002_b",
        &v2("0002_b", &["0001_a"], json!([hb_table("fr_b", None)])),
    );
    put(
        &dir,
        "0003_c",
        &v2("0003_c", &["0002_b"], json!([hb_table("fr_c", None)])),
    );
    let fast = Options {
        fast_fresh: true,
        ..opts()
    };
    migrate(pool, &dir, &fast).await.unwrap();
    downgrade_to(pool, &dir, "project:0001_a", &opts())
        .await
        .unwrap();
    assert!(columns(pool, "fr_b").await.is_empty(), "{b:?}");
    migrate(pool, &dir, &fast)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(columns(pool, "fr_b").await, ["id"], "{b:?}");
    assert_eq!(columns(pool, "fr_c").await, ["id"], "{b:?}");
    assert_eq!(drift_of(pool).await, Some(Vec::new()), "{b:?}");
}

/// A new file sorting inside an old fast fresh install's range is not one
/// of its files: it runs its SQL.
async fn a_new_file_before_a_fast_fresh_tip_runs_its_sql(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let blog = root.path().join("blog/migrations");
    put(
        &blog,
        "0001_a",
        &in_app("blog", "0001_a", &[], json!([hb_table("fn_a", None)])),
    );
    put(
        &dir,
        "0001_p",
        &v2("0001_p", &[], json!([hb_table("fn_p", None)])),
    );
    let fast = Options {
        fast_fresh: true,
        ..opts()
    };
    migrate(pool, &dir, &fast).await.unwrap();
    put(
        &blog,
        "0002_b",
        &in_app(
            "blog",
            "0002_b",
            &["0001_a"],
            json!([hb_table("fn_b", None)]),
        ),
    );
    let rep = migrate(pool, &dir, &fast)
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0002_b"], "{b:?}");
    assert_eq!(columns(pool, "fn_b").await, ["id"], "{b:?}");
}

/// A squash checkpoint installing fresh over a table no ledger owns is
/// refused before the system chain and the ledger exist.
async fn a_squash_over_an_existing_table_is_refused_before_any_write(b: B) {
    let Some(db) = fresh(b).await else { return };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_a",
        &v2("0001_a", &[], json!([hb_table("su_a", None)])),
    );
    put(
        &dir,
        "0002_b",
        &v2("0002_b", &["0001_a"], json!([hb_table("su_b", None)])),
    );
    squash::squash(&dir, &dir, "project", "0001_a", "0002_b").unwrap();
    raw_execute_pool(
        "CREATE TABLE su_b (id BIGINT PRIMARY KEY)",
        Vec::new(),
        &db.pool,
    )
    .await
    .unwrap();
    assert_eq!(
        code(migrate(&db.pool, &dir, &opts()).await),
        Code::Unowned,
        "{b:?}"
    );
    untouched(&db.pool, b).await;
}

/// A schema unit takes SQLite's write lock at `BEGIN`: its schema read must
/// not let another writer commit first, which fails the DDL at once with
/// "database is locked" (a deferred tx cannot upgrade past that commit).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_sqlite_schema_unit_holds_the_write_lock_from_begin() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}?mode=rwc", dir.path().join("lock.db").display());
    let pool = Pool::connect(&url).await.unwrap();
    raw_execute_pool("CREATE TABLE beat (n INTEGER)", Vec::new(), &pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let mut tx = super::schema_tx(&mut conn).await.unwrap();
    let writer = tokio::spawn({
        let pool = pool.clone();
        async move { raw_execute_pool("INSERT INTO beat VALUES (1)", Vec::new(), &pool).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    raw_execute_tx("CREATE TABLE made (n INTEGER)", Vec::new(), &mut tx)
        .await
        .expect("the schema unit lost its write to a concurrent writer");
    tx.commit().await.unwrap();
    writer
        .await
        .unwrap()
        .expect("the other writer waits, then writes");
}

/// The SQLite holder's beat file comes before its ledger beat, which waits
/// behind the database's write lock (a holder's own unit): a waiter must
/// never find a live holder without a beat (seen on Windows).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_beat_file_comes_before_the_ledger_beat() {
    use crate::sql::sqlx::Connection as _;
    let Some(db) = fresh(B::Lite).await else {
        return;
    };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    let mut unit = SqliteConnection::connect(&db.url).await.unwrap();
    crate::sql::sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut unit)
        .await
        .unwrap();
    let file = runner::sqlite_beat_file(pool).await.unwrap();
    let ledger = Ledger::default_names();
    let check = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        runner::sqlite_beat_age(&file)
    };
    let age = tokio::select! {
        a = check => a,
        never = heartbeats(pool, &ledger, Duration::from_millis(100)) => match never {},
    };
    drop(unit);
    assert!(age.is_some_and(|a| a < Duration::from_secs(2)), "{age:?}");
}

/// A `database` file that depends on another alias's file runs after it,
/// whatever the aliases' names: here the dependent alias sorts first.
async fn aliases_run_in_dependency_order(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (first, second) = (fresh(b).await.unwrap(), fresh(b).await.unwrap());
    let early = format!("mv2_aa_{b:?}").to_lowercase();
    let late = format!("mv2_zz_{b:?}").to_lowercase();
    databases::register(early.clone(), first.pool.clone());
    databases::register(late.clone(), second.pool.clone());
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(&dir, "0001_items", &v2("0001_items", &[], json!([])));
    let file = |app: &str, id: &str, alias: &str, table: &str| {
        let mut v = v2(
            id,
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": table, "scope": "database",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        );
        v["app"] = json!(app);
        v["target"] = json!("database");
        v["database"] = json!(alias);
        v
    };
    let mut archived = file("archive", "0001_archived", &early, "dep_archived");
    archived["depends_on"] = json!(["reports:0001_publish"]);
    put(
        &root.path().join("archive/migrations"),
        "0001_archived",
        &archived,
    );
    put(
        &root.path().join("reports/migrations"),
        "0001_publish",
        &file("reports", "0001_publish", &late, "dep_publish"),
    );
    let rep = migrate(&db.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(
        rep.applied,
        ["0001_items", "0001_publish", "0001_archived"],
        "{b:?}"
    );
}

/// `down --to` on a database with no ledger refuses before it makes one.
async fn down_to_on_an_empty_database_creates_no_ledger(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = project();
    for dry_run in [true, false] {
        let o = Options { dry_run, ..opts() };
        downgrade_to(&db.pool, &dir, "project:0001_author", &o)
            .await
            .expect_err("nothing is applied");
        untouched(&db.pool, b).await;
        let events = Ledger::default_names().events;
        assert!(
            !migrate::try_table_exists_here(&db.pool, &events)
                .await
                .unwrap(),
            "{b:?}: `{events}`"
        );
    }
}

/// A fresh install leaves an `on_fresh: "skip"` step out, through a resume
/// and on the fast path, and its `down` never runs on rollback.
async fn fresh_skip_survives_resume_and_rollback(b: B) {
    let Some(interrupted) = fresh(b).await else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_scores",
        &v2(
            "0001_scores",
            &[],
            json!([
                {"op":"create_table", "v":1, "table":{"name":"fresh_scores", "scope":"tenant", "fields":[
                    {"column":"id","ty":"i64","primary_key":true,"nullable":false},
                    {"column":"score","ty":"i64","nullable":false}]}}
            ]),
        ),
    );
    put(
        &dir,
        "0002_seed",
        &v2(
            "0002_seed",
            &["0001_scores"],
            json!([
                {"op":"data_sql", "v":1, "id":"seed_scores", "tables":{"write":["fresh_scores"]},
                    "up":{"any":"INSERT INTO {{t:fresh_scores}} ({{c:id}}, {{c:score}}) VALUES (1, 0)"},
                    "down":{"any":"DELETE FROM {{t:fresh_scores}} WHERE {{c:id}} = 1"}}
            ]),
        ),
    );
    put(
        &dir,
        "0003_upgrade",
        &v2(
            "0003_upgrade",
            &["0002_seed"],
            json!([
                {"op":"data_sql", "v":1, "id":"upgrade_scores", "on_fresh":"skip",
                    "tables":{"write":["fresh_scores.score"]},
                    "up":{"any":"UPDATE {{t:fresh_scores}} SET {{c:score}} = {{c:score}} + 10"},
                    "down":{"any":"UPDATE {{t:fresh_scores}} SET {{c:score}} = {{c:score}} - 10"}}
            ]),
        ),
    );
    let score = |db: &Db| {
        let pool = db.pool.clone();
        async move { count(&pool, "SELECT score FROM fresh_scores WHERE id = 1").await }
    };
    let crashing = Options {
        crash: Some(Crash::BeforeUnit(1)),
        ..opts()
    };
    migrate(&interrupted.pool, &dir, &crashing)
        .await
        .expect_err("interrupted before the upgrade step");
    assert!(!rows(&interrupted.pool)
        .await
        .iter()
        .any(|(id, _)| id == "0003_upgrade"));
    // An upgrade (seeded first, then the rest) runs the step.
    let staged = fresh(b).await.unwrap();
    let to_seed = Options {
        up_to: Some("0002_seed".into()),
        ..opts()
    };
    migrate(&staged.pool, &dir, &to_seed).await.unwrap();
    migrate(&staged.pool, &dir, &opts()).await.unwrap();
    assert_eq!(score(&staged).await, 10, "{b:?}");
    let fast = fresh(b).await.unwrap();
    for (db, fast_fresh) in [(&interrupted, false), (&fast, true)] {
        let o = Options {
            fast_fresh,
            ..opts()
        };
        migrate(&db.pool, &dir, &o).await.unwrap();
        assert_eq!(score(db).await, 0, "{b:?} fast {fast_fresh}");
        downgrade(&db.pool, &dir, 1, &opts()).await.unwrap();
        assert_eq!(
            score(db).await,
            0,
            "{b:?} fast {fast_fresh}: a skipped step's down ran"
        );
        migrate(&db.pool, &dir, &opts()).await.unwrap();
        assert_eq!(
            score(db).await,
            10,
            "{b:?} fast {fast_fresh}: a reapply is an upgrade"
        );
    }
}

/// `adopt_column` over a column added by hand that the state lacks gets
/// its missing index, and the file's later ops keep their positions.
async fn a_hand_added_column_gets_its_missing_index(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = author_only();
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    let ty = if b == B::Lite { "TEXT" } else { "VARCHAR(40)" };
    raw_execute_pool(
        &format!("ALTER TABLE rv_author ADD COLUMN contact {ty}"),
        Vec::new(),
        &db.pool,
    )
    .await
    .unwrap();
    raw_execute_pool(
        "INSERT INTO rv_author (id, name, contact) VALUES (1, 'before', 'keep')",
        Vec::new(),
        &db.pool,
    )
    .await
    .unwrap();
    put(
        &dir,
        "0002_contact",
        &v2(
            "0002_contact",
            &["0001_author"],
            json!([
                {"op": "adopt_column", "v": 1, "table": "rv_author",
                    "column": {"column": "contact", "ty": "string", "max_length": 40, "nullable": true},
                    "indexes": [{"name": "rv_author_contact_idx", "columns": ["contact"]}]},
                {"op": "data_sql", "v": 1, "id": "mark_author",
                    "tables": {"write": ["rv_author.name"]},
                    "up": {"any": "UPDATE {{t:rv_author}} SET {{c:name}} = 'after' WHERE {{batch_range}}"},
                    "down": {"any": "UPDATE {{t:rv_author}} SET {{c:name}} = 'before' WHERE {{batch_range}}"},
                    "batch": {"table": "rv_author", "key": "id", "size": 1}}
            ]),
        ),
    );
    migrate(&db.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let row = Ledger::default_names()
        .rows(&db.pool)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let plan = row.units().unwrap();
    assert!(
        plan.iter().any(|u| u.op == 1 && u.batch.is_some()),
        "{b:?}: the batch unit names op 1"
    );
    let contents = |name: &'static str| {
        let pool = db.pool.clone();
        async move {
            let got: Vec<(String, String)> = sql::raw_query_pool(
                "SELECT name, contact FROM rv_author WHERE id = 1",
                Vec::new(),
                &pool,
            )
            .await
            .unwrap();
            assert_eq!(got, [(name.to_owned(), "keep".to_owned())], "{b:?}");
            assert!(
                shape(&pool, "rv_author")
                    .await
                    .indexes
                    .iter()
                    .any(|i| i.name == "rv_author_contact_idx"),
                "{b:?}: no index"
            );
        }
    };
    contents("after").await;
    downgrade(&db.pool, &dir, 1, &opts()).await.unwrap();
    contents("before").await;
}

// ---- Kubernetes readiness ----

/// Boot never runs engine v1 for a missing migrations dir on a v2
/// database, or when `[migrate] engine` says v2.
async fn a_missing_dir_never_boots_engine_v1(b: B) {
    use crate::migrate::{DeclaredEngine, MigrateError, ProjectEngine};
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let gone = tempfile::tempdir().unwrap().path().join("migrations");
    // A fresh database and no setting: engine v1, as before.
    assert_eq!(
        ProjectEngine::for_boot(pool, &gone, None).await.unwrap(),
        ProjectEngine::V1
    );
    let e = ProjectEngine::for_boot(pool, &gone, Some(DeclaredEngine::V2))
        .await
        .expect_err("declared v2");
    assert!(
        matches!(e, MigrateError::MigrationsDirMissing { .. }),
        "{e}"
    );
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let e = ProjectEngine::for_boot(pool, &gone, None)
        .await
        .expect_err("a v2 ledger");
    assert!(
        matches!(e, MigrateError::MigrationsDirMissing { .. }),
        "{e}"
    );
    assert!(e.to_string().contains("engine v2"), "{e}");
    assert_eq!(MigrateExit::of(&e).code(), 65);
    // An empty dir under a declared v2 boots v2, never v1.
    let empty = tempfile::tempdir().unwrap();
    assert!(matches!(
        ProjectEngine::for_boot(pool, empty.path(), Some(DeclaredEngine::V2))
            .await
            .unwrap(),
        ProjectEngine::V2 { .. }
    ));
}

/// `down` under a shutdown signal: the unit in flight ends, the row stays
/// `rolling_back` with a `stopped` event, the command exits 75; a rerun finishes.
async fn down_stops_on_a_shutdown_and_records_it(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = project();
    migrate(pool, &dir, &opts()).await.unwrap();
    let signalled = Arc::new(AtomicBool::new(true));
    let mut out = Vec::new();
    let e = cli::down(pool, &dir, &["2".to_owned()], &mut out, signalled)
        .await
        .expect_err("a stopped down fails");
    assert_eq!(MigrateExit::of(&e).code(), 75, "{e}");
    let half: Vec<String> = rows(pool)
        .await
        .into_iter()
        .filter(|r| r.1 == RowState::RollingBack)
        .map(|r| r.0)
        .collect();
    assert_eq!(half.len(), 1, "{b:?}: {half:?}");
    let kinds = Ledger::default_names()
        .event_kinds(pool, ("project", &half[0]))
        .await
        .unwrap();
    assert!(kinds.iter().any(|k| k == "stopped"), "{kinds:?}");
    let calm = Arc::new(AtomicBool::new(false));
    cli::down(pool, &dir, &["2".to_owned()], &mut out, calm)
        .await
        .unwrap();
    assert!(rows(pool).await.is_empty(), "{b:?}");
}

/// `dbmigrate apply`'s exit classes: a resumable stop with work pending is
/// 75 (`--max-duration` exited 0 before), a lock wait timeout 69, a
/// refusal or bad input 65.
async fn cli_exit_codes_tell_retry_from_fix(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let ids: Vec<i64> = (1..=30).collect();
    let (_root, dir) = ed_project(pool, &ids).await;
    put(
        &dir,
        "0002_mark",
        &vs("0002_mark", &["0001_user"], json!([batched_sql(10)])),
    );
    let calm = || Arc::new(AtomicBool::new(false));
    let apply = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let dir = dir.clone();
        async move { cli::apply(pool, &dir, &args, &mut Vec::new(), calm()).await }
    };
    let e = apply(&["--max-duration", "0"])
        .await
        .expect_err("work pending");
    assert_eq!(MigrateExit::of(&e), MigrateExit::Resumable, "{e}");
    assert_eq!(MigrateExit::of(&e).code(), 75);
    // Another run holds the lock past this one's wait.
    let (held_tx, held_rx) = oneshot::channel();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let holder = Pool::connect(&db.url).await.unwrap();
    let hold = tokio::spawn(async move {
        migrate::with_migrate_lock_held_v2(&holder, &LockScope::Session, || async {
            let _ = held_tx.send(());
            let _ = go_rx.await;
            Ok(())
        })
        .await
        .unwrap();
        holder.close().await;
    });
    held_rx.await.unwrap();
    let e = migrate::with_lock_timeout(Duration::from_millis(300), apply(&[]))
        .await
        .expect_err("lock busy");
    assert_eq!(MigrateExit::of(&e).code(), 69, "{e}");
    let _ = go_tx.send(());
    hold.await.unwrap();
    apply(&[]).await.unwrap();
    // A refusal or bad input: rerunning changes nothing.
    for args in [&["no_such_migration"][..], &["--no-such-flag"]] {
        let e = apply(args).await.expect_err("refused");
        assert_eq!(MigrateExit::of(&e).code(), 65, "{args:?}: {e}");
    }
}

/// A database default `statement_timeout` does not kill a schema unit:
/// each sets its own (none), in a transaction or autocommit (PG).
async fn a_ddl_unit_outlives_the_database_statement_timeout(b: B) {
    if b != B::Pg {
        return;
    }
    let Some(db) = fresh(b).await else { return };
    let name: Vec<(String,)> =
        sql::raw_query_pool("SELECT current_database()", Vec::new(), &db.pool)
            .await
            .unwrap();
    raw_execute_pool(
        &format!(
            "ALTER DATABASE \"{}\" SET statement_timeout = '1s'",
            name[0].0
        ),
        Vec::new(),
        &db.pool,
    )
    .await
    .unwrap();
    // New sessions get the default.
    let pool = &Pool::connect(&db.url).await.unwrap();
    let e = raw_execute_pool("SELECT pg_sleep(2)", Vec::new(), pool)
        .await
        .expect_err("the default applies");
    assert!(e.to_string().contains("statement timeout"), "{e}");
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let slow = |id: &str, extra: Value| {
        let mut op = json!({"op": "raw_sql", "v": 1, "id": id, "state": [],
            "up": {"any": "SELECT pg_sleep(2)"}, "down": {"any": "SELECT 1"}});
        if let Value::Object(m) = extra {
            for (k, v) in m {
                op[k] = v;
            }
        }
        json!([op])
    };
    put(
        &dir,
        "0001_tx",
        &v2("0001_tx", &[], slow("in_tx", json!({}))),
    );
    put(
        &dir,
        "0002_slow",
        &v2(
            "0002_slow",
            &["0001_tx"],
            slow(
                "auto",
                json!({"tx": "autocommit", "probe": {"idempotent": true}}),
            ),
        ),
    );
    let rep = migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(rep.applied, ["0001_tx", "0002_slow"]);
    pool.close().await;
}

/// Boot wait mode: never migrates, waits while the database is behind this
/// binary's head, returns once another pool applied it; a shutdown ends it.
async fn boot_wait_opens_once_another_pool_applies(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = project();
    let project = load::load_project(&dir).unwrap();
    let waiter = Pool::connect(&db.url).await.unwrap();
    let stop = AtomicBool::new(false);
    let o = opts();
    let behind = || behind_head(&waiter, &project, &o, "db");
    let wait = wait_for_head(&stop, Duration::from_millis(50), behind);
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut wait)
            .await
            .is_err(),
        "{b:?}: opened on a database behind its head"
    );
    assert!(
        rows(&db.pool).await.is_empty(),
        "{b:?}: the waiter migrated"
    );
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("opens after the apply")
        .unwrap();
    let stopped = AtomicBool::new(true);
    let never = || async { Ok::<_, RunError>(vec!["db".to_owned()]) };
    let e = wait_for_head(&stopped, Duration::from_millis(50), never)
        .await
        .expect_err("a shutdown ends the wait");
    assert_eq!(MigrateExit::of(&e).code(), 75);
    waiter.close().await;
}

/// Boot wait mode waits for each configured database too: a pod would
/// otherwise serve while an alias is still behind its head.
async fn boot_wait_waits_for_each_configured_database(b: B) {
    let Some(db) = fresh(b).await else { return };
    let other = fresh(b).await.unwrap();
    let alias = format!("mv2_wait_{b:?}").to_lowercase();
    databases::register(alias.clone(), other.pool.clone());
    let (root, dir) = project();
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    // The next release adds a file on the alias only.
    let mut far = v2(
        "0001_far",
        &[],
        json!([{"op": "create_table", "v": 1, "table": {"name": "wt_far", "scope": "database",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
    );
    far["app"] = json!("reports");
    far["target"] = json!("database");
    far["database"] = json!(alias);
    put(
        &root.path().join("reports").join("migrations"),
        "0001_far",
        &far,
    );
    let project = load::load_project(&dir).unwrap();
    assert_eq!(
        behind_head(&db.pool, &project, &opts(), "db")
            .await
            .unwrap(),
        [format!("database `{alias}`")],
        "{b:?}"
    );
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    assert!(
        behind_head(&db.pool, &project, &opts(), "db")
            .await
            .unwrap()
            .is_empty(),
        "{b:?}"
    );
}

/// A data step that fails is a failed run (exit 1), never a refusal (65):
/// a Job may retry it.
async fn a_failed_data_step_is_a_failure_not_a_refusal(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO rv_author (name) VALUES ('a'), ('b')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    put(
        &dir,
        "0002_clash",
        &v2(
            "0002_clash",
            &["0001_author"],
            json!([{"op": "data_sql", "v": 1, "id": "clash_v1",
                "tables": {"write": ["rv_author.id"]},
                "up": {"any": "UPDATE {{t:rv_author}} SET {{c:id}} = 1"},
                "down": {"noop": "test"}, "allow": [{"code": "MV2-E028", "reason": "test"}]}]),
        ),
    );
    let e: MigrateError = migrate(pool, &dir, &opts())
        .await
        .expect_err("a duplicate key")
        .into();
    assert_eq!(MigrateExit::of(&e).code(), 1, "{b:?}: {e}");
}

/// A view named like a table is no table to the catalog reader.
async fn a_view_is_not_read_as_a_table(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = author_only();
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "CREATE VIEW rv_author_view AS SELECT id, name FROM rv_author",
        Vec::new(),
        &db.pool,
    )
    .await
    .unwrap();
    assert!(
        catalog::read_table(&db.pool, "rv_author_view")
            .await
            .unwrap()
            .is_none(),
        "{b:?}"
    );
    assert!(catalog::read_table(&db.pool, "rv_author")
        .await
        .unwrap()
        .is_some());
}

/// A required column on a table the same file makes needs no fill: the file
/// loads, applies, squashes, installs from the checkpoint and rolls back.
async fn a_required_column_on_a_table_of_the_same_file(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = author_only();
    migrate(&db.pool, &dir, &opts()).await.unwrap();
    put(
        &dir,
        "0002_shelf",
        &v2(
            "0002_shelf",
            &["0001_author"],
            json!([
                {"op": "create_table", "v": 1, "table": {"name": "rq_draft", "scope": "tenant",
                    "fields": [{"column": "id", "ty": "i64", "primary_key": true,
                                "nullable": false}]}},
                {"op": "rename_table", "v": 1, "from": "rq_draft", "to": "rq_shelf"},
                {"op": "add_column", "v": 1, "table": "rq_shelf",
                    "column": {"column": "n", "ty": "i32", "nullable": false}}]),
        ),
    );
    let rep = migrate(&db.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(rep.applied, ["0002_shelf"], "{b:?}");
    assert_eq!(columns(&db.pool, "rq_shelf").await, ["id", "n"], "{b:?}");
    downgrade(&db.pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert!(columns(&db.pool, "rq_shelf").await.is_empty(), "{b:?}");
    squash::squash(&dir, &dir, "project", "0001_author", "0002_shelf")
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let new = fresh(b).await.unwrap();
    migrate(&new.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(columns(&new.pool, "rq_shelf").await, ["id", "n"], "{b:?}");
}

/// A NOT NULL generated column goes on a table with rows: the database
/// computes it, so nothing has to fill it. An archive asked for on its drop
/// is not made: a release that made one left files that say so.
async fn a_generated_column_on_a_table_with_rows(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let double =
        json!({"column": "twice", "ty": "i32", "nullable": false, "generated_as": "n * 2"});
    put(
        &dir,
        "0001_t",
        &v2(
            "0001_t",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "gc_t", "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                           {"column": "n", "ty": "i32", "nullable": false}]}}]),
        ),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool("INSERT INTO gc_t (id, n) VALUES (1, 4)", Vec::new(), pool)
        .await
        .unwrap();
    put(
        &dir,
        "0002_twice",
        &v2(
            "0002_twice",
            &["0001_t"],
            json!([{"op": "add_column", "v": 1, "table": "gc_t", "column": double,
                    "allow": [{"code": "MV2-W001", "reason": "test"}]}]),
        ),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let got: Vec<(i32,)> = raw_query_pool("SELECT twice FROM gc_t", Vec::new(), pool)
        .await
        .unwrap();
    assert_eq!(got, [(8,)], "{b:?}");
    put(
        &dir,
        "0003_gone",
        &v2(
            "0003_gone",
            &["0002_twice"],
            json!([{"op": "drop_column", "v": 1, "table": "gc_t", "column": "twice",
                    "was": double, "restore": "archive"}]),
        ),
    );
    migrate(pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    assert_eq!(columns(pool, "gc_t").await, ["id", "n"], "{b:?}");
    let archive = format::archive_name(("project", "0003_gone"), "gc_t", "twice");
    assert!(columns(pool, &archive).await.is_empty(), "{b:?}");
    downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let got: Vec<(i32,)> = raw_query_pool("SELECT twice FROM gc_t", Vec::new(), pool)
        .await
        .unwrap();
    assert_eq!(got, [(8,)], "{b:?}");
}

/// `testing::at` runs a step of a registry file and of an every-database
/// file, with the tables its chain has.
async fn the_testing_helper_runs_a_step_of_each_target(b: B) {
    for target in ["registry", "every_database"] {
        let Some(db) = fresh(b).await else { return };
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        let mut users = st_users();
        users["table"]["scope"] = json!(target);
        for (id, parents, op) in [
            ("0001_users", &[][..], users),
            (
                "0002_step",
                &["0001_users"],
                rust_op("greet_v1", json!("rust")),
            ),
        ] {
            let mut f = vs(id, parents, json!([op]));
            f["target"] = json!(target);
            put(&dir, id, &f);
        }
        let t = testing::at(&db.pool, &dir, "steps", "greet_v1")
            .await
            .unwrap_or_else(|e| panic!("{b:?} {target}: {e}"));
        raw_execute_pool(
            "INSERT INTO st_user (name) VALUES ('a')",
            Vec::new(),
            t.pool(),
        )
        .await
        .unwrap();
        t.assert_resume_equals_full()
            .await
            .unwrap_or_else(|e| panic!("{b:?} {target}: {e}"));
    }
}

/// Drift is looked for in the tables of every chain the database runs.
async fn drift_covers_every_chain_of_the_database(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = author_only();
    let mut every = v2(
        "0002_marks",
        &[],
        json!([{"op": "create_table", "v": 1, "table": {"name": "dr_marks", "scope": "every_database",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
    );
    every["target"] = json!("every_database");
    put(&dir, "0002_marks", &every);
    migrate(pool, &dir, &opts()).await.unwrap();
    let project = load::load_project(&dir).unwrap();
    let drift = || async {
        cli::drift_report(pool, &project, RunAs::Single)
            .await
            .unwrap()
            .expect("applied")
            .found
    };
    assert_eq!(drift().await, [] as [String; 0], "{b:?}");
    raw_execute_pool(
        "ALTER TABLE dr_marks ADD COLUMN stray INTEGER",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let found = drift().await;
    assert!(
        found.len() == 1 && found[0].contains("dr_marks") && found[0].contains("stray"),
        "{b:?}: {found:?}"
    );
}

/// MySQL lets a unique key and a foreign key share a name: the key's own
/// columns are not the foreign key's.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_unique_key_named_like_a_foreign_key_is_not_its_columns() {
    let Some(db) = fresh(B::My).await else { return };
    let run = |sql: &'static str| raw_execute_pool(sql, Vec::new(), &db.pool);
    run("CREATE TABLE sn_parent (id BIGINT PRIMARY KEY)")
        .await
        .unwrap();
    run(
        "CREATE TABLE sn_child (id BIGINT PRIMARY KEY, code BIGINT, parent_id BIGINT, \
         CONSTRAINT sn_same UNIQUE KEY (parent_id, code), \
         CONSTRAINT sn_same FOREIGN KEY (parent_id) REFERENCES sn_parent (id))",
    )
    .await
    .unwrap();
    let live = catalog::read_table(&db.pool, "sn_child")
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap();
    assert_eq!(live.fks.len(), 1);
    assert_eq!(live.fks[0].columns, ["parent_id"]);
}

/// Deletes row 1 of `ud_wide`, keeping it for undo.
#[crate::data_step(app = "steps", id = "drop_wide_v1")]
impl DropWideV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("ud_wide")?;
        let gone = t
            .query()
            .filter_eq("id", SqlValue::I64(1))
            .fetch(ctx)
            .await?;
        ctx.undo()?.delete("ud_wide", "id", &gone[0]).await?;
        t.query()
            .filter_eq("id", SqlValue::I64(1))
            .delete(ctx)
            .await?;
        Ok(batch.done())
    }
}

/// Undo puts a deleted row back as it was: the generated column is computed
/// again, the sealed cell keeps its bytes.
async fn undo_restores_generated_and_sealed_columns(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "ud_wide",
        "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "n", "ty": "i32", "nullable": false},
            {"column": "twice", "ty": "i32", "nullable": false, "generated_as": "n * 2"},
            {"column": "secret", "ty": "string", "nullable": true, "sealed": true}]}});
    put(&dir, "0001_ud", &vs("0001_ud", &[], json!([create])));
    migrate(pool, &dir, &opts()).await.unwrap();
    raw_execute_pool(
        "INSERT INTO ud_wide (id, n, secret) VALUES (1, 4, 'sealed-bytes')",
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let op = json!({"op": "data_rust", "v": 1, "id": "drop_wide_v1",
        "tables": {"write": ["ud_wide"]}, "undo": true, "down": {"noop": "undo restores it"}});
    put(
        &dir,
        "0002_drop",
        &vs("0002_drop", &["0001_ud"], json!([op])),
    );
    migrate(pool, &dir, &opts()).await.unwrap();
    assert_eq!(count(pool, "SELECT COUNT(*) FROM ud_wide").await, 0);
    downgrade(pool, &dir, 1, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
    let back = "SELECT COUNT(*) FROM ud_wide WHERE id = 1 AND n = 4 AND twice = 8 \
                AND secret = 'sealed-bytes'";
    assert_eq!(count(pool, back).await, 1);
}

/// Writes key 50 with `insert_ignore`.
#[crate::data_step(app = "steps", id = "explicit_ignore_v1")]
impl ExplicitIgnoreV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?.reset_sequence();
        t.insert_ignore(ctx, &[("id", SqlValue::I64(50))]).await?;
        Ok(batch.done())
    }
}

/// Writes key 60 with `upsert`.
#[crate::data_step(app = "steps", id = "explicit_upsert_v1")]
impl ExplicitUpsertV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?.reset_sequence();
        let row = [("id", 60_i64.into()), ("name", "sixty".into())];
        t.upsert(ctx, &["id"], &row).await?;
        Ok(batch.done())
    }
}

fn st_write(id: &str) -> Value {
    json!({"op": "data_rust", "v": 1, "id": id, "tables": {"write": ["st_user"]},
        "down": {"noop": "t"}, "allow": [{"code": "MV2-E028", "reason": "test"}]})
}

/// After an explicit key the app's next insert takes the one after it, also
/// when `insert_ignore` or `upsert` wrote it.
async fn every_insert_moves_the_sequence(b: B) {
    let Some(db) = fresh(b).await else { return };
    let pool = &db.pool;
    let (_root, dir) = st_project(pool, json!([st_write("explicit_ignore_v1")])).await;
    let upsert = vs(
        "0003_upsert",
        &["0002_step"],
        json!([st_write("explicit_upsert_v1")]),
    );
    for (file, key) in [("0002_step", 50), ("0003_upsert", 60)] {
        if file == "0003_upsert" {
            put(&dir, file, &upsert);
        }
        migrate(pool, &dir, &opts()).await.unwrap();
        raw_execute_pool(
            "INSERT INTO st_user (name) VALUES ('app')",
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
        let next = format!(
            "SELECT COUNT(*) FROM st_user WHERE name = 'app' AND id = {}",
            key + 1
        );
        assert_eq!(count(pool, &next).await, 1, "{b:?}: {file}");
    }
}

/// Tries a value past `max_length` through each writer; every one refuses it
/// before the statement, so the unit is still good.
#[crate::data_step(app = "steps", id = "too_long_v1")]
impl TooLongV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let t = ctx.table("st_user")?;
        let long = || SqlValue::from("x".repeat(21));
        let refused = [
            t.insert(ctx, &[("name", long())]).await.is_err(),
            t.insert_many(ctx, &[vec![("name", long())]]).await.is_err(),
            t.query().update(ctx, &[("name", long())]).await.is_err(),
        ];
        if refused != [true; 3] {
            return Err(StepError::Message(format!("written: {refused:?}")));
        }
        Ok(batch.done())
    }
}

/// The historical writers check a field's limits like the app's own.
async fn a_step_refuses_a_value_past_its_limit(b: B) {
    let Some(db) = fresh(b).await else { return };
    let (_root, dir) = st_project(&db.pool, json!([st_write("too_long_v1")])).await;
    migrate(&db.pool, &dir, &opts())
        .await
        .unwrap_or_else(|e| panic!("{b:?}: {e}"));
}

/// Copies one user per batch, and goes on after a failed read.
#[cfg(feature = "postgres")]
#[crate::data_step(app = "steps", id = "slow_read_v1")]
impl SlowReadV1 {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        if ctx.table("ed_user")?.query().fetch(ctx).await.is_err() {
            return Ok(batch.done());
        }
        MoveAddressV1::up(ctx, batch).await
    }
}

/// A read a lock holds past the timeout is retried, like a write, also when
/// the step swallows the error.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_read_blocked_by_a_lock_is_retried() {
    bounded(async {
        let Some(db) = fresh(B::Pg).await else { return };
        let pool = &db.pool;
        let (_root, dir) = ed_project(pool, &[1, 2, 3]).await;
        example_d(&dir, 1);
        fs::remove_file(dir.join("0004_contract.json")).unwrap();
        let path = dir.join("0003_backfill.json");
        let mut f: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        f["operations"][0]["id"] = json!("slow_read_v1");
        f["operations"][0]["batch"]["sleep_ms"] = json!(300);
        put(&dir, "0003_backfill", &f);
        let url = db.url.clone();
        let holder = tokio::spawn(async move {
            let hp = Pool::connect(&url).await.unwrap();
            for _ in 0..500 {
                if batch_events(&hp, "0003_backfill").await >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let mut hconn = hp.acquire().await.unwrap();
            let mut htx = hconn.begin().await.unwrap();
            sql::raw_execute_tx("LOCK TABLE ed_user", Vec::new(), &mut htx)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2500)).await;
            htx.rollback().await.unwrap();
            drop(hconn);
            hp.close().await;
        });
        let opts = opts();
        let run = migrate(pool, &dir, &opts);
        let rep = migrate::with_table_lock_timeout(lock_secs(1), run).await;
        holder.await.unwrap();
        rep.unwrap();
        assert_eq!(count(pool, "SELECT COUNT(*) FROM ed_address").await, 3);
    })
    .await;
}

/// The catalog finds a table in a schema whose name has capitals.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_schema_name_with_capitals_is_read_as_written() {
    bounded(async {
        let Some(db) = fresh(B::Pg).await else { return };
        let pool = &db.pool;
        for sql in [
            "CREATE SCHEMA \"MyApp\"",
            "CREATE TABLE \"MyApp\".cs_t (id bigint PRIMARY KEY)",
        ] {
            raw_execute_pool(sql, Vec::new(), pool).await.unwrap();
        }
        let at = TableRef {
            table: "cs_t".into(),
            schema: Some("MyApp".into()),
        };
        assert!(catalog::read_table(pool, at).await.unwrap().is_some());
        let taken = catalog::taken_in(pool, "MyApp", &["cs_t".to_owned()]).await;
        assert!(!taken.unwrap().is_empty());
    })
    .await;
}

/// A database that does not answer is a failed run, not a refusal.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_catalog_read_on_a_dead_database_is_a_failure() {
    let pool: Pool = sql::PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy("postgres://u:p@127.0.0.1:1/none")
        .unwrap()
        .into();
    let e = catalog::read_table(&pool, "any").await.expect_err("dead");
    let e = migrate::MigrateError::from(e);
    assert_eq!(MigrateExit::of(&e).code(), 1, "{e}");
    assert!(e.to_string().contains("catalog read"), "{e}");
}
