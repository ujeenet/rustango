//! `pool.acquire()` holds one connection and every builder's `_on`
//! method runs on it, on each backend.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::{AggregateExpr, SqlValue};
use rustango::query::QuerySet;
use rustango::sql::sqlx;
use rustango::sql::{CounterPool as _, FetcherPool as _, ForeignKey, Pool, PoolConn, PooledConn};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone, PartialEq)]
#[rustango(table = "pc_author")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "pc_book")]
pub struct Book {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub title: String,
    pub author: ForeignKey<Author>,
}

async fn seeded(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "pc_book").await;
    drop_table(pool, "pc_review").await;
    fresh_table::<Author>(pool).await;
    for (id, name) in [(1, "Ada"), (2, "Bob")] {
        Author {
            id,
            name: name.into(),
        }
        .insert(pool)
        .await
        .expect("seed author");
    }
    fresh_table::<Book>(pool).await;
    for (id, author) in [(1, 1_i64), (2, 1), (3, 2)] {
        Book {
            id,
            title: format!("b{id}"),
            author: ForeignKey::new(author),
        }
        .insert(pool)
        .await
        .expect("seed book");
    }
}

/// The backend's id for the session `conn` holds.
async fn session_id(conn: &mut PoolConn) -> String {
    match conn.conn() {
        #[cfg(feature = "postgres")]
        PooledConn::Postgres(c) => sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
            .fetch_one(&mut **c)
            .await
            .expect("pid")
            .to_string(),
        #[cfg(feature = "mysql")]
        PooledConn::Mysql(c) => sqlx::query_scalar::<_, u64>("SELECT CONNECTION_ID()")
            .fetch_one(&mut **c)
            .await
            .expect("connection id")
            .to_string(),
        #[cfg(feature = "sqlite")]
        PooledConn::Sqlite(c) => {
            let mut h = c.lock_handle().await.expect("handle");
            format!("{:p}", h.as_raw_handle())
        }
        #[allow(unreachable_patterns)]
        _ => unreachable!("no backend enabled"),
    }
}

/// Premise: a held connection is one backend session; another is not.
async fn held_conn_is_one_session(pool: &Pool) {
    let mut a = pool.acquire().await.expect("acquire a");
    let mut b = pool.acquire().await.expect("acquire b");
    let first = session_id(&mut a).await;
    assert_eq!(first, session_id(&mut a).await);
    assert_ne!(first, session_id(&mut b).await);
}

/// `raw_*_on` run bound statements on the held session: a temp table
/// made by one is there for the next, and a MySQL lock spans DDL.
async fn raw_on_shares_one_session(pool: &Pool) {
    use rustango::sql::{raw_execute_on, raw_query_on};
    let mut conn = pool.acquire().await.expect("acquire");
    let ph = conn.dialect().placeholder(1);
    raw_execute_on(
        "CREATE TEMPORARY TABLE pc_tmp (id BIGINT)",
        vec![],
        &mut conn,
    )
    .await
    .expect("create temp");
    let n = raw_execute_on(
        &format!("INSERT INTO pc_tmp (id) VALUES ({ph})"),
        vec![SqlValue::I64(7)],
        &mut conn,
    )
    .await
    .expect("insert");
    assert_eq!(n, 1);
    let rows: Vec<(i64,)> = raw_query_on("SELECT id FROM pc_tmp", vec![], &mut conn)
        .await
        .expect("select");
    assert_eq!(rows, vec![(7,)]);
    // Another connection cannot see it.
    let mut other = pool.acquire().await.expect("acquire other");
    assert!(
        raw_query_on::<(i64,)>("SELECT id FROM pc_tmp", vec![], &mut other)
            .await
            .is_err()
    );
    drop(other);
    raw_execute_on("DROP TABLE pc_tmp", vec![], &mut conn)
        .await
        .expect("drop temp");

    #[cfg(feature = "mysql")]
    if matches!(conn.conn(), PooledConn::Mysql(_)) {
        let got: Vec<(i64,)> = raw_query_on("SELECT GET_LOCK('pc_ddl_lock', 5)", vec![], &mut conn)
            .await
            .expect("get_lock");
        assert_eq!(got, vec![(1,)]);
        raw_execute_on(
            "CREATE TABLE IF NOT EXISTS pc_locked (id BIGINT)",
            vec![],
            &mut conn,
        )
        .await
        .expect("ddl");
        let freed: Vec<(i64,)> =
            raw_query_on("SELECT RELEASE_LOCK('pc_ddl_lock')", vec![], &mut conn)
                .await
                .expect("release_lock");
        assert_eq!(freed, vec![(1,)]);
        raw_execute_on("DROP TABLE pc_locked", vec![], &mut conn)
            .await
            .expect("drop");
    }
}

/// `raw_*_on` take any executor: a tx sees its own write and rolls it
/// back; a `&Pool` reads the committed rows.
async fn raw_on_runs_on_a_tx_and_a_pool(pool: &Pool) {
    use rustango::sql::{raw_execute_on, raw_query_on};
    let ph = pool.dialect().placeholder(1);
    let insert = format!("INSERT INTO pc_author (id, name) VALUES ({ph}, 'Cy')");
    let count = "SELECT COUNT(*) FROM pc_author";
    let mut tx = rustango::sql::transaction_pool(pool).await.expect("begin");
    let n = raw_execute_on(&insert, vec![SqlValue::I64(3)], &mut tx)
        .await
        .expect("insert in tx");
    assert_eq!(n, 1);
    let got: Vec<(i64,)> = raw_query_on(count, vec![], &mut tx)
        .await
        .expect("tx count");
    assert_eq!(got, vec![(3,)]);
    tx.rollback().await.expect("rollback");
    let got = raw_query_on::<(i64,)>(count, vec![], pool)
        .await
        .expect("pool count");
    assert_eq!(got, vec![(2,)]);
    let n = raw_execute_on(&insert, vec![SqlValue::I64(3)], pool)
        .await
        .expect("insert on pool");
    assert_eq!(n, 1);
    assert_eq!(by_id().count(pool).await.unwrap(), 3);
}

fn by_id() -> QuerySet<Author> {
    Author::objects().order_by(&[("id", false)])
}

/// Every builder's `_on` returns what its pool twin returns.
async fn on_conn_matches_pool(pool: &Pool) {
    let mut conn = pool.acquire().await.expect("acquire");
    let c = &mut conn;
    assert_eq!(
        by_id().fetch_on(&mut *c).await.unwrap(),
        by_id().fetch(pool).await.unwrap()
    );
    assert_eq!(by_id().fetch_on(pool).await.unwrap().len(), 2);
    assert_eq!(by_id().count_on(&mut *c).await.unwrap(), 2);
    assert!(by_id().exists_on(&mut *c).await.unwrap());
    assert!(!by_id()
        .filter("id", 9_i64)
        .exists_on(&mut *c)
        .await
        .unwrap());
    assert_eq!(
        by_id().first_on(&mut *c).await.unwrap().map(|a| a.name),
        Some("Ada".into())
    );
    assert_eq!(
        by_id()
            .values_dict(&["name"])
            .fetch_on(&mut *c)
            .await
            .unwrap(),
        by_id().values_dict(&["name"]).fetch(pool).await.unwrap()
    );
    assert_eq!(
        by_id()
            .values_list(&["id", "name"])
            .fetch_on(&mut *c)
            .await
            .unwrap(),
        by_id()
            .values_list(&["id", "name"])
            .fetch(pool)
            .await
            .unwrap()
    );
    assert_eq!(
        by_id()
            .values_list_flat("name")
            .fetch_on::<String>(&mut *c)
            .await
            .unwrap(),
        ["Ada", "Bob"]
    );
    assert_eq!(
        by_id()
            .values_list_flat("name")
            .first_on::<String>(&mut *c)
            .await
            .unwrap(),
        Some("Ada".into())
    );
    let agg = || {
        Author::objects()
            .aggregate()
            .annotate("n", AggregateExpr::Count(None))
    };
    assert_eq!(
        agg().fetch_on(&mut *c).await.unwrap(),
        agg().fetch(pool).await.unwrap()
    );
}

/// The `_on` queries run on the held session: a TEMP table there hides
/// the real one, which the pool still sees.
async fn queries_run_on_the_held_session(pool: &Pool) {
    let mut conn = pool.acquire().await.expect("acquire");
    let ddl = "CREATE TEMPORARY TABLE pc_author (id BIGINT PRIMARY KEY, name VARCHAR(40) NOT NULL)";
    match conn.conn() {
        #[cfg(feature = "postgres")]
        PooledConn::Postgres(c) => drop(sqlx::query(ddl).execute(&mut **c).await.unwrap()),
        #[cfg(feature = "mysql")]
        PooledConn::Mysql(c) => drop(sqlx::query(ddl).execute(&mut **c).await.unwrap()),
        #[cfg(feature = "sqlite")]
        PooledConn::Sqlite(c) => drop(sqlx::query(ddl).execute(&mut **c).await.unwrap()),
        #[allow(unreachable_patterns)]
        _ => unreachable!("no backend enabled"),
    }
    let c = &mut conn;
    assert!(by_id().fetch_on(&mut *c).await.unwrap().is_empty());
    assert_eq!(by_id().count_on(&mut *c).await.unwrap(), 0);
    assert!(!by_id().exists_on(&mut *c).await.unwrap());
    assert_eq!(by_id().first_on(&mut *c).await.unwrap(), None);
    assert!(by_id()
        .values_dict(&["name"])
        .fetch_on(&mut *c)
        .await
        .unwrap()
        .is_empty());
    assert!(by_id()
        .values_list(&["name"])
        .fetch_on(&mut *c)
        .await
        .unwrap()
        .is_empty());
    assert!(by_id()
        .values_list_flat("name")
        .fetch_on::<String>(&mut *c)
        .await
        .unwrap()
        .is_empty());
    let agg = || {
        Author::objects()
            .aggregate()
            .annotate("n", AggregateExpr::Count(None))
    };
    // One summary row each: none on the held session, some on the pool.
    let n = |rows: Vec<std::collections::HashMap<String, SqlValue>>| rows[0]["n"].clone();
    assert_eq!(n(agg().fetch_on(&mut *c).await.unwrap()), SqlValue::I64(0));
    assert_ne!(n(agg().fetch(pool).await.unwrap()), SqlValue::I64(0));
    assert_eq!(by_id().count(pool).await.unwrap(), 2);
}

/// A transaction opened on the held connection reads its own writes
/// through `_on`; so does one from `transaction_pool`.
async fn on_tx_sees_its_writes(pool: &Pool) {
    let mut conn = pool.acquire().await.expect("acquire");
    let mut tx = conn.begin().await.expect("begin");
    let cy = Author {
        id: 3,
        name: "Cy".into(),
    };
    cy.insert_tx(&mut tx).await.expect("insert");
    assert_eq!(by_id().count_on(&mut tx).await.unwrap(), 3);
    assert_eq!(by_id().fetch_on(&mut tx).await.unwrap().len(), 3);
    assert_eq!(
        by_id()
            .values_list_flat("name")
            .fetch_on::<String>(&mut tx)
            .await
            .unwrap(),
        ["Ada", "Bob", "Cy"]
    );
    tx.rollback().await.expect("rollback");
    assert_eq!(by_id().count_on(&mut conn).await.unwrap(), 2);
    drop(conn);

    let mut tx = rustango::sql::transaction_pool(pool).await.expect("begin");
    cy.insert_tx(&mut tx).await.expect("insert");
    assert!(by_id()
        .filter("id", 3_i64)
        .exists_on(&mut tx)
        .await
        .unwrap());
    tx.rollback().await.expect("rollback");
}

/// The `_on` methods that took only a Postgres executor run on a held
/// connection on every backend, one counted query each.
async fn former_pg_only_on_methods_run_on_a_held_conn(pool: &Pool) {
    use rustango::sql::{
        annotate_count_children_on, explain_pool, fetch_aggregate_on, ExplainOptions,
    };
    use rustango::testkit::assertions::assert_num_queries as one;
    let mut conn = pool.acquire().await.expect("acquire");
    let c = &mut conn;

    let page = one(1, by_id().limit(1).fetch_paginated_on(&mut *c))
        .await
        .unwrap();
    assert_eq!((page.rows.len(), page.total), (1, 2));

    let bulk = one(
        1,
        Author::objects().in_bulk_on(Author::id, [1_i64, 2], |a| a.id, &mut *c),
    )
    .await
    .unwrap();
    assert_eq!(bulk[&2].name, "Bob");

    let counts = one(
        1,
        annotate_count_children_on::<Author, _>(by_id(), "pc_book", "author", &mut *c),
    )
    .await
    .unwrap();
    let counts: Vec<(i64, i64)> = counts.into_iter().map(|(a, n)| (a.id, n)).collect();
    assert_eq!(counts, [(1, 2), (2, 1)]);

    let plan = one(1, by_id().explain_on(ExplainOptions::default(), &mut *c))
        .await
        .unwrap();
    assert!(!plan.is_empty());
    let q = by_id().compile().unwrap();
    let plan = one(1, explain_pool(&q, ExplainOptions::default(), pool))
        .await
        .unwrap();
    assert!(!plan.is_empty());

    let agg = Author::objects()
        .aggregate()
        .values(&[])
        .annotate("n", AggregateExpr::Count(None))
        .compile()
        .unwrap();
    let rows = one(1, fetch_aggregate_on(&agg, &mut *c)).await.unwrap();
    assert_eq!(rows.len(), 1);

    let mut book = Book::objects()
        .filter("id", 3_i64)
        .fetch_on(&mut *c)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        one(1, book.author.get_on(&mut *c)).await.unwrap().name,
        "Bob"
    );

    let renamed = one(
        1,
        Author::objects()
            .filter("id", 2_i64)
            .update()
            .set("name", "Cy")
            .execute_on(&mut *c),
    )
    .await
    .unwrap();
    assert_eq!(renamed, 1);
    let gone = one(1, Book::objects().filter("id", 3_i64).delete_on(&mut *c))
        .await
        .unwrap();
    assert_eq!(gone, 1);
    drop(conn);
    assert_eq!(Book::objects().count(pool).await.unwrap(), 2);
    let names: Vec<String> = by_id()
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.name)
        .collect();
    assert_eq!(names, ["Ada", "Cy"]);
}

/// A child whose primary key is not `id`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "pc_review")]
pub struct Review {
    #[rustango(primary_key)]
    pub review_no: i64,
    pub author: ForeignKey<Author>,
}

/// A filtered, limited parent queryset counts children whose pk is not `id`.
async fn annotate_count_children_honours_where_and_child_pk(pool: &Pool) {
    use rustango::sql::annotate_count_children_on;
    use rustango::testkit::matrix::fresh_table;
    fresh_table::<Review>(pool).await;
    for (review_no, author) in [(10, 2_i64), (11, 2), (12, 1)] {
        Review {
            review_no,
            author: ForeignKey::new(author),
        }
        .insert(pool)
        .await
        .expect("seed review");
    }
    let qs = by_id().filter("name", "Bob");
    let rows = annotate_count_children_on::<Author, _>(qs, "pc_review", "author", pool)
        .await
        .expect("filtered parent");
    let rows: Vec<(i64, i64)> = rows.into_iter().map(|(a, n)| (a.id, n)).collect();
    assert_eq!(rows, [(2, 2)]);

    let rows = annotate_count_children_on::<Author, _>(by_id().limit(1), "pc_book", "author", pool)
        .await
        .expect("limited parent");
    let rows: Vec<(i64, i64)> = rows.into_iter().map(|(a, n)| (a.id, n)).collect();
    assert_eq!(rows, [(1, 2)]);
}

/// A UNION or `distinct_on` parent still gets its count column.
async fn annotate_count_children_on_union_and_distinct_on(pool: &Pool) {
    use rustango::sql::annotate_count_children_on;
    let counts = |rows: Vec<(Author, i64)>| {
        let mut v: Vec<(i64, i64)> = rows.into_iter().map(|(a, n)| (a.id, n)).collect();
        v.sort_unstable();
        v
    };
    let union = Author::objects()
        .filter("id", 1_i64)
        .union(Author::objects().filter("id", 2_i64));
    let rows = annotate_count_children_on::<Author, _>(union, "pc_book", "author", pool)
        .await
        .expect("union parent");
    assert_eq!(counts(rows), [(1, 2), (2, 1)]);

    // A second "Ada" with a book of its own: `distinct_on` must drop it.
    Author {
        id: 3,
        name: "Ada".into(),
    }
    .insert(pool)
    .await
    .expect("second Ada");
    Book {
        id: 4,
        title: "b4".into(),
        author: ForeignKey::new(3),
    }
    .insert(pool)
    .await
    .expect("her book");
    let distinct = Author::objects()
        .distinct_on(&["name"])
        .order_by(&[("name", false), ("id", false)]);
    let rows = annotate_count_children_on::<Author, _>(distinct, "pc_book", "author", pool)
        .await
        .expect("distinct_on parent");
    assert_eq!(counts(rows), [(1, 2), (2, 1)]);
}

/// A one-connection pool on the same database, so a release is visible.
async fn one_conn(pool: &Pool) -> Pool {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::MySqlPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => Pool::Sqlite(
            rustango::sql::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        _ => unreachable!("unhandled variant"),
    }
}

/// Read one session setting on `conn`, after setting it when `set`.
async fn session_setting(conn: &mut PoolConn, set: bool) -> String {
    match conn.conn() {
        #[cfg(feature = "postgres")]
        PooledConn::Postgres(c) => {
            if set {
                sqlx::query("SET application_name = 'rustango_leak'")
                    .execute(&mut **c)
                    .await
                    .unwrap();
            }
            sqlx::query_scalar("SELECT current_setting('application_name')")
                .fetch_one(&mut **c)
                .await
                .unwrap()
        }
        #[cfg(feature = "mysql")]
        PooledConn::Mysql(c) => {
            if set {
                sqlx::query("SET @rustango_leak = 'rustango_leak'")
                    .execute(&mut **c)
                    .await
                    .unwrap();
            }
            sqlx::query_scalar("SELECT CAST(COALESCE(@rustango_leak, '') AS CHAR)")
                .fetch_one(&mut **c)
                .await
                .unwrap()
        }
        #[cfg(feature = "sqlite")]
        PooledConn::Sqlite(c) => {
            // Per connection; `cache_size` would live in the shared in-memory cache.
            if set {
                sqlx::query("PRAGMA reverse_unordered_selects = 1")
                    .execute(&mut **c)
                    .await
                    .unwrap();
            }
            sqlx::query_scalar::<_, i64>("PRAGMA reverse_unordered_selects")
                .fetch_one(&mut **c)
                .await
                .unwrap()
                .to_string()
        }
        #[allow(unreachable_patterns)]
        _ => unreachable!("no backend enabled"),
    }
}

/// Session state set on a held connection reaches the next borrower,
/// unless the connection is closed on drop.
async fn close_on_drop_keeps_session_state_out_of_the_pool(pool: &Pool) {
    let p = one_conn(pool).await;
    let mut conn = p.acquire().await.unwrap();
    let default = session_setting(&mut conn, false).await;
    let set = session_setting(&mut conn, true).await;
    assert_ne!(set, default);
    drop(conn);
    let mut conn = p.acquire().await.unwrap();
    assert_eq!(
        session_setting(&mut conn, false).await,
        set,
        "premise: sqlx keeps it"
    );
    conn.close_on_drop();
    drop(conn);
    let mut conn = p.acquire().await.unwrap();
    assert_eq!(session_setting(&mut conn, false).await, default);
}

tri_dialect_test!(
    setup: seeded,
    scenarios: [
        held_conn_is_one_session,
        raw_on_shares_one_session,
        raw_on_runs_on_a_tx_and_a_pool,
        on_conn_matches_pool,
        queries_run_on_the_held_session,
        on_tx_sees_its_writes,
        former_pg_only_on_methods_run_on_a_held_conn,
        close_on_drop_keeps_session_state_out_of_the_pool,
        annotate_count_children_honours_where_and_child_pk,
        annotate_count_children_on_union_and_distinct_on,
    ]
);
