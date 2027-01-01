//! rustango's own pool on every backend: a cancelled query or a dropped
//! transaction never hands its connection to the next caller; limits,
//! lifetime and shutdown hold.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

#[cfg(feature = "sqlite")]
use rustango::sql::SqlitePoolOptions;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task;

use rustango::sql::{sqlx, DbPool, DbPoolOptions, Pool};
use rustango::tri_dialect_test;

async fn no_setup(_pool: &Pool) {}

/// Fresh options on `_like`'s backend.
fn options<DB: sqlx::Database>(_like: &DbPool<DB>) -> DbPoolOptions<DB> {
    DbPoolOptions::new()
}

/// A read that keeps the server busy for seconds.
#[cfg(feature = "sqlite")]
const SQLITE_SLOW: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c LIMIT 1 OFFSET 40000000";

/// `$body` once per backend, `$p` the typed pool and `$slow` a slow query.
macro_rules! typed {
    ($pool:expr, |$p:ident, $slow:ident| $body:block) => {
        match $pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres($p) => {
                let $slow = "SELECT pg_sleep(4)";
                $body
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql($p) => {
                let $slow = "SELECT SLEEP(4)";
                $body
            }
            #[cfg(feature = "sqlite")]
            Pool::Sqlite($p) => {
                let $slow = SQLITE_SLOW;
                $body
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("a pool is one of the three backends"),
        }
    };
}

/// A one-connection pool on `$p`'s database.
macro_rules! one_conn {
    ($p:expr) => {
        options($p)
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with((*$p.connect_options()).clone())
            .await
            .expect("connect")
    };
}

const MARK: &str = "CREATE TEMPORARY TABLE pool_mark (x INT)";
/// Errors on any connection but the one [`MARK`] ran on.
const SAME_CONN: &str = "SELECT x FROM pool_mark";

/// A discarded connection counts in `size` until its close finishes.
async fn settles<DB: sqlx::Database>(p: &DbPool<DB>, want: u32) {
    let t = Instant::now();
    while p.size() != want && t.elapsed() < Duration::from_secs(8) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(p.size(), want, "open connections");
}

/// A query dropped mid-flight: its connection is discarded, and the next
/// query neither waits behind it nor runs on it.
async fn a_cancelled_query_discards_its_connection(pool: &Pool) {
    typed!(pool, |p, slow| {
        let small = one_conn!(p);
        sqlx::query(MARK).execute(&small).await.unwrap();
        let cut = tokio::time::timeout(
            Duration::from_millis(300),
            sqlx::query(slow).execute(&small),
        )
        .await;
        assert!(cut.is_err(), "the slow query finished early");
        let t = Instant::now();
        sqlx::query("SELECT 1").execute(&small).await.unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "the next query waited behind the cancelled one: {:?}",
            t.elapsed()
        );
        assert!(
            sqlx::query(SAME_CONN).fetch_all(&small).await.is_err(),
            "the next query ran on the cancelled connection"
        );
        settles(&small, 1).await;
        small.close().await;
    });
}

/// The same through a held connection: `&mut DbConn` is tracked too.
async fn a_cancelled_query_on_a_held_connection_discards_it(pool: &Pool) {
    typed!(pool, |p, slow| {
        let small = one_conn!(p);
        let mut conn = small.acquire().await.unwrap();
        sqlx::query(MARK).execute(&mut conn).await.unwrap();
        let cut = tokio::time::timeout(
            Duration::from_millis(300),
            sqlx::query(slow).execute(&mut conn),
        )
        .await;
        assert!(cut.is_err(), "the slow query finished early");
        drop(conn);
        assert!(
            sqlx::query(SAME_CONN).fetch_all(&small).await.is_err(),
            "the next query ran on the cancelled connection"
        );
        settles(&small, 1).await;
        small.close().await;
    });
}

/// Raw driver use first does not hide a later cancel: still discarded.
async fn a_cancel_after_raw_use_discards_the_connection(pool: &Pool) {
    typed!(pool, |p, slow| {
        let small = one_conn!(p);
        let mut conn = small.acquire().await.unwrap();
        sqlx::query(MARK).execute(&mut *conn).await.unwrap();
        let cut = tokio::time::timeout(
            Duration::from_millis(300),
            sqlx::query(slow).execute(&mut conn),
        )
        .await;
        assert!(cut.is_err(), "the slow query finished early");
        drop(conn);
        assert!(
            sqlx::query(SAME_CONN).fetch_all(&small).await.is_err(),
            "the cancelled connection was pinged and reused"
        );
        small.close().await;
    });
}

/// A stream dropped between rows, or stopped by a decode error, is
/// drained and kept, not discarded.
async fn a_stream_dropped_between_rows_keeps_its_connection(pool: &Pool) {
    use futures_util::TryStreamExt as _;
    typed!(pool, |p, _slow| {
        let small = one_conn!(p);
        sqlx::query(MARK).execute(&small).await.unwrap();
        sqlx::query("INSERT INTO pool_mark (x) VALUES (1), (2), (3)")
            .execute(&small)
            .await
            .unwrap();
        let first = sqlx::query(SAME_CONN)
            .fetch(&small)
            .try_next()
            .await
            .unwrap();
        assert!(first.is_some());
        let rows = sqlx::query(SAME_CONN).fetch_all(&small).await;
        assert_eq!(rows.expect("the connection was kept").len(), 3);
        let bad = sqlx::query_as::<_, (String,)>(SAME_CONN)
            .fetch_all(&small)
            .await;
        assert!(bad.is_err(), "an INT column decoded as text");
        let rows = sqlx::query(SAME_CONN).fetch_all(&small).await;
        assert_eq!(rows.expect("kept after a decode error").len(), 3);
        assert_eq!(small.size(), 1);
        small.close().await;
    });
}

/// The ORM reads rows without sqlx's pool stream: the same two rules hold
/// there, on a pool and on a held connection. A decode error keeps the
/// connection; a read cut off part way discards it.
async fn an_orm_read_tracks_its_connection(pool: &Pool) {
    use rustango::sql::{raw_query_on, raw_query_pool};
    type Ints = Vec<(i32,)>;
    typed!(pool, |p, slow| {
        for held in [false, true] {
            let small = one_conn!(p);
            let orm = Pool::from(small.clone());
            sqlx::query(MARK).execute(&small).await.unwrap();
            sqlx::query("INSERT INTO pool_mark (x) VALUES (1), (2), (3)")
                .execute(&small)
                .await
                .unwrap();
            let bad = if held {
                let mut conn = orm.acquire().await.unwrap();
                raw_query_on::<(String,)>(SAME_CONN, vec![], &mut conn).await
            } else {
                raw_query_pool(SAME_CONN, vec![], &orm).await
            };
            assert!(bad.is_err(), "an INT column decoded as text");
            let rows: Ints = raw_query_pool(SAME_CONN, vec![], &orm)
                .await
                .expect("kept after a decode error");
            assert_eq!(rows, [(1,), (2,), (3,)]);

            let cut = tokio::time::timeout(Duration::from_millis(300), async {
                if held {
                    let mut conn = orm.acquire().await.unwrap();
                    raw_query_on::<(i32,)>(slow, vec![], &mut conn).await
                } else {
                    raw_query_pool::<(i32,)>(slow, vec![], &orm).await
                }
            })
            .await;
            assert!(cut.is_err(), "the slow query finished early");
            let again: Result<Ints, _> = raw_query_pool(SAME_CONN, vec![], &orm).await;
            assert!(
                again.is_err(),
                "the next read ran on the cancelled connection"
            );
            settles(&small, 1).await;
            small.close().await;
        }
    });
}

/// `min_connections` above `max_connections` is capped, not waited for.
async fn min_above_max_is_capped(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = options(p)
            .max_connections(2)
            .min_connections(5)
            .acquire_timeout(Duration::from_secs(2))
            .connect_with((*p.connect_options()).clone())
            .await
            .expect("connect with min above max");
        assert_eq!(small.options().get_min_connections(), 2);
        assert!(small.size() <= 2, "{}", small.size());
        small.close().await;
    });
}

/// The `min_connections` top-up never opens past the max while a checkout's
/// own connect is still in flight.
async fn a_slow_connect_keeps_the_top_up_under_the_max(pool: &Pool) {
    typed!(pool, |p, _slow| {
        // Only this task's first connect is slow: the checkout's, never
        // the top-up's, which runs on a task of its own.
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let me = task::try_id();
        let small = options(p)
            .max_connections(2)
            .min_connections(2)
            .after_connect(move |_conn| {
                let slow =
                    task::try_id() == me && first.swap(false, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move {
                    if slow {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Ok(())
                })
            })
            .connect_with((*p.connect_options()).clone())
            .await
            .expect("connect");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(small.size() <= 2, "{}", small.size());
        small.close().await;
    });
}

/// `close` returns while connections come back on other threads.
async fn close_returns_while_connections_come_back(pool: &Pool) {
    typed!(pool, |p, _slow| {
        for _ in 0..30 {
            let small = options(p)
                .max_connections(6)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap();
            let mut held = Vec::new();
            for _ in 0..6 {
                held.push(small.acquire().await.unwrap());
            }
            let go = Arc::new(std::sync::Barrier::new(held.len() + 1));
            let threads: Vec<_> = held
                .into_iter()
                .map(|c| {
                    let go = go.clone();
                    std::thread::spawn(move || {
                        go.wait();
                        drop(c);
                    })
                })
                .collect();
            go.wait();
            tokio::time::timeout(Duration::from_secs(10), small.close())
                .await
                .expect("close hung on a connection released as it ran");
            for t in threads {
                t.join().unwrap();
            }
            assert_eq!((small.size(), small.num_idle()), (0, 0));
        }
    });
}

/// A finished query hands its connection back as it is: no new one.
async fn a_finished_query_keeps_its_connection(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = one_conn!(p);
        sqlx::query(MARK).execute(&small).await.unwrap();
        for _ in 0..3 {
            sqlx::query(SAME_CONN).fetch_all(&small).await.unwrap();
        }
        // A database error leaves the connection usable, so it stays too.
        assert!(sqlx::query("SELECT * FROM no_such_table_here")
            .fetch_all(&small)
            .await
            .is_err());
        sqlx::query(SAME_CONN).fetch_all(&small).await.unwrap();
        assert_eq!((small.size(), small.num_idle()), (1, 1));
        small.close().await;
    });
}

/// A transaction dropped before commit is rolled back, and the next query
/// does not run inside it.
async fn a_dropped_transaction_rolls_back(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = one_conn!(p);
        sqlx::query("CREATE TABLE IF NOT EXISTS db_pool_tx (id INT)")
            .execute(&small)
            .await
            .unwrap();
        sqlx::query("DELETE FROM db_pool_tx")
            .execute(&small)
            .await
            .unwrap();
        let mut tx = small.begin().await.unwrap();
        sqlx::query("INSERT INTO db_pool_tx (id) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        drop(tx);
        let rows = sqlx::query("SELECT id FROM db_pool_tx")
            .fetch_all(&small)
            .await
            .unwrap();
        assert!(rows.is_empty(), "the dropped transaction's row is visible");
        // Committed work stays, on the same connection.
        let mut tx = small.begin().await.unwrap();
        sqlx::query("INSERT INTO db_pool_tx (id) VALUES (2)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rows = sqlx::query("SELECT id FROM db_pool_tx")
            .fetch_all(&small)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            small.size(),
            1,
            "a committed transaction keeps its connection"
        );
        sqlx::query("DROP TABLE db_pool_tx")
            .execute(&small)
            .await
            .unwrap();
        small.close().await;
    });
}

/// A transaction dropped open is rolled back on its connection, which is
/// kept: it may hold the only copy of a temp table or an in-memory database.
async fn a_dropped_transaction_keeps_its_connection(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = one_conn!(p);
        sqlx::query(MARK).execute(&small).await.unwrap();
        let mut tx = small.begin().await.unwrap();
        sqlx::query("INSERT INTO pool_mark (x) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        drop(tx);
        let rows = sqlx::query(SAME_CONN)
            .fetch_all(&small)
            .await
            .expect("the dropped transaction's connection was discarded");
        assert!(
            rows.is_empty(),
            "the dropped transaction was not rolled back"
        );
        // Not left inside a transaction: this commit is permanent.
        sqlx::query("INSERT INTO pool_mark (x) VALUES (2)")
            .execute(&small)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query(SAME_CONN)
                .fetch_all(&small)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!((small.size(), small.num_idle()), (1, 1));
        small.close().await;
    });
}

/// A commit cut off mid-exchange discards its connection: its outcome is unknown.
async fn a_commit_cut_off_mid_exchange_discards_the_connection(pool: &Pool) {
    use futures_util::FutureExt as _;
    typed!(pool, |p, _slow| {
        let small = one_conn!(p);
        sqlx::query(MARK).execute(&small).await.unwrap();
        // SQLite's worker thread can finish a commit within its first poll.
        let mut cut_off = false;
        for _ in 0..100 {
            let tx = small.begin().await.unwrap();
            cut_off = tx.commit().now_or_never().is_none();
            if cut_off {
                break;
            }
        }
        assert!(cut_off, "every commit finished on its first poll");
        assert!(
            sqlx::query(SAME_CONN).fetch_all(&small).await.is_err(),
            "the connection of a cut-off commit was reused"
        );
        small.close().await;
    });
}

/// With every connection out, a checkout waits `acquire_timeout`, then fails.
async fn an_exhausted_pool_times_out(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = options(p)
            .max_connections(1)
            .acquire_timeout(Duration::from_millis(300))
            .connect_with((*p.connect_options()).clone())
            .await
            .unwrap();
        let held = small.acquire().await.unwrap();
        let t = Instant::now();
        let err = small
            .acquire()
            .await
            .expect_err("the only connection is out");
        assert!(matches!(err, sqlx::Error::PoolTimedOut), "{err:?}");
        assert!(
            t.elapsed() >= Duration::from_millis(250),
            "{:?}",
            t.elapsed()
        );
        assert!(small.try_acquire().is_none());
        drop(held);
        small.acquire().await.expect("free again");
        small.close().await;
    });
}

/// A connection past `max_lifetime` is replaced, not handed out.
async fn a_connection_past_its_lifetime_is_replaced(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = options(p)
            .max_connections(1)
            .max_lifetime(Duration::from_millis(400))
            .connect_with((*p.connect_options()).clone())
            .await
            .unwrap();
        sqlx::query(MARK).execute(&small).await.unwrap();
        sqlx::query(SAME_CONN).fetch_all(&small).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            sqlx::query(SAME_CONN).fetch_all(&small).await.is_err(),
            "a connection past its lifetime was reused"
        );
        small.close().await;
    });
}

/// `close` refuses new checkouts and waits for the ones out.
async fn close_waits_for_checked_out_connections(pool: &Pool) {
    typed!(pool, |p, _slow| {
        let small = options(p)
            .max_connections(2)
            .min_connections(2)
            .connect_with((*p.connect_options()).clone())
            .await
            .unwrap();
        let held = small.acquire().await.unwrap();
        let closing = tokio::spawn({
            let small = small.clone();
            async move { small.close().await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !closing.is_finished(),
            "close returned with a connection out"
        );
        assert!(small.is_closed());
        let err = small.acquire().await.expect_err("closed");
        assert!(matches!(err, sqlx::Error::PoolClosed), "{err:?}");
        drop(held);
        tokio::time::timeout(Duration::from_secs(2), closing)
            .await
            .expect("close finishes once the connection is back")
            .unwrap();
        assert_eq!(small.size(), 0);
    });
}

tri_dialect_test! {
    setup: no_setup,
    sqlite: file,
    scenarios: [
        a_cancelled_query_discards_its_connection,
        a_cancelled_query_on_a_held_connection_discards_it,
        a_cancel_after_raw_use_discards_the_connection,
        a_stream_dropped_between_rows_keeps_its_connection,
        an_orm_read_tracks_its_connection,
        min_above_max_is_capped,
        a_slow_connect_keeps_the_top_up_under_the_max,
        close_returns_while_connections_come_back,
        a_finished_query_keeps_its_connection,
        a_dropped_transaction_rolls_back,
        a_dropped_transaction_keeps_its_connection,
        a_commit_cut_off_mid_exchange_discards_the_connection,
        an_exhausted_pool_times_out,
        a_connection_past_its_lifetime_is_replaced,
        close_waits_for_checked_out_connections,
    ],
}

/// An in-memory SQLite database lives only while a connection to it is
/// open: discarding the pool's only connection must not drop it.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_in_memory_database_outlives_a_discarded_connection() {
    let small = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE kept (id INT)")
        .execute(&small)
        .await
        .unwrap();
    let cut = tokio::time::timeout(
        Duration::from_millis(300),
        sqlx::query(SQLITE_SLOW).execute(&small),
    )
    .await;
    assert!(cut.is_err(), "the slow query finished early");
    sqlx::query("SELECT id FROM kept")
        .fetch_all(&small)
        .await
        .expect("the table outlived the discarded connection");
}

/// An ATTACHed in-memory database lives on one connection: a transaction
/// dropped open must not take it with the connection.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_attached_memory_database_outlives_a_dropped_transaction() {
    let small = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("ATTACH DATABASE ':memory:' AS aux")
        .execute(&small)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE aux.kept (id INT)")
        .execute(&small)
        .await
        .unwrap();
    let mut tx = small.begin().await.unwrap();
    sqlx::query("INSERT INTO aux.kept (id) VALUES (1)")
        .execute(&mut *tx)
        .await
        .unwrap();
    drop(tx);
    let rows = sqlx::query("SELECT id FROM aux.kept")
        .fetch_all(&small)
        .await
        .expect("the attached database outlived the dropped transaction");
    assert!(
        rows.is_empty(),
        "the dropped transaction was not rolled back"
    );
}
