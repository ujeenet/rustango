//! Temporary tables on a `TempConn`: create, load, join with real tables,
//! finish; the binder refusing a temp table off its connection; cleanup of
//! an unfinished or cancelled one; both tenancy modes.

#![cfg(all(
    feature = "testkit",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::time::Duration;

use rustango::core::joins::aliased;
use rustango::core::{Join, JoinKind, Model as _, Op, WhereExpr};
use rustango::query::QuerySet;
use rustango::sql::{
    atomic, raw_execute_pool, raw_query_pool, DialectKind, ExecError, FetcherPool as _, ForeignKey,
    Pool, TableTarget, TempConn, TempTableError,
};
use rustango::{tri_dialect_test, Model};

#[cfg(all(feature = "tenancy", any(feature = "postgres", feature = "mysql")))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

#[derive(Model, Debug, Clone, PartialEq)]
#[rustango(table = "ttri_item")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32)]
    pub sku: String,
    pub stock: i32,
}

#[derive(Model, Debug, Clone, PartialEq)]
#[rustango(temporary, table = "tmp_ttri_row")]
pub struct TmpRow {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32, index)]
    pub sku: String,
    pub qty: i32,
}

#[derive(Model, Debug, Clone)]
#[rustango(temporary, table = "tmp_ttri_other")]
pub struct TmpOther {
    #[rustango(primary_key)]
    pub id: i64,
}

/// Foreign keys to a temp and to a real model: plain columns, no constraint.
#[derive(Model, Debug, Clone)]
#[rustango(temporary, table = "tmp_ttri_line")]
pub struct TmpLine {
    #[rustango(primary_key)]
    pub id: i64,
    pub row: ForeignKey<TmpRow, i64>,
    pub item: ForeignKey<Item, i64>,
}

fn line(id: i64, row: i64, item: i64) -> TmpLine {
    TmpLine {
        id,
        row: ForeignKey::unloaded(row),
        item: ForeignKey::unloaded(item),
    }
}

/// A second real table, for `insert_from` between real tables.
#[derive(Model, Debug, Clone, PartialEq)]
#[rustango(table = "ttri_archive")]
pub struct Archive {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32)]
    pub sku: String,
}

fn item(id: i64, sku: &str) -> Item {
    Item {
        id,
        sku: sku.to_owned(),
        stock: 1,
    }
}

fn row(id: i64, sku: &str, qty: i32) -> TmpRow {
    TmpRow {
        id,
        sku: sku.to_owned(),
        qty,
    }
}

fn skus() -> rustango::core::SelectQuery {
    QuerySet::<TmpRow>::new()
        .values_list_flat("sku")
        .compile()
        .unwrap()
}

async fn open(pool: &Pool) -> TempConn {
    TempConn::open(pool.acquire().await.unwrap()).await.unwrap()
}

fn temp_error<T: std::fmt::Debug>(r: Result<T, ExecError>) -> TempTableError {
    match r {
        Err(ExecError::TempTable(e)) => e,
        other => panic!("expected a temp-table refusal, got {other:?}"),
    }
}

fn on_wrong_connection<T: std::fmt::Debug>(r: Result<T, ExecError>) {
    let e = temp_error(r);
    assert!(
        matches!(
            e,
            TempTableError::OnWrongConnection {
                table: "tmp_ttri_row"
            }
        ),
        "{e:?}"
    );
}

/// A second, one-connection pool on the same database, so the next
/// checkout waits for the background cleanup to give the connection back.
async fn one_conn(pool: &Pool) -> Pool {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => Pool::Sqlite(
            rustango::sql::sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        _ => unreachable!("unhandled variant"),
    }
}

/// Whether `pool`'s (one) connection still has the temp table: a raw read
/// of it by its temp name fails with "no such table" once it is gone. Any
/// other failure fails the test, so a broken probe never reads as "gone".
async fn temp_table_left(pool: &Pool) -> bool {
    let d = pool.dialect();
    let sql = format!(
        "SELECT COUNT(*) FROM {}",
        TableTarget::in_schema(d.temp_schema(), TmpRow::SCHEMA.table).quoted(d)
    );
    match raw_query_pool::<(i64,)>(&sql, vec![], pool).await {
        Ok(_) => true,
        Err(e) if no_such_table(&e) => false,
        Err(e) => panic!("the temp-table probe failed: {e:?}"),
    }
}

/// PG 42P01, MySQL 42S02, SQLite "no such table".
fn no_such_table(e: &ExecError) -> bool {
    let ExecError::Driver(rustango::sql::sqlx::Error::Database(db)) = e else {
        return false;
    };
    matches!(db.code().as_deref(), Some("42P01" | "42S02"))
        || db.message().contains("no such table")
}

async fn item_ids(pool: &Pool) -> Vec<i64> {
    Item::objects()
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect()
}

tri_dialect_test!(
    model: Item,
    sqlite: file,
    scenarios: [
        create_fill_join_finish,
        binder_refuses_temp_tables_off_their_connection,
        create_refusals,
        real_table_of_the_same_name,
        real_writes_commit_at_finish,
        unfinished_and_cancelled_leave_nothing,
        open_inside_atomic_is_refused,
        mysql_refuses_a_temp_table_named_twice,
        two_connections_keep_their_own_rows,
        foreign_keys_between_temp_models,
        insert_from_copies_rows_in_sql,
        insert_from_refusals,
    ]
);

async fn create_fill_join_finish(pool: &Pool) {
    Item::bulk_insert(&[item(1, "a"), item(2, "b"), item(3, "c")], pool)
        .await
        .unwrap();
    let mut t = open(pool).await;
    t.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 5), row(2, "c", 7), row(3, "zz", 1)], &mut t)
        .await
        .unwrap();
    t.analyze::<TmpRow>().await.unwrap();

    let hits = Item::objects()
        .where_in_subquery("sku", skus())
        .order_by(&[("id", false)])
        .fetch_on(&mut t)
        .await
        .unwrap();
    assert_eq!(hits.iter().map(|i| i.id).collect::<Vec<_>>(), vec![1, 3]);

    let join = Join {
        target: TmpRow::SCHEMA,
        alias: "r",
        kind: JoinKind::Inner,
        on: WhereExpr::ExprCompare {
            lhs: aliased("r", "sku"),
            op: Op::Eq,
            rhs: aliased("ttri_item", "sku"),
        },
        project: vec![],
    };
    let joined = Item::objects()
        .join(join)
        .order_by(&[("id", false)])
        .fetch_on(&mut t)
        .await
        .unwrap();
    assert_eq!(joined.iter().map(|i| i.id).collect::<Vec<_>>(), vec![1, 3]);

    let gone = QuerySet::<TmpRow>::new()
        .filter("id", 3_i64)
        .delete_on(&mut t)
        .await
        .unwrap();
    assert_eq!(gone, 1);
    let set = QuerySet::<TmpRow>::new()
        .update()
        .set("qty", 9_i32)
        .execute_on(&mut t)
        .await
        .unwrap();
    assert_eq!(set, 2);
    let rows = QuerySet::<TmpRow>::new()
        .order_by(&[("id", false)])
        .fetch_on(&mut t)
        .await
        .unwrap();
    assert_eq!(rows, vec![row(1, "a", 9), row(2, "c", 9)]);
    drop(t.finish().await.unwrap());

    // Another TempConn never created it.
    let mut t2 = open(pool).await;
    let e = temp_error(QuerySet::<TmpRow>::new().count_on(&mut t2).await);
    assert!(
        matches!(
            e,
            TempTableError::NotCreated {
                table: "tmp_ttri_row"
            }
        ),
        "{e:?}"
    );
    t2.finish().await.unwrap();
}

/// The guard: a statement naming a temp table is refused before it is sent
/// on a pool, another connection, a transaction, or a TempConn without it.
async fn binder_refuses_temp_tables_off_their_connection(pool: &Pool) {
    let mut t = open(pool).await;
    t.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 1)], &mut t)
        .await
        .unwrap();

    on_wrong_connection(QuerySet::<TmpRow>::new().fetch(pool).await);
    on_wrong_connection(TmpRow::bulk_insert(&[row(2, "b", 1)], pool).await);
    on_wrong_connection(
        Item::objects()
            .where_in_subquery("sku", skus())
            .fetch(pool)
            .await,
    );
    on_wrong_connection(rustango::sql::truncate(pool, TmpRow::SCHEMA).await);
    let mut other = pool.acquire().await.unwrap();
    on_wrong_connection(QuerySet::<TmpRow>::new().fetch_on(&mut other).await);
    on_wrong_connection(TmpRow::bulk_insert_on(&[row(3, "c", 1)], &mut other).await);
    {
        let mut tx = other.begin().await.unwrap();
        on_wrong_connection(QuerySet::<TmpRow>::new().count_on(&mut tx).await);
        tx.rollback().await.unwrap();
    }
    drop(other);

    let e = temp_error(QuerySet::<TmpOther>::new().fetch_on(&mut t).await);
    assert!(
        matches!(
            e,
            TempTableError::NotCreated {
                table: "tmp_ttri_other"
            }
        ),
        "{e:?}"
    );
    // Refused before sending: PG's transaction is still usable.
    assert_eq!(QuerySet::<TmpRow>::new().count_on(&mut t).await.unwrap(), 1);
    t.finish().await.unwrap();
}

async fn create_refusals(pool: &Pool) {
    let mut t = open(pool).await;
    let e = temp_error(t.analyze::<TmpRow>().await);
    assert!(matches!(e, TempTableError::NotCreated { .. }), "{e:?}");
    t.create::<TmpRow>().await.unwrap();
    let e = temp_error(t.create::<TmpRow>().await);
    assert!(
        matches!(
            e,
            TempTableError::Exists {
                table: "tmp_ttri_row"
            }
        ),
        "{e:?}"
    );
    t.create::<TmpOther>().await.unwrap();
    t.finish().await.unwrap();
}

/// MySQL cannot qualify a temp table and PG would hide the real one from
/// unqualified SQL in the transaction, so both refuse; SQLite qualifies it,
/// so the real table stays apart.
async fn real_table_of_the_same_name(pool: &Pool) {
    let d = pool.dialect();
    let real = d.quote_ident(TmpRow::SCHEMA.table);
    raw_execute_pool(pool, &format!("DROP TABLE IF EXISTS {real}"), vec![])
        .await
        .unwrap();
    raw_execute_pool(
        pool,
        &format!("CREATE TABLE {real} (id BIGINT PRIMARY KEY, sku VARCHAR(32), qty INT)"),
        vec![],
    )
    .await
    .unwrap();
    raw_execute_pool(
        pool,
        &format!("INSERT INTO {real} VALUES (7, 'r', 1)"),
        vec![],
    )
    .await
    .unwrap();
    let mut t = open(pool).await;
    let created = t.create::<TmpRow>().await;
    if d.kind() != DialectKind::Sqlite {
        let e = temp_error(created);
        assert!(
            matches!(
                e,
                TempTableError::ShadowsTable {
                    table: "tmp_ttri_row"
                }
            ),
            "{e:?}"
        );
    } else {
        created.unwrap();
        TmpRow::bulk_insert_on(&[row(1, "t", 1)], &mut t)
            .await
            .unwrap();
        let ids: Vec<i64> = QuerySet::<TmpRow>::new()
            .fetch_on(&mut t)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![1], "read the real table");
    }
    t.finish().await.unwrap();
    let rows: Vec<(i64,)> = raw_query_pool(&format!("SELECT id FROM {real}"), vec![], pool)
        .await
        .unwrap();
    assert_eq!(rows, vec![(7,)], "the real table was touched");
    raw_execute_pool(pool, &format!("DROP TABLE {real}"), vec![])
        .await
        .unwrap();
}

/// PG runs a TempConn as one transaction: a real write on it commits at
/// `finish` and rolls back when it is dropped unfinished. MySQL and SQLite
/// keep connection scope, so the write stands either way.
async fn real_writes_commit_at_finish(pool: &Pool) {
    let one = one_conn(pool).await;
    let mut t = open(&one).await;
    t.create::<TmpRow>().await.unwrap();
    Item::bulk_insert_on(&[item(10, "x")], &mut t)
        .await
        .unwrap();
    drop(t);
    let expected = if pool.dialect().temp_tables_end_with_transaction() {
        Vec::<i64>::new()
    } else {
        vec![10]
    };
    assert_eq!(item_ids(&one).await, expected);
    assert!(!temp_table_left(&one).await);

    let mut t = open(&one).await;
    t.create::<TmpRow>().await.unwrap();
    Item::bulk_insert_on(&[item(11, "y")], &mut t)
        .await
        .unwrap();
    let conn = t.finish().await.unwrap();
    drop(conn);
    assert!(item_ids(&one).await.contains(&11));
    assert!(!temp_table_left(&one).await, "finish left the table");
}

/// Dropped unfinished, or cancelled in the middle of `create`, a TempConn
/// leaves no table on the connection it gives back to the pool.
async fn unfinished_and_cancelled_leave_nothing(pool: &Pool) {
    let one = one_conn(pool).await;
    let mut t = open(&one).await;
    t.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 1)], &mut t)
        .await
        .unwrap();
    drop(t);
    assert!(
        !temp_table_left(&one).await,
        "an unfinished TempConn leaked"
    );

    for _ in 0..3 {
        let mut t = open(&one).await;
        let _ = tokio::time::timeout(Duration::ZERO, t.create::<TmpRow>()).await;
        drop(t);
        assert!(!temp_table_left(&one).await, "a cancelled create leaked");
    }

    // The connection is clean: the table can be made again.
    let mut t = open(&one).await;
    t.create::<TmpRow>().await.unwrap();
    drop(t.finish().await.unwrap());
    assert!(!temp_table_left(&one).await);
}

async fn open_inside_atomic_is_refused(pool: &Pool) {
    let p = pool.clone();
    let opened = atomic(pool, move |_tx| {
        Box::pin(async move {
            let conn = p.acquire().await?;
            Ok(TempConn::open(conn).await.map(drop))
        })
    })
    .await
    .unwrap();
    assert!(
        matches!(opened, Err(ExecError::InAtomic { .. })),
        "{opened:?}"
    );
}

/// MySQL error 1137: refused before the statement is sent. PG and SQLite run it.
async fn mysql_refuses_a_temp_table_named_twice(pool: &Pool) {
    let mut t = open(pool).await;
    t.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 1), row(2, "b", 5)], &mut t)
        .await
        .unwrap();
    let big = || {
        QuerySet::<TmpRow>::new()
            .filter("qty__gt", 2_i32)
            .values_list_flat("sku")
            .compile()
            .unwrap()
    };
    let read = QuerySet::<TmpRow>::new()
        .where_in_subquery("sku", big())
        .count_on(&mut t)
        .await;
    let write = QuerySet::<TmpRow>::new()
        .where_in_subquery("sku", big())
        .update()
        .set("qty", 0_i32)
        .execute_on(&mut t)
        .await;
    if pool.dialect().kind() == DialectKind::Mysql {
        for e in [temp_error(read), temp_error(write)] {
            assert!(
                matches!(
                    e,
                    TempTableError::Reopened {
                        table: "tmp_ttri_row"
                    }
                ),
                "{e:?}"
            );
        }
    } else {
        assert_eq!(read.unwrap(), 1);
        assert_eq!(write.unwrap(), 1);
    }
    t.finish().await.unwrap();
}

async fn two_connections_keep_their_own_rows(pool: &Pool) {
    let mut a = open(pool).await;
    let mut b = open(pool).await;
    a.create::<TmpRow>().await.unwrap();
    b.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 1)], &mut a)
        .await
        .unwrap();
    TmpRow::bulk_insert_on(&[row(2, "b", 1), row(3, "c", 1)], &mut b)
        .await
        .unwrap();
    assert_eq!(QuerySet::<TmpRow>::new().count_on(&mut a).await.unwrap(), 1);
    assert_eq!(QuerySet::<TmpRow>::new().count_on(&mut b).await.unwrap(), 2);
    a.finish().await.unwrap();
    b.finish().await.unwrap();
}

/// A temp model's foreign keys write no constraint: either table can be
/// made first, an orphan row loads, and an explicit join follows them.
async fn foreign_keys_between_temp_models(pool: &Pool) {
    let mut t = open(pool).await;
    t.create::<TmpLine>().await.unwrap();
    t.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 1)], &mut t)
        .await
        .unwrap();
    TmpLine::bulk_insert_on(&[line(1, 1, 5), line(2, 99, 999)], &mut t)
        .await
        .unwrap();
    let join = Join {
        target: TmpRow::SCHEMA,
        alias: "r",
        kind: JoinKind::Inner,
        on: WhereExpr::ExprCompare {
            lhs: aliased("r", "id"),
            op: Op::Eq,
            rhs: aliased(
                "tmp_ttri_line",
                TmpLine::SCHEMA.field("row").unwrap().column,
            ),
        },
        project: vec![],
    };
    let joined: Vec<i64> = QuerySet::<TmpLine>::new()
        .join(join)
        .fetch_on(&mut t)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.id)
        .collect();
    assert_eq!(joined, vec![1]);
    t.finish().await.unwrap();
}

/// `insert_from` copies rows in one statement: real into temp, temp into
/// real on the TempConn, and real into real on the pool.
async fn insert_from_copies_rows_in_sql(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    Item::bulk_insert(&[item(1, "a"), item(2, "b"), item(3, "c")], pool)
        .await
        .unwrap();
    let mut t = open(pool).await;
    t.create::<TmpRow>().await.unwrap();
    let src = Item::objects()
        .filter(
            "id__in",
            rustango::core::SqlValue::List(vec![1_i64.into(), 3_i64.into()]),
        )
        .values_list(&["id", "sku", "stock"])
        .compile()
        .unwrap();
    let n = QuerySet::<TmpRow>::insert_from(&["id", "sku", "qty"], src)
        .execute_on(&mut t)
        .await
        .unwrap();
    assert_eq!(n, 2);
    let rows = QuerySet::<TmpRow>::new()
        .order_by(&[("id", false)])
        .fetch_on(&mut t)
        .await
        .unwrap();
    assert_eq!(rows, vec![row(1, "a", 1), row(3, "c", 1)]);

    TmpRow::bulk_insert_on(&[row(10, "x", 4)], &mut t)
        .await
        .unwrap();
    let back = QuerySet::<TmpRow>::new()
        .filter("id", 10_i64)
        .values_list(&["id", "sku", "qty"])
        .compile()
        .unwrap();
    let n = QuerySet::<Item>::insert_from(&["id", "sku", "stock"], back)
        .execute_on(&mut t)
        .await
        .unwrap();
    assert_eq!(n, 1);
    t.finish().await.unwrap();
    assert_eq!(item_ids(pool).await, vec![1, 2, 3, 10]);

    fresh_table::<Archive>(pool).await;
    let all = Item::objects()
        .values_list(&["id", "sku"])
        .compile()
        .unwrap();
    let n = QuerySet::<Archive>::insert_from(&["id", "sku"], all)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(n, 4);
    drop_table(pool, Archive::SCHEMA.table).await;
}

/// Refused before anything is sent: a temp target off its TempConn, a
/// column count or field that does not fit, and on MySQL a temp table on
/// both sides.
async fn insert_from_refusals(pool: &Pool) {
    let ids = || {
        Item::objects()
            .values_list(&["id", "sku", "stock"])
            .compile()
            .unwrap()
    };
    on_wrong_connection(
        QuerySet::<TmpRow>::insert_from(&["id", "sku", "qty"], ids())
            .execute(pool)
            .await,
    );
    let mut t = open(pool).await;
    t.create::<TmpRow>().await.unwrap();
    let short = QuerySet::<TmpRow>::insert_from(&["id", "sku"], ids())
        .execute_on(&mut t)
        .await;
    assert!(
        matches!(
            short,
            Err(ExecError::Sql(
                rustango::sql::SqlError::InsertShapeMismatch {
                    columns: 2,
                    values: 3
                }
            ))
        ),
        "{short:?}"
    );
    let unknown = QuerySet::<TmpRow>::insert_from(&["id", "sku", "nope"], ids())
        .execute_on(&mut t)
        .await;
    assert!(
        matches!(
            unknown,
            Err(ExecError::Query(
                rustango::core::QueryError::UnknownField { .. }
            ))
        ),
        "{unknown:?}"
    );
    if pool.dialect().kind() == DialectKind::Mysql {
        let own = QuerySet::<TmpRow>::new()
            .values_list(&["id", "sku", "qty"])
            .compile()
            .unwrap();
        let e = temp_error(
            QuerySet::<TmpRow>::insert_from(&["id", "sku", "qty"], own)
                .execute_on(&mut t)
                .await,
        );
        assert!(matches!(e, TempTableError::Reopened { .. }), "{e:?}");
    }
    // Every refusal came before the database: PG's transaction still works.
    assert_eq!(QuerySet::<TmpRow>::new().count_on(&mut t).await.unwrap(), 0);
    t.finish().await.unwrap();
}

/// A lookup or `select_related` cannot follow an FK to a temp model (it is
/// never registered); the error says so instead of blaming the build.
#[test]
fn lookups_refuse_to_follow_a_temp_foreign_key() {
    for e in [
        QuerySet::<TmpLine>::new().select_related("row").compile(),
        QuerySet::<TmpLine>::new()
            .filter("row__qty", 1_i32)
            .compile(),
    ] {
        let msg = e.unwrap_err().to_string();
        assert!(msg.contains("`tmp_ttri_row` is a temporary table"), "{msg}");
    }
}

/// Temp models never reach the registry, so migrations, admin and the
/// other registry walkers never see them.
#[test]
fn temp_models_are_not_registered() {
    assert!(TmpRow::SCHEMA.temporary && !TmpRow::SCHEMA.owns_table());
    let listed: Vec<&str> = rustango::core::inventory::iter::<rustango::core::ModelEntry>
        .into_iter()
        .filter(|e| e.schema.temporary || e.schema.table.starts_with("tmp_"))
        .map(|e| e.schema.table)
        .collect();
    assert!(listed.is_empty(), "registered: {listed:?}");
    assert!(
        rustango::core::inventory::iter::<rustango::core::ModelEntry>
            .into_iter()
            .any(|e| e.schema.table == Item::SCHEMA.table)
    );
}

/// A one-connection in-memory SQLite pool keeps its database (and its real
/// tables) after an unfinished TempConn: cleanup drops, it never closes.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_memory_pool_survives_an_unfinished_temp_conn() {
    let pool = Pool::Sqlite(
        rustango::sql::sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap(),
    );
    rustango::testkit::matrix::fresh_table::<Item>(&pool).await;
    Item::bulk_insert(&[item(1, "a")], &pool).await.unwrap();
    let mut t = open(&pool).await;
    t.create::<TmpRow>().await.unwrap();
    drop(t);
    assert_eq!(item_ids(&pool).await, vec![1], "the database was lost");
    assert!(!temp_table_left(&pool).await);
}

/// One round trip through a database-mode tenant's `DatabaseConn`; the
/// connection `finish` gives back is clean, so the table can be made again.
#[cfg(feature = "tenancy")]
async fn database_tenant_round_trip<DB: rustango::sql::sqlx::Database>(
    pools: rustango::tenancy::DatabasePools<DB>,
    kind: rustango::core::tenant::BackendKind,
    url: &str,
) where
    Pool: From<rustango::sql::sqlx::Pool<DB>>,
    rustango::tenancy::DatabaseConn<DB>: rustango::sql::TempHost,
{
    let org = rustango::testkit::org_with(|o| {
        o.slug = "ttri".to_owned();
        o.backend_kind = kind;
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.database_url = Some(url.to_owned());
    });
    let mut conn = pools.acquire(&org).await.unwrap();
    for _ in 0..2 {
        let mut t = TempConn::open(conn).await.unwrap();
        t.create::<TmpRow>().await.unwrap();
        TmpRow::bulk_insert_on(&[row(1, "a", 1), row(2, "b", 1)], &mut t)
            .await
            .unwrap();
        assert_eq!(QuerySet::<TmpRow>::new().count_on(&mut t).await.unwrap(), 2);
        conn = t.finish().await.unwrap();
    }
}

#[cfg(all(feature = "tenancy", feature = "sqlite"))]
#[tokio::test]
async fn sqlite_database_tenant_holds_temp_tables() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    let pools = rustango::tenancy::DatabasePools::<rustango::sql::sqlx::Sqlite>::new(
        rustango::core::tenant::BackendKind::Sqlite,
    );
    database_tenant_round_trip(pools, rustango::core::tenant::BackendKind::Sqlite, &url).await;
}

#[cfg(all(feature = "tenancy", feature = "mysql"))]
#[tokio::test]
async fn mysql_database_tenant_holds_temp_tables() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::MySql.admin_url("mysql_database_tenant_holds_temp_tables") else {
        return;
    };
    let db = scratch_db::ScratchDb::create(&admin, "rgo_ttri_db").await;
    let pools = rustango::tenancy::DatabasePools::<rustango::sql::sqlx::MySql>::new(
        rustango::core::tenant::BackendKind::MySql,
    );
    database_tenant_round_trip(pools, rustango::core::tenant::BackendKind::MySql, db.url()).await;
}

#[cfg(all(feature = "tenancy", feature = "postgres"))]
#[tokio::test]
async fn pg_database_tenant_holds_temp_tables() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::Postgres.admin_url("pg_database_tenant_holds_temp_tables") else {
        return;
    };
    let db = scratch_db::ScratchDb::create(&admin, "rgo_ttri_db").await;
    let pools = rustango::tenancy::DatabasePools::<rustango::sql::sqlx::Postgres>::new(
        rustango::core::tenant::BackendKind::Postgres,
    );
    database_tenant_round_trip(
        pools,
        rustango::core::tenant::BackendKind::Postgres,
        db.url(),
    )
    .await;
}

/// Schema mode: with per-tenant logins, the tenant role may not create
/// temp tables (schema tenancy revokes TEMPORARY), and says why; with the
/// shared login it works on the tenant's own pool.
#[cfg(all(feature = "tenancy", feature = "postgres"))]
#[tokio::test]
async fn pg_schema_tenants_with_and_without_roles() {
    use rustango::core::Column as _;
    use rustango::sql::sqlx::{self, PgPool};
    use rustango::tenancy::{Org, TenantPools, TenantPoolsConfig};
    use rustango::testkit::matrix::Backend;

    let Some(admin) = Backend::Postgres.admin_url("pg_schema_tenants_with_and_without_roles")
    else {
        return;
    };
    let db = scratch_db::ScratchDb::create(&admin, "rgo_ttri_schema").await;
    let raw = PgPool::connect(db.url()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pools = |roles: bool| {
        TenantPools::new(raw.clone())
            .config(TenantPoolsConfig {
                schema_tenant_roles: roles,
                ..TenantPoolsConfig::default()
            })
            .tenant_role_secret(rustango::auth::signed_cookie::SessionSecret::from_bytes(
                vec![42; 32],
            ))
    };
    let run = |pools: TenantPools<sqlx::Postgres>, args: Vec<&'static str>| {
        let (url, path) = (db.url().to_owned(), dir.path().to_owned());
        async move {
            let mut buf: Vec<u8> = Vec::new();
            rustango::tenancy::manage::run_with_writer(
                &pools,
                &url,
                &path,
                rustango::testkit::routed_args(&args),
                &mut buf,
            )
            .await
            .unwrap();
        }
    };
    run(pools(true), vec!["migrate-registry"]).await;
    let mut orgs = Vec::new();
    for slug in ["ttria", "ttrib"] {
        let roles = pools(slug == "ttria");
        run(
            roles,
            vec![
                "create-tenant",
                slug,
                "--mode",
                "schema",
                "--schema-name",
                slug,
            ],
        )
        .await;
        let org = Org::objects()
            .where_(Org::slug.eq(slug))
            .fetch_on(&raw)
            .await
            .unwrap()
            .remove(0);
        orgs.push(org);
    }

    let with_roles = Pool::from(pools(true).scoped_pool(&orgs[0]).await.unwrap());
    let mut t = open(&with_roles).await;
    let e = temp_error(t.create::<TmpRow>().await);
    assert!(
        matches!(
            e,
            TempTableError::NotPermitted {
                table: "tmp_ttri_row",
                ..
            }
        ),
        "{e:?}"
    );
    drop(t);

    let shared = Pool::from(pools(false).scoped_pool(&orgs[1]).await.unwrap());
    let mut t = open(&shared).await;
    t.create::<TmpRow>().await.unwrap();
    TmpRow::bulk_insert_on(&[row(1, "a", 1)], &mut t)
        .await
        .unwrap();
    assert_eq!(QuerySet::<TmpRow>::new().count_on(&mut t).await.unwrap(), 1);
    t.finish().await.unwrap();
    with_roles.close().await;
    shared.close().await;
    raw.close().await;
}
