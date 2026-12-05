//! Live MySQL integration tests for the v0.23.0 bi-dialect surface.
//!
//! Activated when `MYSQL_TEST_URL` is set (e.g.
//! `mysql://rustango:rustango@127.0.0.1:3406/rustango_test`); otherwise
//! every test short-circuits to a single `eprintln!` and passes
//! trivially. Same style as the existing `s3_live_*.rs` tests.
//!
//! Setup the test container:
//!
//!   docker run -d --name rustango-mysql \
//!     -e MYSQL_ROOT_PASSWORD=rustango \
//!     -e MYSQL_DATABASE=rustango_test \
//!     -e MYSQL_USER=rustango \
//!     -e MYSQL_PASSWORD=rustango \
//!     -p 3406:3306 mysql:8.0
//!
//!   export MYSQL_TEST_URL=mysql://rustango:rustango@127.0.0.1:3406/rustango_test
//!   cargo test -p rustango --features mysql --test mysql_live -- --nocapture
//!
//! Tests target a fresh schema each run — they `DROP TABLE IF EXISTS`
//! at the top of every test so re-running is idempotent.

#![cfg(feature = "mysql")]

use rustango::sql::{Auto, CounterPool, FetcherPool, Pool, TxConn};
use rustango::Model;
use tokio::sync::Mutex;

/// Suite-wide lock. Every test in this file resets the shared schema
/// via `fresh_schema`; without serialization two tests racing on
/// `apply_all_pool` (which is not `IF NOT EXISTS` for framework models
/// like `rustango_content_types`) trip MySQL error 1050.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

#[derive(Model, Debug)]
#[rustango(table = "live_users")]
#[allow(dead_code)]
pub struct LiveUser {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 255)]
    name: String,
    is_active: bool,
}

#[derive(Model, Debug)]
#[rustango(table = "live_audited", audit(track = "name"))]
#[allow(dead_code)]
pub struct LiveAudited {
    #[rustango(primary_key)]
    id: i64,
    #[rustango(max_length = 255)]
    name: String,
}

/// `unique_together`, which the bootstrap walk did not create.
#[derive(Model, Debug)]
#[rustango(table = "live_pairs", unique_together = "a, b")]
#[allow(dead_code)]
pub struct LivePair {
    #[rustango(primary_key)]
    id: Auto<i64>,
    a: i64,
    b: i64,
}

async fn pool_or_skip() -> Option<Pool> {
    let url = std::env::var("MYSQL_TEST_URL").ok()?;
    Some(
        Pool::connect(&url)
            .await
            .expect("connect to MYSQL_TEST_URL failed — is the container up?"),
    )
}

async fn fresh_schema(pool: &Pool) {
    use rustango::sql::raw_execute_pool;
    // FK checks off during cleanup so prior CI steps that left framework
    // tables with cross-references can't make a drop silently no-op and
    // trip `Table … already exists` on the subsequent `apply_all_pool`.
    let _ = raw_execute_pool(pool, "SET FOREIGN_KEY_CHECKS = 0", vec![]).await;
    // Drop every registered framework + test model in one pass — this
    // covers `rustango_content_types` and any other inventory-registered
    // table that the hand-rolled drop list used to miss.
    rustango::migrate::drop_all_pool(pool)
        .await
        .expect("drop_all_pool");
    // Runtime side-tables (not registered models, so `drop_all_pool`
    // doesn't touch them): the audit log + the migration ledger. The
    // ledger drop matters across test files — without it, a prior
    // binary's bootstrap entries leak into `applied_set_pool` and trip
    // `migrate_pool_ledger_round_trips`'s "empty ledger" assertion.
    for tbl in ["rustango_audit_log", "__rustango_migrations__"] {
        let sql = format!("DROP TABLE IF EXISTS `{tbl}`");
        let _ = raw_execute_pool(pool, &sql, vec![]).await;
    }
    let _ = raw_execute_pool(pool, "SET FOREIGN_KEY_CHECKS = 1", vec![]).await;
    rustango::migrate::apply_all_pool(pool)
        .await
        .expect("apply_all_pool");
    rustango::orm::audit::ensure_table_pool(pool)
        .await
        .expect("ensure_table_pool");
}

#[tokio::test]
async fn auto_pk_insert_pool_round_trips() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    let mut u = LiveUser {
        id: Auto::Unset,
        name: "alice".into(),
        is_active: true,
    };
    u.insert(&pool).await.expect("insert_pool");
    // After insert, Auto<i64> PK should be populated from
    // LAST_INSERT_ID() — first row → 1.
    assert_eq!(u.id.get().copied(), Some(1));

    let n = LiveUser::objects().count(&pool).await.expect("count");
    assert_eq!(n, 1);
}

#[tokio::test]
async fn fetch_round_trips_decoded_row() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    let mut u = LiveUser {
        id: Auto::Unset,
        name: "bob".into(),
        is_active: false,
    };
    u.insert(&pool).await.expect("insert_pool");

    let users: Vec<LiveUser> = LiveUser::objects().fetch(&pool).await.expect("fetch");
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].name, "bob");
    assert!(!users[0].is_active);
    assert_eq!(users[0].id.get().copied(), Some(1));
}

#[tokio::test]
async fn save_pool_updates_existing_row() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    let mut u = LiveUser {
        id: Auto::Unset,
        name: "carol".into(),
        is_active: true,
    };
    u.insert(&pool).await.expect("insert");
    u.name = "Carol".into();
    u.save(&pool).await.expect("save_pool");

    let users: Vec<LiveUser> = LiveUser::objects().fetch(&pool).await.expect("fetch");
    assert_eq!(users[0].name, "Carol");
}

#[tokio::test]
async fn delete_pool_removes_row() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    let mut u = LiveUser {
        id: Auto::Unset,
        name: "doomed".into(),
        is_active: true,
    };
    u.insert(&pool).await.expect("insert");
    let affected = u.delete(&pool).await.expect("delete_pool");
    assert_eq!(affected, 1);
    let n = LiveUser::objects().count(&pool).await.expect("count");
    assert_eq!(n, 0);
}

#[tokio::test]
async fn audited_save_pool_emits_diff_audit_row() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    // Insert (creates entry) — note: insert_pool on audited path
    // emits a Create audit row too.
    let mut a = LiveAudited {
        id: 100,
        name: "before".into(),
    };
    a.insert(&pool).await.expect("insert audited");

    // UPDATE the tracked column. Diff audit row should land in
    // rustango_audit_log with operation='update' and changes
    // containing { "name": { "before": "before", "after": "after" } }.
    a.name = "after".into();
    a.save(&pool).await.expect("save_pool audited");

    // Read the audit table directly — confirm exactly one
    // Update entry whose JSON changes captures the field delta.
    use sqlx::Row as _;
    let my = pool.as_mysql().expect("pool is mysql");
    let row = sqlx::query(
        r#"SELECT operation, changes FROM `rustango_audit_log`
           WHERE entity_table = 'live_audited' AND operation = 'update'
           ORDER BY id DESC LIMIT 1"#,
    )
    .fetch_one(my)
    .await
    .expect("audit row");
    let op: String = row.try_get("operation").expect("operation col");
    assert_eq!(op, "update");
    let changes: serde_json::Value = row
        .try_get::<sqlx::types::Json<serde_json::Value>, _>("changes")
        .expect("changes col")
        .0;
    let name_diff = &changes["name"];
    assert_eq!(name_diff["before"], serde_json::json!("before"));
    assert_eq!(name_diff["after"], serde_json::json!("after"));
}

#[tokio::test]
async fn transaction_pool_commit_persists() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    let mut tx = rustango::sql::transaction_pool(&pool)
        .await
        .expect("begin tx");
    match tx.conn() {
        TxConn::Mysql(t) => {
            sqlx::query("INSERT INTO `live_users` (`name`, `is_active`) VALUES (?, ?)")
                .bind("inside-tx")
                .bind(true)
                .execute(&mut **t)
                .await
                .expect("insert in tx");
        }
        #[allow(unreachable_patterns)]
        _ => unreachable!("test runs with mysql feature"),
    }
    // Commit via the wrapper.
    tx.commit().await.expect("commit");

    let n = LiveUser::objects().count(&pool).await.expect("count");
    assert_eq!(n, 1);
}

#[tokio::test]
async fn migrate_pool_ledger_round_trips() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;

    // ensure_ledger_pool is idempotent + creates the
    // __rustango_migrations__ table with the right column types
    // (DATETIME(6) NOT NULL DEFAULT (UTC_TIMESTAMP(6)) on MySQL).
    rustango::migrate::ensure_ledger_pool(&pool)
        .await
        .expect("ensure_ledger_pool");
    let applied = rustango::migrate::applied_set_pool(&pool)
        .await
        .expect("applied_set_pool");
    assert!(applied.is_empty());
}

/// #1742: the stock `mysql:8` database defaults to `utf8mb4_0900_ai_ci`
/// (MariaDB to another `_ci` one), so `check --deploy` must name it.
#[tokio::test]
async fn check_deploy_warns_on_a_case_insensitive_database() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let mut out: Vec<u8> = Vec::new();
    let _ = rustango::manage::migrate::run_with_writer(
        &pool,
        std::path::Path::new("/nonexistent"),
        ["check".to_owned(), "--deploy".to_owned()],
        &mut out,
    )
    .await;
    let out = String::from_utf8(out).unwrap();
    let db: Vec<(String,)> =
        rustango::sql::raw_query_pool("SELECT CAST(@@collation_database AS CHAR)", vec![], &pool)
            .await
            .unwrap();
    assert!(db[0].0.ends_with("_ci"), "the stock image is case-blind");
    assert!(
        out.contains(&format!(
            "[warning] database default collation `{}`",
            db[0].0
        )),
        "{out}"
    );
}

/// The CI image loads the time zone tables, so the probe runs and is quiet.
/// A server started with `MYSQL_INITDB_SKIP_TZINFO=1` gets the warning.
#[tokio::test]
async fn check_deploy_probes_named_time_zones() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let mut out: Vec<u8> = Vec::new();
    let _ = rustango::manage::migrate::run_with_writer(
        &pool,
        std::path::Path::new("/nonexistent"),
        ["check".to_owned(), "--deploy".to_owned()],
        &mut out,
    )
    .await;
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains("time zone"), "{out}");
}

/// The bootstrap walk creates `unique_together` indexes too.
#[tokio::test]
async fn apply_all_pool_creates_unique_together() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    fresh_schema(&pool).await;
    let pair = || LivePair {
        id: Auto::Unset,
        a: 1,
        b: 2,
    };
    pair().insert(&pool).await.expect("first row");
    assert!(
        pair().insert(&pool).await.is_err(),
        "apply_all_pool left `unique_together` out"
    );
}

/// sqlx 0.9 sends no `COLLATE` with `SET NAMES`; the pool keeps 0.8's
/// `utf8mb4_unicode_ci` connection collation, and a URL's `collation=` wins.
#[tokio::test]
async fn the_pool_sets_the_connection_collation() {
    let Some(url) = std::env::var("MYSQL_TEST_URL").ok() else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let collation = |pool: Pool| async move {
        let rows: Vec<(String,)> = rustango::sql::raw_query_pool(
            "SELECT CAST(@@collation_connection AS CHAR)",
            vec![],
            &pool,
        )
        .await
        .unwrap();
        rows[0].0.clone()
    };
    let pool = Pool::connect(&url).await.unwrap();
    assert_eq!(collation(pool).await, "utf8mb4_unicode_ci");
    let sep = if url.contains('?') { '&' } else { '?' };
    let pool = Pool::connect(&format!("{url}{sep}collation=utf8mb4_bin"))
        .await
        .unwrap();
    assert_eq!(collation(pool).await, "utf8mb4_bin");
}

/// Text in `utf8mb4_bin` (jobs `unique_key`) and `as_cs` columns decodes as
/// `String`, through the ORM and through raw sqlx; a `VARBINARY` as bytes.
#[tokio::test]
async fn binary_and_case_sensitive_text_decode_as_strings() {
    let Some(pool) = pool_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let _g = live_lock().lock().await;
    use rustango::sql::raw_execute_pool;
    raw_execute_pool(&pool, "DROP TABLE IF EXISTS live_collations", vec![])
        .await
        .unwrap();
    raw_execute_pool(
        &pool,
        "CREATE TABLE live_collations (\
         b VARCHAR(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin, \
         cs VARCHAR(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_as_cs, \
         raw VARBINARY(20))",
        vec![],
    )
    .await
    .unwrap();
    raw_execute_pool(
        &pool,
        "INSERT INTO live_collations VALUES ('Ab-é', 'Cd-ü', X'00ff')",
        vec![],
    )
    .await
    .unwrap();
    let rows: Vec<(String, String, Vec<u8>)> =
        rustango::sql::raw_query_pool("SELECT b, cs, raw FROM live_collations", vec![], &pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [("Ab-é".to_owned(), "Cd-ü".to_owned(), vec![0x00, 0xff])]
    );
    use rustango::sql::sqlx::Row as _;
    let row = rustango::sql::sqlx::query("SELECT b, cs, raw FROM live_collations")
        .fetch_one(pool.as_mysql().unwrap())
        .await
        .unwrap();
    assert_eq!(row.try_get::<String, _>("b").unwrap(), "Ab-é");
    assert_eq!(row.try_get::<String, _>("cs").unwrap(), "Cd-ü");
    assert_eq!(row.try_get::<Vec<u8>, _>("raw").unwrap(), [0x00, 0xff]);
    raw_execute_pool(&pool, "DROP TABLE live_collations", vec![])
        .await
        .unwrap();
}
