//! "Claim the next job" with `select_for_update` on every backend. On SQLite
//! the transaction must take the write lock at `BEGIN`, or the second
//! worker's UPDATE fails with SQLITE_BUSY. Also: share locks keep `NOWAIT`,
//! and single-row reads (typed and JSON) fetch one row.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::sql::{DialectKind, ExecError, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "ocl_job", app = "ocl")]
pub struct Job {
    #[rustango(primary_key)]
    pub id: i64,
    pub worker: Option<i64>,
}

/// Claim the lowest free job for `worker`, or `None` when all are taken.
async fn claim(pool: &Pool, worker: i64) -> Result<Option<i64>, ExecError> {
    let mut tx = rustango::sql::write_transaction(pool).await?;
    let free: Vec<Job> = Job::objects()
        .filter("worker__isnull", true)
        .order_by(&[("id", false)])
        .limit(1)
        .select_for_update()
        .skip_locked()
        .silent_on_sqlite()
        .fetch_on(&mut tx)
        .await?;
    let Some(job) = free.first() else {
        tx.commit().await?;
        return Ok(None);
    };
    Job::objects()
        .filter("id", job.id)
        .update()
        .set("worker", worker)
        .execute_on(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(Some(job.id))
}

/// [`claim`] inside `atomic`, which takes the SQLite write lock at `BEGIN` too.
async fn claim_atomic(pool: &Pool, worker: i64) -> Result<Option<i64>, ExecError> {
    rustango::sql::atomic(pool, move |tx| {
        Box::pin(async move {
            let mut guard = tx.lock().await?;
            let free: Vec<Job> = Job::objects()
                .filter("worker__isnull", true)
                .order_by(&[("id", false)])
                .limit(1)
                .select_for_update()
                .skip_locked()
                .silent_on_sqlite()
                .fetch_on(&mut *guard)
                .await?;
            let Some(job) = free.first() else {
                return Ok(None);
            };
            Job::objects()
                .filter("id", job.id)
                .update()
                .set("worker", worker)
                .execute_on(&mut *guard)
                .await?;
            Ok(Some(job.id))
        })
    })
    .await
}

/// A default `atomic` stays deferred: a pool write inside it, on another
/// connection, does not wait for the block's lock.
async fn pool_write_inside_a_default_atomic(pool: &Pool) {
    Job::objects().delete_on(pool).await.expect("clear");
    let p = pool.clone();
    rustango::atomic!(pool, |tx| {
        let seen = Job::objects().fetch_on(&mut *tx.lock().await?).await?;
        assert!(seen.is_empty());
        Job {
            id: 1,
            worker: None,
        }
        .insert(&p)
        .await?;
        Ok::<_, ExecError>(())
    })
    .await
    .expect("a pool write inside atomic");
    let jobs = Job::objects().fetch(pool).await.expect("fetch");
    assert_eq!(jobs.len(), 1);
}

/// Two workers racing over two jobs each claim one, every round.
async fn racing_workers_claim_distinct_jobs(pool: &Pool) {
    race(pool, |pool, worker| Box::pin(claim(pool, worker))).await;
}

/// The same race in `atomic` blocks.
async fn racing_atomic_workers_claim_distinct_jobs(pool: &Pool) {
    race(pool, |pool, worker| Box::pin(claim_atomic(pool, worker))).await;
}

type Claim<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<i64>, ExecError>> + 'a>>;

async fn race(pool: &Pool, claim: impl for<'a> Fn(&'a Pool, i64) -> Claim<'a>) {
    for round in 0..20 {
        Job::objects().delete_on(pool).await.expect("clear");
        for id in [1, 2] {
            Job { id, worker: None }.insert(pool).await.expect("job");
        }
        let barrier = tokio::sync::Barrier::new(2);
        let run = |worker: i64| {
            let barrier = &barrier;
            let claim = &claim;
            async move {
                barrier.wait().await;
                claim(pool, worker).await
            }
        };
        let (a, b) = tokio::join!(run(1), run(2));
        let a = a.unwrap_or_else(|e| panic!("round {round}: worker 1: {e}"));
        let b = b.unwrap_or_else(|e| panic!("round {round}: worker 2: {e}"));
        assert!(
            a.is_some() && b.is_some() && a != b,
            "round {round}: {a:?} {b:?}"
        );
    }
}

/// A share lock keeps `NOWAIT`: on a row another transaction holds it
/// fails at once instead of waiting.
async fn a_share_lock_keeps_nowait(pool: &Pool) {
    Job::objects().delete_on(pool).await.expect("clear");
    Job {
        id: 1,
        worker: None,
    }
    .insert(pool)
    .await
    .expect("job");
    let share = Job::objects()
        .filter("id", 1_i64)
        .for_share()
        .nowait()
        .silent_on_sqlite();
    let mut tx = rustango::sql::write_transaction(pool).await.expect("tx");
    Job::objects()
        .filter("id", 1_i64)
        .select_for_update()
        .silent_on_sqlite()
        .fetch_on(&mut tx)
        .await
        .expect("hold the row");
    let read = share.fetch(pool);
    let other = tokio::time::timeout(std::time::Duration::from_secs(5), read)
        .await
        .expect("the share lock waited: NOWAIT was dropped");
    if pool.dialect().kind() == DialectKind::Sqlite {
        // No row locks on SQLite: the clause is dropped and the read goes through.
        assert_eq!(other.expect("read").len(), 1);
    } else {
        assert!(other.is_err(), "read a locked row: {other:?}");
    }
    tx.rollback().await.expect("rollback");
}

/// Two transactions hold a share lock on one row at once; a third cannot
/// lock it for an update. `OF` and `SKIP LOCKED` run on every server.
async fn a_share_lock_is_shared_and_stops_writers(pool: &Pool) {
    Job::objects().delete_on(pool).await.expect("clear");
    for id in [1, 2] {
        Job { id, worker: None }.insert(pool).await.expect("job");
    }
    let one = || Job::objects().filter("id", 1_i64).silent_on_sqlite();
    let mut a = rustango::sql::transaction_pool(pool).await.expect("a");
    let mut b = rustango::sql::transaction_pool(pool).await.expect("b");
    for tx in [&mut a, &mut b] {
        let rows = one().for_share().nowait().fetch_on(tx).await;
        assert_eq!(rows.expect("both share the row").len(), 1);
    }
    let writer = one().select_for_update().nowait().fetch(pool).await;
    let free = Job::objects()
        .select_for_update()
        .skip_locked()
        .silent_on_sqlite()
        .fetch(pool)
        .await
        .expect("skip the shared row");
    if pool.dialect().kind() == DialectKind::Sqlite {
        // No row locks: every read goes through.
        assert_eq!((writer.expect("read").len(), free.len()), (1, 2));
    } else {
        assert!(writer.is_err(), "locked a shared row: {writer:?}");
        assert_eq!(free.iter().map(|j| j.id).collect::<Vec<_>>(), [2]);
    }
    let of = one().for_share().of(&["ocl_job"]).skip_locked();
    assert_eq!(of.fetch(pool).await.expect("of").len(), 1);
    a.rollback().await.expect("rollback");
    b.rollback().await.expect("rollback");
}

/// A single-row read fetches one row, so a later row that cannot decode
/// does not fail it.
async fn a_single_row_read_fetches_one_row(pool: &Pool) {
    Job::objects().delete_on(pool).await.expect("clear");
    for (id, worker) in [(1, Some(7)), (2, None)] {
        Job { id, worker }.insert(pool).await.expect("job");
    }
    if pool.dialect().kind() == DialectKind::Sqlite {
        // SQLite decodes NULL as 0; text in the integer column fails instead.
        rustango::sql::raw_execute_pool(
            "UPDATE ocl_job SET worker = 'x' WHERE id = 2",
            Vec::new(),
            pool,
        )
        .await
        .expect("text in row 2");
    }
    let q = Job::objects()
        .order_by(&[("id", false)])
        .compile()
        .expect("compile");
    let first: Option<(i64, i64)> = rustango::sql::select_one_row_pool(&q, pool)
        .await
        .expect("only the first row is read");
    assert_eq!(first, Some((1, 7)));
}

/// The JSON single-row read stops at the first match: row 2's `ABS`
/// overflows on every backend, so reading it would fail the query.
async fn a_single_row_json_read_fetches_one_row(pool: &Pool) {
    use rustango::core::{funcs::abs, Expr, Op, SqlValue, WhereExpr, F};
    Job::objects().delete_on(pool).await.expect("clear");
    for (id, worker) in [(1, Some(7)), (2, Some(i64::MIN))] {
        Job { id, worker }.insert(pool).await.expect("job");
    }
    let q = Job::objects()
        .where_raw(WhereExpr::ExprCompare {
            lhs: abs(F("worker")),
            op: Op::Gte,
            rhs: Expr::Literal(SqlValue::I64(0)),
        })
        .compile()
        .expect("compile");
    let fields: Vec<_> = <Job as rustango::core::Model>::SCHEMA
        .scalar_fields()
        .collect();
    let row = rustango::sql::select_one_row_as_json(&q, &fields, pool)
        .await
        .expect("only the first row is read")
        .expect("a row");
    assert_eq!(row["id"], 1);
}

/// `table_lock_wait` ends a write's wait for a table another session keeps,
/// long before MySQL's own limit of a year.
async fn a_write_waits_as_long_as_it_says(pool: &Pool) {
    use rustango::core::{Column as _, InsertQuery, Model as _, SqlValue};
    use std::time::Duration;

    Job::objects().delete_on(pool).await.expect("clear");
    let limit = Duration::from_millis(500);
    let insert = |id: i64| {
        InsertQuery::new(Job::SCHEMA, vec!["id"], vec![SqlValue::I64(id)]).table_lock_wait(limit)
    };
    let update = Job::objects()
        .where_(Job::id.eq(1))
        .update()
        .set("worker", 7_i64)
        .compile()
        .expect("compile")
        .table_lock_wait(limit);

    if pool.dialect().kind() == DialectKind::Postgres {
        for refused in [
            rustango::sql::insert_on(&insert(1), pool).await,
            rustango::sql::update_on(&update, pool).await.map(drop),
        ] {
            let e = refused.expect_err("PostgreSQL has no limit for one statement");
            assert!(e.to_string().contains("table_lock_wait"), "{e}");
        }
        return;
    }
    // Free, both write.
    rustango::sql::insert_on(&insert(1), pool)
        .await
        .expect("free");
    let changed = rustango::sql::update_on(&update, pool).await;
    assert_eq!(changed.expect("free"), 1);
    #[cfg(feature = "mysql")]
    if pool.dialect().kind() == DialectKind::Mysql {
        let mut holder = pool.acquire().await.expect("a connection");
        holder.close_on_drop();
        if let rustango::sql::PooledConn::Mysql(c) = holder.conn() {
            // Unprepared: MySQL refuses it as a prepared statement.
            rustango::sql::sqlx::raw_sql("LOCK TABLES ocl_job WRITE")
                .execute(&mut **c)
                .await
                .expect("lock");
        }
        let started = std::time::Instant::now();
        let writes = async {
            let inserted = rustango::sql::insert_on(&insert(2), pool).await;
            (inserted, rustango::sql::update_on(&update, pool).await)
        };
        let done = tokio::time::timeout(Duration::from_secs(10), writes).await;
        let waited = started.elapsed();
        drop(holder);
        let (inserted, updated) = done.expect("both gave up by themselves");
        assert!(waited >= Duration::from_secs(1), "{waited:?}");
        for e in [inserted.expect_err("held"), updated.expect_err("held")] {
            assert!(e.is_transient(), "{e}");
        }
    }
}

tri_dialect_test! {
    model: Job,
    sqlite: file,
    scenarios: [
        racing_workers_claim_distinct_jobs,
        racing_atomic_workers_claim_distinct_jobs,
        pool_write_inside_a_default_atomic,
        a_share_lock_keeps_nowait,
        a_share_lock_is_shared_and_stops_writers,
        a_write_waits_as_long_as_it_says,
        a_single_row_read_fetches_one_row,
        a_single_row_json_read_fetches_one_row,
    ],
}
