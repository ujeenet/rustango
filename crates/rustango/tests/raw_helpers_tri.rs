//! Raw SQL helpers: untyped rows, the new row's id, `atomic_retry` and
//! `now_plus_secs`.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustango::core::funcs::{now, now_plus_secs};
use rustango::core::{Column as _, SqlValue};
use rustango::sql::{
    atomic, atomic_retry, atomic_with, on_commit, raw_execute_pool, raw_execute_tx, raw_insert_id,
    raw_query_pool, raw_query_rows, AtomicOptions, Auto, DialectKind, ExecError, FetcherPool as _,
    Isolation, Pool, RetryError, RetryOptions, UpdaterPool as _,
};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "rawh_note")]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40, unique)]
    pub body: String,
    pub n: i32,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

fn kind(pool: &Pool) -> DialectKind {
    pool.dialect().kind()
}

fn insert_sql(pool: &Pool) -> String {
    let d = pool.dialect();
    format!(
        "INSERT INTO rawh_note (body, n) VALUES ({}, {})",
        d.placeholder(1),
        d.placeholder(2)
    )
}

async fn add(pool: &Pool, body: &str) -> Result<i64, ExecError> {
    raw_insert_id(
        &insert_sql(pool),
        vec![body.into(), 1_i32.into()],
        "id",
        pool,
    )
    .await
}

async fn bodies(pool: &Pool) -> Vec<String> {
    let notes = Note::objects().fetch(pool).await.unwrap();
    let mut all: Vec<String> = notes.into_iter().map(|n| n.body).collect();
    all.sort();
    all
}

/// Another pool on the same database, which waits 1 s at most for a lock.
async fn impatient(pool: &Pool) -> Pool {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::PgPoolOptions::new()
                .max_connections(2)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::MySqlPoolOptions::new()
                .max_connections(2)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => Pool::Sqlite(
            rustango::sql::SqlitePoolOptions::new()
                .max_connections(2)
                .connect_with(
                    (*p.connect_options())
                        .clone()
                        .busy_timeout(Duration::from_millis(50)),
                )
                .await
                .unwrap(),
        ),
        _ => unreachable!("unhandled variant"),
    }
}

// ---------------------------------------------------------------- rows

async fn rows_keep_their_database_types(pool: &Pool) {
    add(pool, "a").await.unwrap();
    let sql = "SELECT id, body, n, until, n * 1.5 AS x FROM rawh_note";
    let got = raw_query_rows(sql, vec![], pool).await.unwrap();
    assert_eq!(got.columns(), ["id", "body", "n", "until", "x"]);
    assert_eq!((got.len(), got.is_empty()), (1, false));
    let row = &got.rows()[0];
    assert_eq!(row.get("body"), Some(&SqlValue::String("a".into())));
    assert_eq!(row.get("until"), Some(&SqlValue::Null));
    assert_eq!(row.get("gone"), None);
    // SQLite stores one integer width and has no decimal.
    let (n, x) = match kind(pool) {
        DialectKind::Sqlite => (SqlValue::I64(1), SqlValue::F64(1.5)),
        _ => (SqlValue::I32(1), SqlValue::Decimal("1.5".parse().unwrap())),
    };
    assert_eq!((&row.values()[2], &row.values()[4]), (&n, &x));
    let json = row.to_json();
    assert_eq!((&json["body"], &json["n"]), (&"a".into(), &1.into()));
    assert!(json["until"].is_null());
    assert_eq!(got.into_iter().next().unwrap().into_values().len(), 5);
}

async fn a_date_and_time_column_reads_as_one(pool: &Pool) {
    let ty = match kind(pool) {
        DialectKind::Postgres => "TIMESTAMPTZ",
        _ => "DATETIME",
    };
    let table = "rawh_clock";
    let run = |sql: String| async move { raw_execute_pool(&sql, vec![], pool).await.unwrap() };
    run(format!("DROP TABLE IF EXISTS {table}")).await;
    run(format!("CREATE TABLE {table} (at {ty}, day DATE)")).await;
    run(format!(
        "INSERT INTO {table} VALUES ('2026-01-02 03:04:05', '2026-01-02')"
    ))
    .await;
    let got = raw_query_rows(&format!("SELECT at, day FROM {table}"), vec![], pool)
        .await
        .unwrap();
    run(format!("DROP TABLE {table}")).await;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
    let at = day.and_hms_opt(3, 4, 5).unwrap().and_utc();
    assert_eq!(
        got.rows()[0].values(),
        [SqlValue::DateTime(at), SqlValue::Date(day)]
    );
}

/// With a bind, so PostgreSQL needs the statement the query ran as.
async fn an_empty_result_still_names_its_columns(pool: &Pool) {
    let sql = format!(
        "SELECT id, body AS title FROM rawh_note WHERE n = {}",
        pool.dialect().placeholder(1)
    );
    let binds = || vec![SqlValue::I32(99)];
    let names = ["id", "title"];
    let got = raw_query_rows(&sql, binds(), pool).await.unwrap();
    assert!(got.is_empty());
    assert_eq!(got.columns(), names);

    let mut conn = pool.acquire().await.unwrap();
    let got = raw_query_rows(&sql, binds(), &mut conn).await.unwrap();
    assert_eq!(got.columns(), names);
    drop(conn);

    // In a block: on its transaction, also through the guard.
    let p = pool.clone();
    atomic(pool, |tx| {
        Box::pin(async move {
            raw_execute_pool("UPDATE rawh_note SET n = 2", vec![], &p).await?;
            let got = raw_query_rows(&sql, binds(), &p).await?;
            assert_eq!(got.columns(), names);
            let got = raw_query_rows(&sql, binds(), &mut *tx.lock().await?).await?;
            assert_eq!(got.columns(), names);
            Ok::<_, ExecError>(())
        })
    })
    .await
    .unwrap();
}

async fn raw_rows_join_the_open_block(pool: &Pool) {
    let p = pool.clone();
    let r: Result<(), ExecError> = atomic(pool, |_tx| {
        Box::pin(async move {
            add(&p, "inside").await?;
            let got = raw_query_rows("SELECT body FROM rawh_note", vec![], &p).await?;
            assert_eq!(got.len(), 1, "the block's own row");
            Err(ExecError::EmptyReturning)
        })
    })
    .await;
    assert!(r.is_err());
    assert!(bodies(pool).await.is_empty());
}

/// A cell without a Rust value is an error, never a silent NULL.
async fn a_cell_that_cannot_be_read_is_an_error(pool: &Pool) {
    if kind(pool) != DialectKind::Postgres {
        return;
    }
    let sql = "SELECT INTERVAL '1 day' AS gap";
    let e = raw_query_rows(sql, vec![], pool).await.unwrap_err();
    let text = e.to_string();
    assert!(text.contains("gap") && text.contains("INTERVAL"), "{text}");
    let sql = "SELECT CAST(INTERVAL '1 day' AS text) AS gap, CAST(NULL AS interval) AS none";
    let got = raw_query_rows(sql, vec![], pool).await.unwrap();
    assert_eq!(got.rows()[0].values()[1], SqlValue::Null);
}

// ---------------------------------------------------------------- insert id

async fn the_insert_returns_its_id(pool: &Pool) {
    let a = add(pool, "a").await.unwrap();
    let b = add(pool, "b").await.unwrap();
    assert!(b > a);
    let read: Vec<(i64,)> =
        raw_query_pool("SELECT id FROM rawh_note WHERE body = 'b'", vec![], pool)
            .await
            .unwrap();
    assert_eq!(read, [(b,)]);
    let dup = add(pool, "a").await.unwrap_err();
    assert!(dup.is_unique_violation(), "{dup}");
}

/// PostgreSQL's `SERIAL` is a 4-byte integer.
async fn a_narrow_id_column_works(pool: &Pool) {
    let id = match kind(pool) {
        DialectKind::Postgres => "SERIAL PRIMARY KEY",
        DialectKind::Mysql => "INT AUTO_INCREMENT PRIMARY KEY",
        _ => "INTEGER PRIMARY KEY",
    };
    let run = |sql: String| async move { raw_execute_pool(&sql, vec![], pool).await.unwrap() };
    run("DROP TABLE IF EXISTS rawh_narrow".into()).await;
    run(format!("CREATE TABLE rawh_narrow (id {id}, v INT)")).await;
    let got = raw_insert_id("INSERT INTO rawh_narrow (v) VALUES (7)", vec![], "id", pool).await;
    run("DROP TABLE rawh_narrow".into()).await;
    assert_eq!(got.unwrap(), 1);
}

async fn a_skipped_insert_has_no_id(pool: &Pool) {
    add(pool, "a").await.unwrap();
    let sql = match kind(pool) {
        DialectKind::Mysql => "INSERT IGNORE INTO rawh_note (body, n) VALUES ('a', 1)",
        _ => "INSERT INTO rawh_note (body, n) VALUES ('a', 1) ON CONFLICT DO NOTHING",
    };
    let e = raw_insert_id(sql, vec![], "id", pool).await.unwrap_err();
    assert!(e.is_not_found(), "{e}");
}

async fn an_insert_in_a_block_rolls_back_alone(pool: &Pool) {
    let p = pool.clone();
    atomic(pool, |_tx| {
        Box::pin(async move {
            add(&p, "a").await?;
            assert!(add(&p, "a").await.unwrap_err().is_unique_violation());
            add(&p, "b").await
        })
    })
    .await
    .unwrap();
    assert_eq!(bodies(pool).await, ["a", "b"]);
}

// ---------------------------------------------------------------- retry

/// Options under which [`lose`] loses, with a short pause.
fn quick(attempts: u32) -> RetryOptions {
    RetryOptions::new(attempts)
        .backoff(Duration::from_millis(5), Duration::from_millis(20))
        .atomic(
            AtomicOptions::new()
                .isolation(Isolation::RepeatableRead)
                .deferred(),
        )
}

/// Lose a real conflict over the row `hot` in the open block on `p`, to a
/// transaction on `other`. Returns the statement's own error.
async fn lose(p: &Pool, other: &Pool) -> ExecError {
    let touch = "UPDATE rawh_note SET n = n + 1 WHERE body = 'hot'";
    if kind(p) == DialectKind::Postgres {
        // The snapshot is older than the other commit: 40001.
        let see: Vec<(i64,)> = raw_query_pool("SELECT COUNT(*) FROM rawh_note", vec![], p)
            .await
            .unwrap();
        assert_eq!(see.len(), 1);
        raw_execute_pool(touch, vec![], other).await.unwrap();
        return raw_execute_pool(touch, vec![], p).await.unwrap_err();
    }
    if kind(p) == DialectKind::Mysql {
        raw_execute_pool("SET SESSION innodb_lock_wait_timeout = 1", vec![], p)
            .await
            .unwrap();
    }
    let mut holder = rustango::sql::write_transaction(other).await.unwrap();
    raw_execute_tx(touch, vec![], &mut holder).await.unwrap();
    let e = raw_execute_pool(touch, vec![], p).await.unwrap_err();
    holder.rollback().await.unwrap();
    e
}

async fn a_lost_block_runs_again_and_commits_once(pool: &Pool) {
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    let (runs, fired) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let out = atomic_retry(&p, quick(4), |_tx| {
        let (p, other, runs, fired) = (p.clone(), pool.clone(), runs.clone(), fired.clone());
        Box::pin(async move {
            let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
            on_commit(move || {
                fired.fetch_add(1, Ordering::SeqCst);
            });
            if run < 3 {
                let e = lose(&p, &other).await;
                assert!(e.is_transient(), "{e}");
                return Err(e);
            }
            add(&p, &format!("run {run}")).await?;
            Ok(run)
        })
    })
    .await
    .unwrap();
    assert_eq!((out, runs.load(Ordering::SeqCst)), (3, 3));
    assert_eq!(fired.load(Ordering::SeqCst), 1, "only the committed run");
    assert_eq!(bodies(pool).await, ["hot", "run 3"]);
}

/// PG and a MariaDB with `innodb_snapshot_isolation` refuse to change a row
/// newer than the snapshot, and undo the whole transaction.
async fn a_row_changed_since_the_snapshot_restarts_the_block(pool: &Pool) {
    let maria = "SHOW VARIABLES LIKE 'innodb_snapshot_isolation'";
    let refuses = match kind(pool) {
        DialectKind::Postgres => true,
        DialectKind::Mysql => {
            let v: Vec<(String, String)> = raw_query_pool(maria, vec![], pool).await.unwrap();
            !v.is_empty()
        }
        _ => false,
    };
    if !refuses {
        return;
    }
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    if kind(&p) == DialectKind::Mysql {
        let on = "SET SESSION innodb_snapshot_isolation = ON";
        raw_execute_pool(on, vec![], &p).await.unwrap();
    }
    let runs = Arc::new(AtomicU32::new(0));
    atomic_retry(&p, quick(3), |_tx| {
        let (p, other, runs) = (p.clone(), pool.clone(), runs.clone());
        Box::pin(async move {
            let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
            assert_eq!(count(&p, Note::objects()).await, 1);
            add(&p, "early").await?;
            let touch = "UPDATE rawh_note SET n = n + 1 WHERE body = 'hot'";
            if run == 1 {
                raw_execute_pool(touch, vec![], &other).await?;
            }
            let r = raw_execute_pool(touch, vec![], &p).await;
            if run == 1 {
                assert!(r.as_ref().unwrap_err().is_transient(), "{r:?}");
                let late = add(&p, "late").await;
                assert!(matches!(late, Err(ExecError::AtomicAborted)), "{late:?}");
            }
            r
        })
    })
    .await
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(bodies(pool).await, ["early", "hot"]);
}

async fn the_attempts_are_bounded(pool: &Pool) {
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    // 0 is one run, never none.
    for (asked, want) in [(2, 2), (0, 1)] {
        let runs = AtomicU32::new(0);
        let r: Result<(), _> = atomic_retry(&p, quick(asked), |_tx| {
            runs.fetch_add(1, Ordering::SeqCst);
            let (p, other) = (p.clone(), pool.clone());
            Box::pin(async move { Err(lose(&p, &other).await) })
        })
        .await;
        assert!(r.unwrap_err().is_transient());
        assert_eq!(runs.load(Ordering::SeqCst), want);
    }
}

async fn another_error_is_not_retried(pool: &Pool) {
    add(pool, "a").await.unwrap();
    let runs = AtomicU32::new(0);
    let r = atomic_retry(pool, quick(5), |_tx| {
        runs.fetch_add(1, Ordering::SeqCst);
        let p = pool.clone();
        Box::pin(async move { add(&p, "a").await })
    })
    .await;
    assert!(r.unwrap_err().is_unique_violation());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// Inside an open block, on this pool or another, the block runs once.
async fn an_open_block_is_never_retried_inside(pool: &Pool) {
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    let plain = || RetryOptions::new(5).backoff(Duration::from_millis(5), Duration::from_millis(5));
    let runs = Arc::new(AtomicU32::new(0));

    let (q, other, n) = (p.clone(), pool.clone(), runs.clone());
    let outer = AtomicOptions::new()
        .isolation(Isolation::RepeatableRead)
        .deferred();
    let r: Result<(), _> = rustango::sql::atomic_with(&p, outer, |_tx| {
        Box::pin(async move {
            atomic_retry(&q, plain(), |_sp| {
                n.fetch_add(1, Ordering::SeqCst);
                let (q, other) = (q.clone(), other.clone());
                Box::pin(async move { Err(lose(&q, &other).await) })
            })
            .await
        })
    })
    .await;
    let e = r.unwrap_err();
    assert!(e.is_transient(), "the caller still sees the conflict: {e}");
    assert_eq!(runs.swap(0, Ordering::SeqCst), 1, "same pool");

    // A deferred block that did nothing holds no lock.
    let (q, other, n) = (p.clone(), pool.clone(), runs.clone());
    let r: Result<(), _> =
        rustango::sql::atomic_with(pool, AtomicOptions::new().deferred(), |_tx| {
            Box::pin(async move {
                atomic_retry(&q, quick(5), |_sp| {
                    n.fetch_add(1, Ordering::SeqCst);
                    let (q, other) = (q.clone(), other.clone());
                    Box::pin(async move {
                        let third = impatient(&other).await;
                        Err(lose(&q, &third).await)
                    })
                })
                .await
            })
        })
        .await;
    assert!(r.unwrap_err().is_transient());
    assert_eq!(runs.load(Ordering::SeqCst), 1, "another pool");
}

/// The closure drops the conflict; PostgreSQL has aborted the block, and the
/// commit says only that.
async fn a_swallowed_conflict_is_retried(pool: &Pool) {
    if kind(pool) != DialectKind::Postgres {
        return;
    }
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    let runs = Arc::new(AtomicU32::new(0));
    atomic_retry(&p, quick(3), |_tx| {
        let (p, other, runs) = (p.clone(), pool.clone(), runs.clone());
        Box::pin(async move {
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = lose(&p, &other).await;
            }
            Ok::<_, ExecError>(())
        })
    })
    .await
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// An app's own error, with the database's inside one variant.
#[derive(Debug)]
enum ShopError {
    OutOfStock,
    Db(ExecError),
}

impl From<ExecError> for ShopError {
    fn from(e: ExecError) -> Self {
        Self::Db(e)
    }
}

impl RetryError for ShopError {
    fn exec_error(&self) -> Option<&ExecError> {
        match self {
            Self::Db(e) => Some(e),
            Self::OutOfStock => None,
        }
    }
}

/// `atomic` hands the closure's error back as it is, and rolls back.
async fn a_block_ends_with_the_apps_own_error(pool: &Pool) {
    let fired = Arc::new(AtomicU32::new(0));
    for deferred in [false, true] {
        let mut opts = AtomicOptions::new();
        if deferred {
            opts = opts.deferred();
        }
        let (p, n) = (pool.clone(), fired.clone());
        let r = atomic_with(pool, opts, |_tx| {
            Box::pin(async move {
                on_commit(move || {
                    n.fetch_add(1, Ordering::SeqCst);
                });
                add(&p, "a").await?;
                Err::<(), _>(ShopError::OutOfStock)
            })
        })
        .await;
        assert!(matches!(r, Err(ShopError::OutOfStock)), "{r:?}");
    }
    assert!(bodies(pool).await.is_empty(), "rolled back");
    assert_eq!(fired.load(Ordering::SeqCst), 0, "no commit, no callback");

    // A statement's error, and the block's own, arrive through `From`.
    let p = pool.clone();
    let r: Result<i64, ShopError> = atomic(pool, |_tx| {
        Box::pin(async move {
            add(&p, "a").await?;
            Ok(add(&p, "a").await?)
        })
    })
    .await;
    assert!(
        matches!(&r, Err(ShopError::Db(e)) if e.is_unique_violation()),
        "{r:?}"
    );
    let p = pool.clone();
    let r: Result<(), ShopError> = atomic(pool, |_tx| {
        Box::pin(async move {
            let opts = AtomicOptions::new().deferred();
            atomic_with(&p, opts, |_sp| Box::pin(async move { Ok(()) })).await
        })
    })
    .await;
    assert!(
        matches!(r, Err(ShopError::Db(ExecError::InAtomic { .. }))),
        "{r:?}"
    );
    assert!(bodies(pool).await.is_empty());
}

/// A nested block's app error undoes that block only.
async fn a_nested_app_error_keeps_the_outer_writes(pool: &Pool) {
    let (p, fired) = (pool.clone(), Arc::new(AtomicU32::new(0)));
    let n = fired.clone();
    rustango::atomic!(pool, |_tx| {
        add(&p, "outer").await?;
        let (q, m) = (p.clone(), n.clone());
        let inner = rustango::atomic!(&p, |_sp| {
            on_commit(move || {
                m.fetch_add(100, Ordering::SeqCst);
            });
            add(&q, "inner").await?;
            Err::<(), _>(ShopError::OutOfStock)
        })
        .await;
        assert!(matches!(inner, Err(ShopError::OutOfStock)), "{inner:?}");
        on_commit(move || {
            n.fetch_add(1, Ordering::SeqCst);
        });
        Ok::<_, ShopError>(())
    })
    .await
    .unwrap();
    assert_eq!(bodies(pool).await, ["outer"]);
    assert_eq!(fired.load(Ordering::SeqCst), 1, "the outer callback only");
}

/// A conflict inside an app error runs the block again; the app's own
/// refusal never does, not even in a block that lost a conflict before it.
async fn an_app_error_is_retried_for_its_conflict_only(pool: &Pool) {
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    let runs = Arc::new(AtomicU32::new(0));
    let retried = atomic_retry(&p, quick(3), |_tx| {
        let (p, other, runs) = (p.clone(), pool.clone(), runs.clone());
        Box::pin(async move {
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(ShopError::from(lose(&p, &other).await));
            }
            add(&p, "second").await?;
            Ok(())
        })
    });
    fn is_send<T: Send>(t: T) -> T {
        t
    }
    is_send(retried).await.unwrap();
    assert_eq!(runs.swap(0, Ordering::SeqCst), 2);
    assert_eq!(bodies(pool).await, ["hot", "second"]);

    let r = atomic_retry(&p, quick(3), |_tx| {
        let (p, other, runs) = (p.clone(), pool.clone(), runs.clone());
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            assert!(lose(&p, &other).await.is_transient());
            Err::<(), _>(ShopError::OutOfStock)
        })
    })
    .await;
    assert!(matches!(r, Err(ShopError::OutOfStock)), "{r:?}");
    assert_eq!(runs.swap(0, Ordering::SeqCst), 1);
}

/// Lose a conflict once, as `wrap` holds it: the block must run twice.
async fn heals<E>(p: &Pool, other: &Pool, wrap: fn(ExecError) -> E)
where
    E: RetryError + std::fmt::Debug + Send + 'static,
{
    let runs = Arc::new(AtomicU32::new(0));
    atomic_retry(p, quick(3), |_tx| {
        let (p, other, runs) = (p.clone(), other.clone(), runs.clone());
        Box::pin(async move {
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(wrap(lose(&p, &other).await));
            }
            Ok(())
        })
    })
    .await
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// The driver's own error out of `e`, as `?` on a raw sqlx call gives it.
fn driver(e: ExecError) -> rustango::sql::sqlx::Error {
    match e {
        ExecError::Driver(e) => e,
        e => panic!("not a driver error: {e}"),
    }
}

/// A conflict inside the framework's own errors is found, though their
/// `source()` hides it: as an `ExecError`, a bare driver error, or nested.
async fn a_framework_error_is_retried_for_its_conflict(pool: &Pool) {
    use rustango::migrate::MigrateError;
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    heals(&p, pool, MigrateError::Exec).await;
    heals(&p, pool, |e| MigrateError::Driver(driver(e))).await;
    #[cfg(feature = "tenancy")]
    {
        use rustango::tenancy::TenancyError;
        heals(&p, pool, TenancyError::Exec).await;
        heals(&p, pool, |e| TenancyError::Driver(driver(e))).await;
        heals(&p, pool, |e| TenancyError::Migrate(MigrateError::Exec(e))).await;
    }
    let runs = AtomicU32::new(0);
    let r: Result<(), _> = atomic_retry(&p, quick(3), |_tx| {
        runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Err(MigrateError::Validation("no".into())) })
    })
    .await;
    assert!(matches!(r, Err(MigrateError::Validation(_))), "{r:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// The block's own error is judged before the app's `From` can lose it.
async fn a_conflict_the_app_error_forgets_is_still_retried(pool: &Pool) {
    #[derive(Debug)]
    struct Forgetful;
    impl From<ExecError> for Forgetful {
        fn from(_: ExecError) -> Self {
            Self
        }
    }
    impl RetryError for Forgetful {
        fn exec_error(&self) -> Option<&ExecError> {
            None
        }
    }
    if kind(pool) != DialectKind::Postgres {
        return; // Only PostgreSQL aborts a block whose closure went on.
    }
    add(pool, "hot").await.unwrap();
    let p = impatient(pool).await;
    let runs = Arc::new(AtomicU32::new(0));
    atomic_retry(&p, quick(3), |_tx| {
        let (p, other, runs) = (p.clone(), pool.clone(), runs.clone());
        Box::pin(async move {
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = lose(&p, &other).await;
            }
            Ok::<_, Forgetful>(())
        })
    })
    .await
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// Two blocks lock two rows in opposite order: the server kills one, and its
/// second run finishes.
async fn a_deadlock_heals(pool: &Pool) {
    if kind(pool) == DialectKind::Sqlite {
        return; // One writer at a time: nothing to deadlock on.
    }
    add(pool, "x").await.unwrap();
    add(pool, "y").await.unwrap();
    let runs = Arc::new(AtomicU32::new(0));
    let both = Arc::new(tokio::sync::Barrier::new(2));
    let block = |first: &'static str, second: &'static str| {
        let (pool, runs, both) = (pool.clone(), runs.clone(), both.clone());
        async move {
            let mut met = false;
            atomic_retry(&pool, RetryOptions::new(5), |_tx| {
                let (p, both) = (pool.clone(), both.clone());
                let meet = !std::mem::replace(&mut met, true);
                runs.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let add =
                        |b: &str| format!("UPDATE rawh_note SET n = n + 1 WHERE body = '{b}'");
                    raw_execute_pool(&add(first), vec![], &p).await?;
                    if meet {
                        both.wait().await;
                    }
                    raw_execute_pool(&add(second), vec![], &p).await
                })
            })
            .await
        }
    };
    let (a, b) = tokio::join!(block("x", "y"), block("y", "x"));
    a.unwrap();
    b.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    let n: Vec<(i32,)> = raw_query_pool("SELECT n FROM rawh_note", vec![], pool)
        .await
        .unwrap();
    assert_eq!(n, [(3,), (3,)]);
}

// ---------------------------------------------------------------- clock

async fn count(pool: &Pool, q: rustango::query::QuerySet<Note>) -> usize {
    q.fetch(pool).await.unwrap().len()
}

async fn a_lease_ends_by_the_database_clock(pool: &Pool) {
    add(pool, "job").await.unwrap();
    let lease = |secs: SqlValue| async move {
        Note::objects()
            .update()
            .set_expr("until", now_plus_secs(secs))
            .execute(pool)
            .await
            .unwrap();
    };
    for (secs, ahead, within) in [
        (SqlValue::I64(60), true, 61_i64),
        (SqlValue::I64(-60), false, -59),
        (SqlValue::F64(90.5), true, 91),
    ] {
        lease(secs.clone()).await;
        let live = Note::objects().where_(Note::until.gt_expr(now()));
        assert_eq!(count(pool, live).await, usize::from(ahead), "{secs:?}");
        let near = Note::objects()
            .where_(Note::until.lt_expr(now_plus_secs(within)))
            .where_(Note::until.gt_expr(now_plus_secs(within - 30)));
        assert_eq!(count(pool, near).await, 1, "{secs:?}");
    }
    // The value reads back as a UTC time.
    let got = Note::objects().fetch(pool).await.unwrap();
    assert!(got[0].until.is_some());
    lease(SqlValue::Null).await;
    let got = Note::objects().fetch(pool).await.unwrap();
    assert_eq!(got[0].until, None);
}

async fn raw_sql_uses_the_same_expression(pool: &Pool) {
    add(pool, "job").await.unwrap();
    let d = pool.dialect();
    let sql = format!(
        "UPDATE rawh_note SET until = {} WHERE body = {}",
        d.utc_now_plus_secs_sql(&d.placeholder(1)),
        d.placeholder(2)
    );
    let binds = vec![SqlValue::I64(30), "job".into()];
    assert_eq!(raw_execute_pool(&sql, binds, pool).await.unwrap(), 1);
    let live = Note::objects()
        .where_(Note::until.gt_expr(now_plus_secs(20_i64)))
        .where_(Note::until.lt_expr(now_plus_secs(31_i64)));
    assert_eq!(count(pool, live).await, 1);
}

tri_dialect_test! {
    model: Note,
    sqlite: file,
    scenarios: [
        rows_keep_their_database_types,
        a_date_and_time_column_reads_as_one,
        an_empty_result_still_names_its_columns,
        raw_rows_join_the_open_block,
        a_cell_that_cannot_be_read_is_an_error,
        the_insert_returns_its_id,
        a_narrow_id_column_works,
        a_skipped_insert_has_no_id,
        an_insert_in_a_block_rolls_back_alone,
        a_lost_block_runs_again_and_commits_once,
        a_row_changed_since_the_snapshot_restarts_the_block,
        the_attempts_are_bounded,
        another_error_is_not_retried,
        an_open_block_is_never_retried_inside,
        a_swallowed_conflict_is_retried,
        a_deadlock_heals,
        a_block_ends_with_the_apps_own_error,
        a_nested_app_error_keeps_the_outer_writes,
        an_app_error_is_retried_for_its_conflict_only,
        a_framework_error_is_retried_for_its_conflict,
        a_conflict_the_app_error_forgets_is_still_retried,
        a_lease_ends_by_the_database_clock,
        raw_sql_uses_the_same_expression,
    ],
}
