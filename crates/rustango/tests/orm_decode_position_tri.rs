//! Typed fetches decode the model's columns by position. These read
//! same-typed columns with distinct values, so a wrong index shows: a table
//! whose physical order differs from the fields (and gains a column in the
//! middle), `select_related`, set operations, DISTINCT ON, a reordered
//! projection, and column types that do not match the fields.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::SelectQuery;
use rustango::prelude::*;
use rustango::sql::{DialectKind, ForeignKey, Pool};
use rustango::{tri_dialect_test, Model};

/// Declared `a, b, c`; the table is created `c, b, a`.
#[derive(Model, Debug, Clone, PartialEq)]
#[rustango(table = "odp_swap", app = "odp")]
pub struct Swap {
    #[rustango(primary_key)]
    pub id: i64,
    pub a: i64,
    pub b: i64,
    pub c: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "odp_parent", app = "odp")]
pub struct Parent {
    #[rustango(primary_key)]
    pub id: i64,
    pub x: i64,
    pub y: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "odp_child", app = "odp")]
pub struct Child {
    #[rustango(primary_key)]
    pub id: i64,
    pub p: i64,
    pub parent: ForeignKey<Parent>,
    pub q: i64,
}

/// Its table stores `n` as text.
#[derive(Model, Debug, Clone)]
#[rustango(table = "odp_text", app = "odp")]
pub struct Texty {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: i64,
}

/// Its table stores `n` as text too, but only NULLs.
#[derive(Model, Debug, Clone)]
#[rustango(table = "odp_text_null", app = "odp")]
pub struct TextyNull {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: Option<i64>,
}

async fn raw(pool: &Pool, sql: &str) {
    rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn int(pool: &Pool) -> &'static str {
    match pool.dialect().kind() {
        DialectKind::Sqlite => "INTEGER",
        _ => "BIGINT",
    }
}

fn text(pool: &Pool) -> &'static str {
    match pool.dialect().kind() {
        DialectKind::Mysql => "VARCHAR(20)",
        _ => "TEXT",
    }
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in ["odp_swap", "odp_child", "odp_text", "odp_text_null"] {
        drop_table(pool, t).await;
    }
    let int = int(pool);
    raw(
        pool,
        &format!("CREATE TABLE odp_swap (id {int} PRIMARY KEY, c {int} NOT NULL, b {int} NOT NULL, a {int} NOT NULL)"),
    )
    .await;
    fresh_table::<Parent>(pool).await;
    fresh_table::<Child>(pool).await;
    let text = text(pool);
    raw(
        pool,
        &format!("CREATE TABLE odp_text (id {int} PRIMARY KEY, n {text})"),
    )
    .await;
    raw(
        pool,
        &format!("CREATE TABLE odp_text_null (id {int} PRIMARY KEY, n {text})"),
    )
    .await;
}

fn swap(id: i64) -> Swap {
    Swap {
        id,
        a: id * 10 + 1,
        b: id * 10 + 2,
        c: id * 10 + 3,
    }
}

async fn seed_swaps(pool: &Pool) {
    for id in 1..=3 {
        swap(id).insert(pool).await.expect("insert");
    }
}

async fn swaps(pool: &Pool) -> Vec<Swap> {
    Swap::objects()
        .order_by(Swap::id.asc())
        .fetch(pool)
        .await
        .expect("fetch")
}

/// The fields follow the SELECT list, not the table's physical order, also
/// after a column is added in the middle (MySQL `AFTER`) while running.
async fn physical_order_does_not_matter(pool: &Pool) {
    seed_swaps(pool).await;
    let want: Vec<Swap> = (1..=3).map(swap).collect();
    assert_eq!(swaps(pool).await, want);
    let after = match pool.dialect().kind() {
        DialectKind::Mysql => " AFTER id",
        _ => "",
    };
    raw(
        pool,
        &format!("ALTER TABLE odp_swap ADD COLUMN extra {}{after}", int(pool)),
    )
    .await;
    raw(pool, "UPDATE odp_swap SET extra = 99").await;
    assert_eq!(swaps(pool).await, want);
    let one = Swap::objects()
        .where_(Swap::id.eq(2))
        .first(pool)
        .await
        .expect("first");
    assert_eq!(one, Some(swap(2)));
}

/// Joined parent columns come after the child's; both decode right.
async fn select_related_reads_both_models(pool: &Pool) {
    for id in 1..=2 {
        Parent {
            id,
            x: id * 100 + 1,
            y: id * 100 + 2,
        }
        .insert(pool)
        .await
        .expect("parent");
    }
    for (id, parent) in [(1, 2), (2, 1)] {
        Child {
            id,
            p: id * 10 + 1,
            parent: ForeignKey::new(parent),
            q: id * 10 + 2,
        }
        .insert(pool)
        .await
        .expect("child");
    }
    let rows = Child::objects()
        .select_related("parent")
        .order_by(Child::id.asc())
        .fetch(pool)
        .await
        .expect("fetch");
    let got: Vec<_> = rows
        .iter()
        .map(|c| {
            let p = c.parent.value().expect("parent loaded");
            (c.id, c.p, c.q, p.id, p.x, p.y)
        })
        .collect();
    assert_eq!(got, [(1, 11, 12, 2, 201, 202), (2, 21, 22, 1, 101, 102)]);
}

/// Set operations and DISTINCT ON (a window wrapper off PG) decode right.
async fn wrapped_selects_decode_right(pool: &Pool) {
    seed_swaps(pool).await;
    let mut rows = Swap::objects()
        .where_(Swap::id.eq(1))
        .union(Swap::objects().where_(Swap::id.eq(3)))
        .fetch(pool)
        .await
        .expect("union");
    rows.sort_by_key(|s| s.id);
    assert_eq!(rows, [swap(1), swap(3)]);
    let rows = Swap::objects()
        .distinct_on(&["id"])
        .order_by(Swap::id.asc())
        .fetch(pool)
        .await
        .expect("distinct on");
    assert_eq!(rows, (1..=3).map(swap).collect::<Vec<_>>());
}

/// A projection in another order than the fields decodes by name.
async fn reordered_projection_reads_by_name(pool: &Pool) {
    seed_swaps(pool).await;
    let mut q = SelectQuery::new(Swap::SCHEMA);
    q.projection = Some(Swap::SCHEMA.fields.iter().rev().map(|f| f.column).collect());
    q.order_by = Swap::objects()
        .order_by(Swap::id.asc())
        .compile()
        .expect("order")
        .order_by;
    let rows: Vec<Swap> = rustango::sql::select_rows_pool_with_related(&q, pool)
        .await
        .expect("fetch");
    assert_eq!(rows, (1..=3).map(swap).collect::<Vec<_>>());
}

/// A column whose type does not take the field fails like a by-name read,
/// and names the column; an all-NULL one still reads as `None`. Eight bytes
/// of text would decode as an i64 without the type check.
async fn mismatched_column_types(pool: &Pool) {
    raw(pool, "INSERT INTO odp_text (id, n) VALUES (1, 'abcdefgh')").await;
    let err = Texty::objects()
        .fetch(pool)
        .await
        .expect_err("text is not i64");
    let msg = err.to_string();
    assert!(msg.contains("\"n\""), "{msg}");
    raw(pool, "INSERT INTO odp_text_null (id, n) VALUES (1, NULL)").await;
    let rows = TextyNull::objects().fetch(pool).await.expect("NULL reads");
    assert_eq!(
        rows.iter().map(|r| (r.id, r.n)).collect::<Vec<_>>(),
        [(1, None)]
    );
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        physical_order_does_not_matter,
        select_related_reads_both_models,
        wrapped_selects_decode_right,
        reordered_projection_reads_by_name,
        mismatched_column_types,
    ],
}
