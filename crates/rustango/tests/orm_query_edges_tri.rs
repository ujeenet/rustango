//! ORM edges on every backend: FK `get` under `on`, join alias clashes, long
//! `select_related` chains, `in_bulk_on` past the bind cap, soft / generic
//! prefetch through a renamed column, ISO weeks and `f32` in JSON, and the
//! model shortcuts on small or renamed keys and past the bind cap.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::{DateTime, NaiveDate, TimeZone as _, Utc};
use rustango::core::aggregates::sum;
use rustango::core::{
    joins::aliased, AggregateExpr, Expr, Filter, Join, Op, QueryError, SqlValue, TypedExpr,
    WhereExpr, F,
};
use rustango::orm::contenttypes::ContentType;
use rustango::orm::{audit, contenttypes};
use rustango::prelude::*;
use rustango::query::{DateKind, DateTimeKind, QuerySet};
use rustango::sql::{sqlx, Auto, DialectKind, ExecError, ForeignKey, Pool};
use rustango::{sql, tri_dialect_test, Model};
use serde_json::json;
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::task;

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_country", app = "oqe")]
pub struct Country {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(unique)]
    pub num: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_city", app = "oqe")]
pub struct City {
    #[rustango(primary_key)]
    pub id: i64,
    pub country: ForeignKey<Country, i64, rustango::col!(Country::num)>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_leaf", app = "oqe")]
pub struct Leaf {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub label: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_mid", app = "oqe")]
pub struct Mid {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(related_name = "+")]
    pub second_hop_relation_one: ForeignKey<Leaf>,
    #[rustango(related_name = "+")]
    pub second_hop_relation_two: ForeignKey<Leaf>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_top", app = "oqe")]
pub struct Top {
    #[rustango(primary_key)]
    pub id: i64,
    pub the_middle_relation_with_a_much_longer_field_name: ForeignKey<Mid>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_bucket", app = "oqe")]
pub struct Bucket {
    #[rustango(primary_key)]
    pub id: i64,
}

/// Holds a bucket: deleting it is refused.
#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_bucket_ref", app = "oqe")]
pub struct BucketRef {
    #[rustango(primary_key)]
    pub id: i64,
    pub bucket: ForeignKey<Bucket>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_day", app = "oqe")]
pub struct Day {
    #[rustango(primary_key)]
    pub id: i64,
    pub d: NaiveDate,
    pub at: DateTime<Utc>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_gauge", app = "oqe", audit(track = "ratio"))]
pub struct Gauge {
    #[rustango(primary_key)]
    pub id: i64,
    pub ratio: f32,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_owner", app = "oqe")]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_pet", app = "oqe")]
pub struct Pet {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(column = "owner_ref")]
    pub owner: ForeignKey<Owner>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_note", app = "oqe")]
#[rustango(generic_fk(name = "target", ct_column = "ct_ref", pk_column = "obj_ref"))]
pub struct Note {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(column = "ct_ref")]
    pub ct_id: i64,
    #[rustango(column = "obj_ref")]
    pub object_pk: i64,
}

fn shown_only() -> WhereExpr {
    WhereExpr::Predicate(Filter::new("shown", Op::Eq, SqlValue::Bool(true)))
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_doc", app = "oqe", global_scope(name = "shown", apply = shown_only))]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: i64,
    pub shown: bool,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_remark", app = "oqe", global_scope(name = "shown", apply = shown_only))]
#[rustango(generic_fk(name = "target", ct_column = "ct_id", pk_column = "object_pk"))]
pub struct Remark {
    #[rustango(primary_key)]
    pub id: i64,
    pub ct_id: i64,
    pub object_pk: i64,
    pub shown: bool,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_token", app = "oqe")]
pub struct Token {
    #[rustango(primary_key)]
    pub id: uuid::Uuid,
    #[rustango(max_length = 20)]
    pub label: Option<String>,
    pub rank: i32,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_item", app = "oqe")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub category: String,
    #[rustango(max_length = 40)]
    pub title: String,
    #[rustango(max_length = 20)]
    pub middle: Option<String>,
    #[rustango(max_length = 40)]
    pub out: Option<String>,
    pub score: f64,
    pub created_at: DateTime<Utc>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_ev", app = "oqe")]
pub struct Ev {
    #[rustango(primary_key)]
    pub id: i64,
    pub at: Option<DateTime<Utc>>,
    pub d: Option<NaiveDate>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_small", app = "oqe")]
pub struct Small {
    #[rustango(primary_key)]
    pub id: Auto<i32>,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_renamed", app = "oqe")]
pub struct Renamed {
    #[rustango(primary_key, column = "renamed_id")]
    pub id: Auto<i64>,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_code", app = "oqe")]
pub struct Code {
    #[rustango(primary_key, max_length = 20)]
    pub code: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_faded", app = "oqe")]
pub struct Faded {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub label: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "oqe_basket",
    app = "oqe",
    m2m(
        name = "items",
        to = "oqe_item",
        through = "oqe_basket_item",
        src = "basket_id",
        dst = "item_id"
    ),
    m2m(
        name = "parts",
        to = "oqe_part",
        through = "oqe_basket_part",
        src = "basket_id",
        dst = "part_id"
    )
)]
pub struct Basket {
    #[rustango(primary_key)]
    pub id: i64,
}

/// Another app's table, of which this one declares the key only.
#[derive(Model, Debug, Clone)]
#[rustango(table = "oqe_part", app = "oqe", managed = false)]
pub struct Part {
    #[rustango(primary_key)]
    pub id: i64,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in [
        City::SCHEMA,
        Top::SCHEMA,
        Mid::SCHEMA,
        Pet::SCHEMA,
        BucketRef::SCHEMA,
    ] {
        drop_table(pool, t.table).await;
    }
    fresh_table::<Country>(pool).await;
    fresh_table::<City>(pool).await;
    fresh_table::<Leaf>(pool).await;
    fresh_table::<Mid>(pool).await;
    fresh_table::<Top>(pool).await;
    fresh_table::<Bucket>(pool).await;
    fresh_table::<BucketRef>(pool).await;
    fresh_table::<Owner>(pool).await;
    fresh_table::<Pet>(pool).await;
    fresh_table::<Note>(pool).await;
    fresh_table::<Day>(pool).await;
    fresh_table::<Gauge>(pool).await;
    fresh_table::<Token>(pool).await;
    fresh_table::<Doc>(pool).await;
    fresh_table::<Remark>(pool).await;
    fresh_table::<Item>(pool).await;
    fresh_table::<Small>(pool).await;
    fresh_table::<Ev>(pool).await;
    fresh_table::<Renamed>(pool).await;
    fresh_table::<Code>(pool).await;
    fresh_table::<Faded>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
}

/// A read naming a dropped column fails; SQLite no longer returns its name as the value.
async fn a_dropped_column_is_an_error(pool: &Pool) {
    Faded {
        id: 1,
        label: "kept".into(),
    }
    .insert(pool)
    .await
    .expect("insert");
    let d = pool.dialect();
    let sql = format!(
        "ALTER TABLE {} DROP COLUMN {}",
        d.quote_ident("oqe_faded"),
        d.quote_ident("label")
    );
    sql::raw_execute_pool(&sql, Vec::new(), pool)
        .await
        .expect("drop column");
    let got = Faded::objects().fetch(pool).await;
    assert!(got.is_err(), "read a dropped column: {got:?}");
    let got = Faded::objects().filter("label", "label").count(pool).await;
    assert!(got.is_err(), "filtered on a dropped column: {got:?}");
    let got = Faded::objects()
        .order_by(&[("label", false)])
        .fetch(pool)
        .await;
    assert!(got.is_err(), "ordered by a dropped column: {got:?}");
}

/// `get` loads the parent by the `on` column, not by a PK equal to the key.
async fn fk_get_follows_the_on_column(pool: &Pool) {
    for (id, num) in [(1, 100), (100, 7)] {
        Country { id, num }.insert(pool).await.expect("country");
    }
    City {
        id: 1,
        country: ForeignKey::new(100),
    }
    .insert(pool)
    .await
    .expect("city");
    let mut city = City::objects().fetch(pool).await.expect("fetch").remove(0);
    let parent = city.country.get_on(pool).await.expect("get");
    assert_eq!(parent.id, 1, "loaded by num = 100, not id = 100");
}

/// An ad-hoc join may not take the alias a relation filter needs.
async fn ad_hoc_alias_clashing_a_relation_filter(pool: &Pool) {
    let _ = pool;
    let compiled = City::objects()
        .filter("country__num", 100_i64)
        .join(Join::left(
            Leaf::SCHEMA,
            "country",
            WhereExpr::ExprCompare {
                lhs: aliased("country", "id"),
                op: Op::Eq,
                rhs: aliased("oqe_city", "id"),
            },
        ))
        .compile();
    assert!(
        matches!(compiled, Err(QueryError::DuplicateJoinAlias { ref alias, .. }) if alias == "country"),
        "{compiled:?}"
    );
}

/// A filter through a relation takes a value of any integer width, refuses
/// another type, and matches text against a number, as a plain one does.
async fn a_related_filter_checks_its_value(pool: &Pool) {
    let country = Country { id: 1, num: 100 };
    country.insert(pool).await.expect("country");
    let city = City {
        id: 1,
        country: ForeignKey::new(100),
    };
    city.insert(pool).await.expect("city");
    for cities in [
        City::objects().filter("country__num", 100_i32),
        City::objects().filter("country__num__icontains", "10"),
    ] {
        assert_eq!(cities.count(pool).await.expect("cities"), 1);
    }
    let text = Country::objects().filter("num__icontains", "10");
    assert_eq!(text.count(pool).await.expect("countries"), 1);
    let wrong = City::objects().filter("country__num", "100").fetch(pool);
    let wrong = wrong.await;
    assert!(
        matches!(
            wrong,
            Err(ExecError::Query(QueryError::TypeMismatch { .. }))
        ),
        "{wrong:?}"
    );
}

/// An ad-hoc join equal to the relation join, either side order, is reused.
async fn ad_hoc_join_equal_to_the_relation_join(pool: &Pool) {
    for (id, num) in [(1, 100), (2, 200)] {
        Country { id, num }.insert(pool).await.expect("country");
    }
    for (id, num) in [(1, 100), (2, 200)] {
        City {
            id,
            country: ForeignKey::new(num),
        }
        .insert(pool)
        .await
        .expect("city");
    }
    let (city, country) = (aliased("oqe_city", "country"), aliased("country", "num"));
    for (lhs, rhs) in [(city.clone(), country.clone()), (country, city)] {
        let rows: Vec<City> = City::objects()
            .filter("country__num", 200_i64)
            .join(Join::left(
                Country::SCHEMA,
                "country",
                WhereExpr::ExprCompare {
                    lhs,
                    op: Op::Eq,
                    rhs,
                },
            ))
            .fetch(pool)
            .await
            .expect("the same join is reused");
        assert_eq!(rows.iter().map(|c| c.id).collect::<Vec<_>>(), [2]);
    }
}

/// Two chains whose aliases share 63 bytes: PG would cut both to one name.
async fn long_select_related_chains(pool: &Pool) {
    for (id, label) in [(1, "one"), (2, "two")] {
        Leaf {
            id,
            label: label.into(),
        }
        .insert(pool)
        .await
        .expect("leaf");
    }
    Mid {
        id: 1,
        second_hop_relation_one: ForeignKey::new(1),
        second_hop_relation_two: ForeignKey::new(2),
    }
    .insert(pool)
    .await
    .expect("mid");
    Top {
        id: 1,
        the_middle_relation_with_a_much_longer_field_name: ForeignKey::new(1),
    }
    .insert(pool)
    .await
    .expect("top");
    let rows: Vec<Top> = Top::objects()
        .select_related(
            "the_middle_relation_with_a_much_longer_field_name__second_hop_relation_one",
        )
        .select_related(
            "the_middle_relation_with_a_much_longer_field_name__second_hop_relation_two",
        )
        .filter(
            "the_middle_relation_with_a_much_longer_field_name__second_hop_relation_two__label",
            "two",
        )
        .fetch(pool)
        .await
        .expect("two long chains");
    let mid = rows[0]
        .the_middle_relation_with_a_much_longer_field_name
        .value()
        .expect("mid loaded");
    let label = |fk: &ForeignKey<Leaf>| fk.value().map(|l| l.label.clone());
    assert_eq!(label(&mid.second_hop_relation_one).as_deref(), Some("one"));
    assert_eq!(label(&mid.second_hop_relation_two).as_deref(), Some("two"));
}

/// `in_bulk_on` sends a list past the bind cap as one bind on every backend
/// (a PG array, a JSON array on MySQL and SQLite).
async fn in_bulk_on_past_the_bind_cap(pool: &Pool) {
    for id in [1, 2] {
        Bucket { id }.insert(pool).await.expect("bucket");
    }
    let mut conn = pool.acquire().await.expect("conn");
    let small = Bucket::objects()
        .in_bulk_on(Bucket::id, [1_i64, 2], |b| b.id, &mut conn)
        .await
        .expect("small in_bulk_on");
    assert_eq!(small.len(), 2);
    let got = Bucket::objects()
        .in_bulk_on(Bucket::id, 0..70_000_i64, |b| b.id, &mut conn)
        .await;
    assert_eq!(got.expect("one list bind").len(), 2);
}

/// Repeated keys that only fit once deduped: a NULL keeps the list one bind
/// per key on every backend.
async fn in_bulk_on_dedupes_before_the_bind_cap(pool: &Pool) {
    Bucket { id: 1 }.insert(pool).await.expect("bucket");
    let mut ids = vec![None];
    ids.extend(std::iter::repeat_n(Some(1_i64), 70_000));
    let mut conn = pool.acquire().await.expect("conn");
    let got = Bucket::objects()
        .in_bulk_on(Bucket::id, ids, |b| Some(b.id), &mut conn)
        .await
        .expect("two distinct keys fit");
    assert_eq!(got.keys().collect::<Vec<_>>(), [&Some(1)]);
}

/// `prefetch_soft` takes the FK's column, which may differ from its field.
async fn prefetch_soft_by_a_renamed_column(pool: &Pool) {
    Owner { id: 1 }.insert(pool).await.expect("owner");
    Pet {
        id: 1,
        owner: ForeignKey::new(1),
    }
    .insert(pool)
    .await
    .expect("pet");
    let grouped =
        contenttypes::prefetch_soft::<Pet, _>(pool, &[1], "owner_ref", |p| *p.owner.key())
            .await
            .expect("prefetch_soft by column");
    assert_eq!(grouped.get(&1).map(Vec::len), Some(1));
}

/// An integer list against a text column matches the stored text on MySQL
/// and SQLite, as `label IN (10)` does there; PG has no `text = bigint`.
async fn int_list_against_a_text_column(pool: &Pool) {
    for (label, rank) in [("10", 1), ("x", 2), ("11", 3)] {
        Token {
            id: uuid::Uuid::new_v4(),
            label: Some(label.into()),
            rank,
        }
        .insert(pool)
        .await
        .expect("token");
    }
    let ranks = |op: Op| async move {
        let list = SqlValue::List(vec![SqlValue::I64(10), SqlValue::I64(11)]);
        let got = Token::objects()
            .filter_op("label", op, list)
            .fetch(pool)
            .await;
        got.map(|rows| {
            let mut r: Vec<i32> = rows.iter().map(|t| t.rank).collect();
            r.sort_unstable();
            r
        })
    };
    if pool.dialect().kind() == DialectKind::Postgres {
        assert!(ranks(Op::In).await.is_err(), "PG compares text to bigint");
        return;
    }
    assert_eq!(ranks(Op::In).await.expect("in"), [1, 3]);
    assert_eq!(ranks(Op::NotIn).await.expect("not in"), [2]);
}

/// `IN` lists match the same rows on every backend, NULLs included; nearby
/// list lengths share one statement.
async fn in_lists_match_alike_and_share_a_statement(pool: &Pool) {
    let ids: Vec<uuid::Uuid> = (0..4).map(|_| uuid::Uuid::new_v4()).collect();
    for (i, id) in ids.iter().enumerate() {
        let label = (i != 3).then(|| format!("t{i}"));
        Token {
            id: *id,
            label,
            rank: i as i32,
        }
        .insert(pool)
        .await
        .expect("token");
    }
    let count = |col: &'static str, op: Op, list: Vec<SqlValue>| {
        Token::objects().filter_op(col, op, SqlValue::List(list))
    };
    let uuids = |xs: &[usize]| {
        xs.iter()
            .map(|&i| SqlValue::Uuid(ids[i]))
            .collect::<Vec<_>>()
    };
    let strs = |xs: &[&str]| {
        xs.iter()
            .map(|s| SqlValue::String((*s).into()))
            .collect::<Vec<_>>()
    };
    let n = |qs: QuerySet<Token>| async move { qs.fetch(pool).await.expect("fetch").len() };
    assert_eq!(n(count("id", Op::In, uuids(&[0, 2]))).await, 2);
    assert_eq!(n(count("id", Op::NotIn, uuids(&[0]))).await, 3);
    assert_eq!(
        n(count(
            "rank",
            Op::In,
            vec![SqlValue::I32(1), SqlValue::I32(3)]
        ))
        .await,
        2
    );
    assert_eq!(
        n(count(
            "rank",
            Op::In,
            vec![SqlValue::I64(1), SqlValue::I64(9)]
        ))
        .await,
        1
    );
    assert_eq!(
        n(count("label", Op::In, strs(&["t0", "t1", "zz"]))).await,
        2
    );
    // NOT IN over a NULL row or a NULL element matches nothing for that row.
    assert_eq!(n(count("label", Op::NotIn, strs(&["t0"]))).await, 2);
    let with_null = vec![SqlValue::String("t0".into()), SqlValue::Null];
    assert_eq!(n(count("label", Op::NotIn, with_null)).await, 0);

    let sql = |len: usize| {
        let q = count("id", Op::In, uuids(&(0..len).collect::<Vec<_>>()))
            .compile()
            .expect("compile");
        pool.dialect().compile_select(&q).expect("sql")
    };
    // SQLite binds a UUID as a BLOB, which no JSON list holds: one bind each.
    let (two, four) = (sql(2), sql(4));
    // MySQL pads a short list; the other forms are one bind.
    let is_mysql = pool.dialect().kind() == DialectKind::Mysql;
    if pool.dialect().kind() == DialectKind::Sqlite {
        assert_eq!(four.params().len(), 4);
    } else {
        assert_eq!(two.sql, four.sql);
        assert_eq!(four.params().len(), if is_mysql { 4 } else { 1 });
    }
    let ranks = |len: i32| {
        let q = count("rank", Op::NotIn, (0..len).map(SqlValue::I32).collect())
            .compile()
            .expect("compile");
        pool.dialect().compile_select(&q).expect("sql")
    };
    let (two, four) = (ranks(2), ranks(4));
    assert_eq!(two.sql, four.sql);
    assert_eq!(four.params().len(), if is_mysql { 4 } else { 1 });

    // Bools bind as one list too, and match as stored.
    for (id, shown) in [(1, true), (2, false), (3, true)] {
        Doc { id, shown }.insert(pool).await.expect("doc");
    }
    let docs = |list: Vec<bool>, op: Op| async move {
        let list = list.into_iter().map(SqlValue::Bool).collect();
        let mut ids: Vec<i64> = Doc::objects()
            .without_global_scopes()
            .filter_op("shown", op, SqlValue::List(list))
            .fetch(pool)
            .await
            .expect("docs")
            .iter()
            .map(|d| d.id)
            .collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(docs(vec![true], Op::In).await, [1, 3]);
    assert_eq!(docs(vec![false, false], Op::In).await, [2]);
    assert_eq!(docs(vec![true], Op::NotIn).await, [2]);
}

/// A list matches the same rows whether it is short, padded or long: MySQL
/// writes the last as JSON. Repeats of the last value make it long.
async fn a_long_in_list_matches_like_a_short_one(pool: &Pool) {
    let labels = [
        "abc", "ABC", "\u{e1}bc", "abc ", "\u{df}", "ss", "q\"\\x", "", "10", "010",
    ];
    for (rank, label) in (0..).zip(labels.map(Some).into_iter().chain([None])) {
        Token {
            id: uuid::Uuid::from_u128(rank as u128 + 1),
            label: label.map(Into::into),
            rank,
        }
        .insert(pool)
        .await
        .expect("token");
    }
    let ranks = |col: &'static str, op: Op, mut list: Vec<SqlValue>, len: usize| async move {
        let last = list.last().expect("a value").clone();
        list.resize(len.max(list.len()), last);
        Token::objects()
            .filter_op(col, op, SqlValue::List(list))
            .order_by(&[("rank", false)])
            .fetch(pool)
            .await
            .map(|rows| rows.iter().map(|t| t.rank).collect::<Vec<_>>())
    };
    let text = |s: &str| SqlValue::String(s.into());
    let mut lists: Vec<(&'static str, Vec<SqlValue>)> = labels
        .iter()
        .flat_map(|l| {
            [
                ("label", vec![text(l)]),
                ("label", vec![text(l), text("zz")]),
            ]
        })
        .collect();
    lists.push(("rank", vec![SqlValue::I32(1), SqlValue::I32(7)]));
    lists.push(("rank", vec![SqlValue::I64(3)]));
    lists.push(("id", vec![SqlValue::Uuid(uuid::Uuid::from_u128(2))]));
    if pool.dialect().kind() != DialectKind::Postgres {
        lists.push(("label", vec![SqlValue::I64(10), SqlValue::I64(99)]));
        lists.push(("rank", vec![text("1"), text("07")]));
    }
    for (col, list) in lists {
        for op in [Op::In, Op::NotIn] {
            let short = ranks(col, op, list.clone(), 1).await.expect("short");
            for len in [3, 128, 300] {
                let long = ranks(col, op, list.clone(), len).await.expect("long");
                assert_eq!(short, long, "{col} {op:?} {list:?} at {len}");
            }
        }
    }
}

/// An integer sum past `i64` fails; MySQL returned the largest `i64`.
async fn a_sum_past_i64_is_an_error(pool: &Pool) {
    for (id, num) in [(1, i64::MAX), (2, -1), (3, 1), (4, 5)] {
        Country { id, num }.insert(pool).await.expect("country");
    }
    let up_to = |id: i64| Country::objects().filter_op("id", Op::Lte, id);
    let total = |id: i64| async move { up_to(id).sum::<i64>("num", pool).await };
    assert_eq!(total(2).await.expect("fits"), Some(i64::MAX - 1));
    assert_eq!(total(3).await.expect("the largest i64"), Some(i64::MAX));
    assert_eq!(total(0).await.expect("no rows"), None);
    let over = total(4).await;
    assert!(over.is_err(), "{over:?}");

    // The same rows one by one, then in HAVING and under a filter.
    let grouped = |id: i64| {
        up_to(id)
            .aggregate()
            .annotate("total", sum("num").into())
            .group_by("id")
    };
    let rows = grouped(4).fetch(pool).await.expect("one row a group");
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().any(|r| r["total"] == SqlValue::I64(i64::MAX)));
    let having = up_to(4)
        .aggregate()
        .annotate("total", sum("num").into())
        .filter("total", Op::Gt, 0_i64)
        .fetch(pool)
        .await;
    assert!(having.is_err(), "{having:?}");
    let filtered = up_to(4)
        .aggregate()
        .annotate("total", sum("num").filter(Country::id.ne(2)).into())
        .fetch(pool)
        .await;
    assert!(filtered.is_err(), "{filtered:?}");
}

/// Reverse generic prefetch groups by the PK column's row key.
async fn prefetch_reverse_generic_by_a_renamed_column(pool: &Pool) {
    contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    let ct = ContentType::for_model::<Owner>(pool)
        .await
        .unwrap()
        .expect("owner ct");
    Note {
        id: 1,
        ct_id: *ct.id.get().expect("ct id"),
        object_pk: 1,
    }
    .insert(pool)
    .await
    .expect("note");
    let grouped =
        contenttypes::prefetch_reverse_generic_for::<Owner>(pool, Note::SCHEMA, &[1], None)
            .await
            .expect("reverse generic prefetch");
    assert_eq!(grouped.get(&1).map(Vec::len), Some(1), "{grouped:?}");
}

/// Every generic-relation read applies the target's global scopes, as
/// `prefetch_generic` does: a row a `QuerySet` hides is hidden by each path.
async fn generic_reads_apply_global_scopes(pool: &Pool) {
    use rustango::orm::contenttypes::GenericForeignKey;
    contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    let ct = ContentType::for_model::<Doc>(pool)
        .await
        .unwrap()
        .expect("doc ct");
    let ct_id = *ct.id.get().expect("ct id");
    for (id, shown) in [(1, true), (2, false)] {
        Doc { id, shown }.insert(pool).await.expect("doc");
        Remark {
            id,
            ct_id,
            object_pk: 1,
            shown,
        }
        .insert(pool)
        .await
        .expect("remark");
    }
    let get = |pk| async move {
        GenericForeignKey::new(ct_id, pk)
            .get_object(pool)
            .await
            .expect("get_object")
    };
    assert!(get(1).await.is_some());
    assert_eq!(get(2).await, None, "get_object read a scoped-out row");
    let prefetched = contenttypes::prefetch_generic::<Doc>(pool, &[(ct_id, 1), (ct_id, 2)])
        .await
        .expect("prefetch_generic");
    assert_eq!(prefetched.len(), 1);

    let ids = |rows: &[serde_json::Value]| -> Vec<i64> {
        rows.iter().filter_map(|r| r["id"].as_i64()).collect()
    };
    let reverse = contenttypes::fetch_reverse_generic(pool, Remark::SCHEMA, ct_id, 1, None)
        .await
        .expect("reverse");
    assert_eq!(ids(&reverse), [1], "{reverse:?}");
    let grouped =
        contenttypes::prefetch_reverse_generic_for::<Doc>(pool, Remark::SCHEMA, &[1], None)
            .await
            .expect("reverse prefetch");
    assert_eq!(ids(&grouped[&1]), [1], "{grouped:?}");
    let mut seen = Vec::new();
    contenttypes::for_each_row_of_ct(pool, &ct, 10, |row| {
        seen.push(row["id"].as_i64());
        Ok(())
    })
    .await
    .expect("for_each_row_of_ct");
    assert_eq!(seen, [Some(1)], "for_each_row_of_ct read a scoped-out row");
}

/// `length` counts characters, not bytes, on every backend.
async fn length_counts_characters(pool: &Pool) {
    use rustango::core::funcs;
    let texts = ["ab", "é", "漢字", "a😀b", ""];
    for text in texts {
        let token = Token {
            id: uuid::Uuid::new_v4(),
            label: Some(text.into()),
            rank: -1,
        };
        token.insert(pool).await.expect("token");
    }
    let every = Token::objects().update();
    let every = every.set_expr("rank", funcs::length(F("label")));
    every.execute(pool).await.expect("length");
    for t in Token::objects().fetch(pool).await.expect("tokens") {
        let text = t.label.unwrap();
        assert_eq!(t.rank as usize, text.chars().count(), "{text}");
    }
}

/// `__week` is the ISO 8601 week on every backend.
async fn week_is_iso(pool: &Pool) {
    let days = [
        (1, NaiveDate::from_ymd_opt(2023, 1, 1).unwrap()),
        (2, NaiveDate::from_ymd_opt(2021, 1, 3).unwrap()),
        (3, NaiveDate::from_ymd_opt(2024, 12, 30).unwrap()),
    ];
    for (id, d) in days {
        let at = Utc.from_utc_datetime(&d.and_hms_opt(12, 0, 0).unwrap());
        Day { id, d, at }.insert(pool).await.expect("day");
    }
    for (week, id) in [(52_i64, 1), (53, 2), (1, 3)] {
        for field in ["d__week", "at__week"] {
            let ids: Vec<i64> = Day::objects()
                .filter(field, week)
                .fetch(pool)
                .await
                .expect("week filter")
                .into_iter()
                .map(|d| d.id)
                .collect();
            assert_eq!(ids, [id], "{field} = {week}");
        }
    }
}

/// An `f32` reads as its own digits in JSON rows and audit changes.
async fn f32_json_is_not_widened(pool: &Pool) {
    Gauge { id: 1, ratio: 0.1 }
        .insert(pool)
        .await
        .expect("gauge");
    let select = Gauge::objects().compile().expect("compile");
    let fields: Vec<_> = Gauge::SCHEMA.scalar_fields().collect();
    let rows = sql::select_rows_as_json(&select, &fields, pool)
        .await
        .expect("json rows");
    assert_eq!(rows[0]["ratio"], json!(0.1), "{rows:?}");
    let audit = audit::fetch_for_entity(pool, Gauge::SCHEMA.table, "1")
        .await
        .expect("audit");
    assert_eq!(audit[0].changes["ratio"], json!(0.1), "{audit:?}");
}

/// Rows `(id, category, title, middle)`, one second apart, score 1.23456.
async fn items(pool: &Pool, rows: &[(i64, &str, &str, Option<&str>)]) {
    let base = Utc.with_ymd_and_hms(2026, 2, 28, 23, 30, 0).unwrap();
    for &(id, category, title, middle) in rows {
        Item {
            id,
            category: category.into(),
            title: title.into(),
            middle: middle.map(Into::into),
            out: None,
            score: 1.23456,
            created_at: base + chrono::Duration::seconds(id),
        }
        .insert(pool)
        .await
        .expect("item");
    }
}

/// A DISTINCT `values` ordered by a column outside the projection.
async fn distinct_values_ordered_by_another_column(pool: &Pool) {
    items(
        pool,
        &[
            (1, "a", "t", None),
            (2, "b", "t", None),
            (3, "a", "t", None),
        ],
    )
    .await;
    let got: Vec<String> = Item::objects()
        .distinct()
        .order_by(&[("created_at", true)])
        .values_list_flat("category")
        .fetch::<String>(pool)
        .await
        .expect("PG and MySQL want the ORDER BY column selected");
    assert_eq!(got, ["a", "b", "a"]);
}

/// A page past the last row still reports the total.
async fn page_past_the_end_keeps_its_total(pool: &Pool) {
    items(
        pool,
        &[
            (1, "a", "t", None),
            (2, "a", "t", None),
            (3, "a", "t", None),
        ],
    )
    .await;
    let page = Item::objects()
        .order_by(&[("id", false)])
        .limit(2)
        .offset(10)
        .fetch_paginated_on(pool)
        .await
        .expect("page");
    assert!(page.rows.is_empty());
    assert_eq!(page.total, 3);
    let mut conn = pool.acquire().await.expect("conn");
    let page = Item::objects()
        .limit(2)
        .offset(10)
        .fetch_paginated_on(&mut conn)
        .await
        .expect("page on a connection");
    assert_eq!(page.total, 3);
}

/// `dates()` / `datetimes()` bucket in UTC whatever the PG session zone.
async fn date_buckets_are_utc(pool: &Pool) {
    items(pool, &[(0, "a", "t", None)]).await;
    #[cfg(feature = "postgres")]
    let kyiv;
    #[cfg(feature = "postgres")]
    let pool = match pool.as_postgres() {
        // One connection, so the session zone holds for every query.
        Some(_) => {
            let url = rustango::testkit::matrix::Backend::Postgres
                .url()
                .expect("the PG arm runs on DATABASE_URL");
            let one = rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .expect("one connection");
            sqlx::query("SET TIME ZONE 'Europe/Kyiv'")
                .execute(&one)
                .await
                .expect("session zone");
            kyiv = Pool::from(one);
            &kyiv
        }
        None => pool,
    };
    let months = sql::fetch_dates_pool(Item::objects().dates("created_at", DateKind::Month), pool)
        .await
        .expect("dates");
    assert_eq!(months, [NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()]);
    let days = sql::fetch_datetimes_pool(
        Item::objects().datetimes("created_at", DateTimeKind::Day),
        pool,
    )
    .await
    .expect("datetimes");
    assert_eq!(days, [Utc.with_ymd_and_hms(2026, 2, 28, 0, 0, 0).unwrap()]);
}

/// `dates()` / `datetimes()` skip NULL values of a nullable column.
async fn date_buckets_skip_nulls(pool: &Pool) {
    let at = Utc.with_ymd_and_hms(2026, 3, 14, 9, 30, 0).unwrap();
    let d = NaiveDate::from_ymd_opt(2026, 3, 14).unwrap();
    for ev in [
        Ev {
            id: 1,
            at: Some(at),
            d: Some(d),
        },
        Ev {
            id: 2,
            at: None,
            d: None,
        },
    ] {
        ev.insert(pool).await.expect("ev");
    }
    let months = sql::fetch_dates_pool(Ev::objects().dates("at", DateKind::Month), pool)
        .await
        .expect("dates on a nullable datetime");
    assert_eq!(months, [NaiveDate::from_ymd_opt(2026, 3, 1).unwrap()]);
    let days = sql::fetch_dates_pool(Ev::objects().dates("d", DateKind::Day), pool)
        .await
        .expect("dates on a nullable date");
    assert_eq!(days, [d]);
    let hours = sql::fetch_datetimes_pool(Ev::objects().datetimes("at", DateTimeKind::Hour), pool)
        .await
        .expect("datetimes on a nullable datetime");
    assert_eq!(hours, [Utc.with_ymd_and_hms(2026, 3, 14, 9, 0, 0).unwrap()]);
}

/// PARTITION BY / ORDER BY of a window take the base table beside a join.
async fn window_columns_beside_a_join(pool: &Pool) {
    Owner { id: 1 }.insert(pool).await.expect("owner");
    for id in [1, 2] {
        Pet {
            id,
            owner: ForeignKey::new(1),
        }
        .insert(pool)
        .await
        .expect("pet");
    }
    let rows = Pet::objects()
        .join(Join::inner(
            Owner::SCHEMA,
            "owner",
            WhereExpr::ExprCompare {
                lhs: aliased("owner", "id"),
                op: Op::Eq,
                rhs: aliased("oqe_pet", "owner_ref"),
            },
        ))
        .aggregate()
        .group_by("id")
        .group_by("owner_ref")
        .annotate(
            "rn",
            rustango::core::window::row_number()
                .partition_by("owner_ref")
                .order_by(&[("id", true)])
                .into(),
        )
        .fetch(pool)
        .await
        .expect("`id` is not ambiguous");
    assert_eq!(rows.len(), 2);
}

/// `contains` / `startswith` / `endswith` and `like` match case.
async fn like_lookups_match_case(pool: &Pool) {
    items(
        pool,
        &[
            (1, "a", "Rust", None),
            (2, "a", "rust", None),
            (3, "a", "RUST", None),
            (4, "a", "a_b*?[x]", None),
        ],
    )
    .await;
    let ids = |rows: Vec<Item>| {
        let mut v: Vec<i64> = rows.iter().map(|i| i.id).collect();
        v.sort_unstable();
        v
    };
    for (lookup, value, want) in [
        ("title__contains", "Rust", vec![1]),
        ("title__startswith", "ru", vec![2]),
        ("title__endswith", "ST", vec![3]),
        ("title__contains", "*?[", vec![4]),
        ("title__contains", "_", vec![4]),
        ("title__icontains", "rust", vec![1, 2, 3]),
        ("title__like", "R%t", vec![1]),
    ] {
        let rows = Item::objects()
            .filter(lookup, value)
            .fetch(pool)
            .await
            .expect(lookup);
        assert_eq!(ids(rows), want, "{lookup} {value}");
    }
}

/// `UPDATE … SET out = expr` for row `id`, then read `out` back.
async fn set_out(pool: &Pool, id: i64, expr: Expr) -> Option<String> {
    Item::objects()
        .filter("id", id)
        .update()
        .set_expr("out", expr)
        .execute_on(pool)
        .await
        .expect("update");
    Item::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .expect("read")[0]
        .out
        .clone()
}

/// `concat` with a NULL operand is NULL on every backend.
async fn concat_with_null_is_null(pool: &Pool) {
    use rustango::core::funcs::concat;
    items(pool, &[(1, "a", "Ann", None), (2, "a", "Bo", Some("B"))]).await;
    let full = || concat([F("title").into(), " ".into(), F("middle").into()]);
    assert_eq!(set_out(pool, 1, full()).await, None);
    assert_eq!(set_out(pool, 2, full()).await.as_deref(), Some("Bo B"));
}

/// `round_to` on a float column runs on PG too.
async fn round_to_on_a_float(pool: &Pool) {
    use rustango::core::funcs::round_to;
    items(pool, &[(1, "a", "t", None)]).await;
    Item::objects()
        .update()
        .set_expr("score", round_to(F("score"), 2_i32))
        .execute_on(pool)
        .await
        .expect("round(double precision, int)");
    let score = Item::objects().fetch(pool).await.expect("read")[0].score;
    assert!((score - 1.23).abs() < 1e-9, "{score}");
}

/// `lpad` cuts a long input on the right and repeats a fill from its start.
async fn lpad_matches_pg(pool: &Pool) {
    use rustango::core::funcs::lpad;
    items(pool, &[(1, "a", "hello", None), (2, "a", "x", None)]).await;
    let pad = |len: i32, fill: &str| lpad(F("title"), len, fill.to_owned());
    assert_eq!(set_out(pool, 1, pad(3, "x")).await.as_deref(), Some("hel"));
    assert_eq!(
        set_out(pool, 2, pad(5, "ab")).await.as_deref(),
        Some("ababx")
    );
}

/// XOR counts a NULL operand as false, with two operands or more.
async fn xor_counts_null_as_false(pool: &Pool) {
    items(pool, &[(1, "a", "t", None), (2, "a", "t", Some("m"))]).await;
    let a = || Item::middle.eq(Some("m".to_owned()));
    let two: Vec<i64> = Item::objects()
        .where_(a().xor(Item::id.eq(1)))
        .fetch(pool)
        .await
        .expect("two")
        .iter()
        .map(|i| i.id)
        .collect();
    let three: Vec<i64> = Item::objects()
        .where_(a().xor(Item::id.eq(1)).xor(Item::id.eq(-1)))
        .fetch(pool)
        .await
        .expect("three")
        .iter()
        .map(|i| i.id)
        .collect();
    let mut both = [two, three];
    for v in &mut both {
        v.sort_unstable();
    }
    assert_eq!(both[0], [1, 2], "NULL xor TRUE keeps the row");
    assert_eq!(both[0], both[1]);
}

/// A field set twice keeps the last value; Postgres refuses two assignments.
async fn update_set_twice_keeps_the_last(pool: &Pool) {
    items(pool, &[(1, "a", "t", None), (2, "a", "t", None)]).await;
    Item::objects()
        .update()
        .set("score", 7.0_f64)
        .set("score", 9.0_f64)
        .execute_on(pool)
        .await
        .expect("set twice");
    Item::objects()
        .filter("id", 1_i64)
        .update()
        .set("score", 1.0_f64)
        .set_expr("score", F("score") + 2.0_f64)
        .execute_on(pool)
        .await
        .expect("set then set_expr");
    let mut scores: Vec<(i64, f64)> = Item::objects()
        .fetch(pool)
        .await
        .expect("read")
        .iter()
        .map(|i| (i.id, i.score))
        .collect();
    scores.sort_by_key(|(id, _)| *id);
    assert_eq!(scores, [(1, 11.0), (2, 9.0)]);
}

/// `chunk`, `chunk_by_id` and `each` on an `i32` key and on a renamed key.
async fn chunk_shortcuts_on_small_and_renamed_keys(pool: &Pool) {
    for n in 0..5 {
        Small { id: Auto::Unset, n }
            .insert(pool)
            .await
            .expect("small");
        Renamed { id: Auto::Unset, n }
            .insert(pool)
            .await
            .expect("renamed");
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let take = || std::mem::take(&mut *seen.lock().unwrap());
    let rows = |s: &Arc<Mutex<Vec<i64>>>| {
        let s = s.clone();
        move |batch: Vec<i64>| {
            s.lock().unwrap().extend(batch);
            async { Ok::<(), ExecError>(()) }
        }
    };
    let ns = |v: Vec<Small>| v.into_iter().map(|r| r.n).collect::<Vec<_>>();
    let rn = |v: Vec<Renamed>| v.into_iter().map(|r| r.n).collect::<Vec<_>>();
    let all = vec![0, 1, 2, 3, 4];

    let add = rows(&seen);
    Small::chunk_by_id(2, pool, |b| add(ns(b)))
        .await
        .expect("i32 chunk_by_id");
    assert_eq!(take(), all, "i32 chunk_by_id");
    let add = rows(&seen);
    Small::each(2, pool, |r| add(vec![r.n]))
        .await
        .expect("i32 each");
    assert_eq!(take(), all, "i32 each");

    let add = rows(&seen);
    Renamed::chunk(2, pool, |b| add(rn(b)))
        .await
        .expect("renamed chunk");
    assert_eq!(take(), all, "renamed chunk");
    let add = rows(&seen);
    Renamed::chunk_by_id(2, pool, |b| add(rn(b)))
        .await
        .expect("renamed chunk_by_id");
    assert_eq!(take(), all, "renamed chunk_by_id");
    let add = rows(&seen);
    Renamed::each(2, pool, |r| add(vec![r.n]))
        .await
        .expect("renamed each");
    assert_eq!(take(), all, "renamed each");
}

/// The key-list shortcuts split a list past the bind cap; PG binds one array.
async fn key_list_shortcuts_past_the_bind_cap(pool: &Pool) {
    for id in [1, 2, 3] {
        Bucket { id }.insert(pool).await.expect("bucket");
    }
    let many = || (1..=70_000_i64).collect::<Vec<_>>();
    let ids = |rows: Vec<Bucket>| {
        let mut v: Vec<i64> = rows.iter().map(|b| b.id).collect();
        v.sort_unstable();
        v
    };
    let found = Bucket::find_many(many(), pool).await.expect("find_many");
    assert_eq!(ids(found), [1, 2, 3]);
    let found = Bucket::objects()
        .in_bulk(Bucket::id, many(), |b| b.id, pool)
        .await
        .expect("in_bulk");
    assert_eq!(ids(found.into_values().collect()), [1, 2, 3]);
    let missing = Bucket::find_many_or_fail(many(), pool).await;
    assert!(
        matches!(missing, Err(ExecError::Driver(sqlx::Error::RowNotFound))),
        "{missing:?}"
    );
    let gone = Bucket::destroy(many().into_iter().filter(|id| *id != 2), pool)
        .await
        .expect("destroy");
    assert_eq!(gone, 2);
    assert_eq!(ids(Bucket::objects().fetch(pool).await.expect("left")), [2]);
}

/// Keys a collation folds together, split into two batches, still return
/// the row once: MySQL matches `ABC` to `abc`.
async fn split_key_lists_return_each_row_once(pool: &Pool) {
    Code { code: "abc".into() }
        .insert(pool)
        .await
        .expect("code");
    let keys = || {
        let mut v = vec!["abc".to_owned()];
        v.extend((0..70_000).map(|i| format!("k{i}")));
        v.push("ABC".to_owned());
        v
    };
    let found = Code::find_many(keys(), pool).await.expect("find_many");
    assert_eq!(found.len(), 1, "find_many: {found:?}");
    let found = Code::objects()
        .in_bulk(Code::code, keys(), |c| c.code.clone(), pool)
        .await
        .expect("in_bulk");
    assert_eq!(found.len(), 1, "in_bulk: {found:?}");
}

/// `find_many_or_fail` takes a key the database matched as found: MySQL
/// matches `ABC` to `abc`; PG and SQLite do not.
async fn find_many_or_fail_follows_the_collation(pool: &Pool) {
    Code { code: "abc".into() }
        .insert(pool)
        .await
        .expect("code");
    let got = Code::find_many_or_fail(["abc", "ABC"], pool).await;
    if pool.dialect().kind() == DialectKind::Mysql {
        assert_eq!(got.expect("both keys match").len(), 1);
    } else {
        assert!(
            matches!(got, Err(ExecError::Driver(sqlx::Error::RowNotFound))),
            "{got:?}"
        );
    }
    let missing = Code::find_many_or_fail(["abc", "abd"], pool).await;
    assert!(
        matches!(missing, Err(ExecError::Driver(sqlx::Error::RowNotFound))),
        "{missing:?}"
    );
}

/// An integer key of another width finds the row: `find(7, ..)` on an
/// `i64` key, `find(7_i64, ..)` on an `i32` one. Out of range stays an error.
async fn find_takes_an_integer_of_any_width(pool: &Pool) {
    Bucket { id: 7 }.insert(pool).await.expect("bucket");
    assert!(Bucket::find(7, pool).await.expect("find").is_some());
    assert!(Bucket::find_or_fail(7_i16, pool).await.is_ok());
    assert!(Bucket::objects()
        .find(7, pool)
        .await
        .expect("qs find")
        .is_some());
    assert!(Bucket::objects().find_or_fail(7, pool).await.is_ok());
    let others = Bucket::objects().where_key_not(7).fetch(pool).await;
    assert!(others.expect("where_key_not").is_empty());
    let missing = Bucket::find_many_or_fail([7, 8], pool).await;
    assert!(
        matches!(missing, Err(ExecError::Driver(sqlx::Error::RowNotFound))),
        "{missing:?}"
    );

    let mut small = Small {
        id: Auto::Unset,
        n: 1,
    };
    small.insert(pool).await.expect("small");
    let id = i64::from(*small.id.get().expect("pk"));
    assert!(Small::find(id, pool).await.expect("narrowed").is_some());
    let wide = Small::find(i64::MAX, pool).await;
    assert!(
        matches!(wide, Err(ExecError::Query(QueryError::TypeMismatch { .. }))),
        "{wide:?}"
    );
}

/// Concurrent `get_or_create` on a unique key: the losers return the
/// winner's row instead of the unique violation.
async fn get_or_create_survives_concurrent_callers(pool: &Pool) {
    for round in 0..5 {
        let key = format!("race{round}");
        let calls = (0..8).map(|_| {
            let key = key.clone();
            async move {
                Code::objects()
                    .filter("code", key.clone())
                    .get_or_create(
                        |pool| async move {
                            // Widen the gap between the SELECT and the INSERT.
                            task::yield_now().await;
                            let row = Code { code: key };
                            row.insert(&pool).await?;
                            Ok(row)
                        },
                        pool,
                    )
                    .await
            }
        });
        let results = futures_util::future::join_all(calls).await;
        let mut created = 0;
        for r in results {
            let (row, was_created) = r.expect("get_or_create");
            assert_eq!(row.code, key);
            created += usize::from(was_created);
        }
        assert_eq!(created, 1, "round {round}");
    }
}

/// Concurrent `update_or_create`: one caller creates, every other one runs
/// `update_fn` on the winner's row, a lost race included.
async fn update_or_create_survives_concurrent_callers(pool: &Pool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let updates = Arc::new(AtomicUsize::new(0));
    let key = "urace".to_owned();
    let calls = (0..8).map(|_| {
        let (key, updates) = (key.clone(), updates.clone());
        async move {
            Code::objects()
                .filter("code", key.clone())
                .update_or_create(
                    move |_pool, row| async move {
                        updates.fetch_add(1, Ordering::SeqCst);
                        Ok(row)
                    },
                    |pool| async move {
                        task::yield_now().await;
                        let row = Code { code: key };
                        row.insert(&pool).await?;
                        Ok(row)
                    },
                    pool,
                )
                .await
        }
    });
    let mut created = 0;
    for r in futures_util::future::join_all(calls).await {
        let (row, was_created) = r.expect("update_or_create");
        assert_eq!(row.code, "urace");
        created += usize::from(was_created);
    }
    assert_eq!(created, 1);
    assert_eq!(updates.load(Ordering::SeqCst), 7);
}

/// A create that collides on another key is not a lost race: the original
/// error comes back and nothing is made under the requested key.
async fn get_or_create_keeps_a_violation_on_another_key(pool: &Pool) {
    Code {
        code: "taken".into(),
    }
    .insert(pool)
    .await
    .expect("seed");
    let got = Code::objects()
        .filter("code", "wanted".to_owned())
        .get_or_create(
            |pool| async move {
                let row = Code {
                    code: "taken".into(),
                };
                row.insert(&pool).await?;
                Ok(row)
            },
            pool,
        )
        .await;
    assert!(got.is_err(), "{got:?}");
    let wanted = Code::objects()
        .filter("code", "wanted".to_owned())
        .fetch(pool)
        .await
        .expect("read");
    assert!(wanted.is_empty());
}

/// A `NOT IN` cannot be split: an integer list binds once on every backend.
async fn where_not_in_past_the_bind_cap(pool: &Pool) {
    for id in [1, 2, 3] {
        Bucket { id }.insert(pool).await.expect("bucket");
    }
    let ids = |rows: Vec<Bucket>| {
        let mut v: Vec<i64> = rows.iter().map(|b| b.id).collect();
        v.sort_unstable();
        v
    };
    let repeated = vec![2_i64; 70_000];
    let left = Bucket::objects()
        .where_(Bucket::id.not_in(repeated))
        .fetch(pool)
        .await
        .expect("duplicates fit");
    assert_eq!(ids(left), [1, 3]);
    let got = Bucket::objects()
        .where_(Bucket::id.not_in(3..70_003_i64))
        .fetch(pool)
        .await;
    assert_eq!(ids(got.expect("one list bind")), [1, 2]);
}

/// `destroy` past the bind cap is all or none: a refused last batch keeps
/// the rows the first batch matched.
async fn destroy_past_the_bind_cap_is_all_or_none(pool: &Pool) {
    for id in [1, 70_000] {
        Bucket { id }.insert(pool).await.expect("bucket");
    }
    BucketRef {
        id: 1,
        bucket: ForeignKey::new(70_000),
    }
    .insert(pool)
    .await
    .expect("ref");
    Bucket::destroy(1..=70_000_i64, pool)
        .await
        .expect_err("the referenced bucket");
    let left: Vec<i64> = Bucket::objects()
        .fetch(pool)
        .await
        .expect("left")
        .iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
}

/// `latest` / `earliest` skip NULLs on every backend.
async fn latest_and_earliest_skip_nulls(pool: &Pool) {
    let nothing: Option<Item> = Item::objects().latest("middle", pool).await.expect("empty");
    assert!(nothing.is_none());
    items(
        pool,
        &[
            (1, "a", "t", Some("a")),
            (2, "a", "t", None),
            (3, "a", "t", Some("b")),
            (4, "a", "t", None),
            (5, "a", "t", Some("c")),
        ],
    )
    .await;
    let middle = |row: Option<Item>| row.expect("a row").middle;
    let latest = Item::objects()
        .latest("middle", pool)
        .await
        .expect("latest");
    assert_eq!(middle(latest).as_deref(), Some("c"));
    let earliest = Item::objects()
        .earliest("middle", pool)
        .await
        .expect("earliest");
    assert_eq!(middle(earliest).as_deref(), Some("a"));
    let only_nulls = Item::objects()
        .filter("middle__isnull", true)
        .latest("middle", pool)
        .await
        .expect("only NULLs");
    assert!(only_nulls.is_none());
}

/// `last` on a sliced queryset returns the slice's last row.
async fn last_of_a_slice(pool: &Pool) {
    items(
        pool,
        &[
            (1, "a", "t", None),
            (2, "a", "t", None),
            (3, "a", "t", None),
            (4, "a", "t", None),
            (5, "a", "t", None),
        ],
    )
    .await;
    let by_id = || Item::objects().order_by(&[("id", false)]);
    let id = |row: Option<Item>| row.map(|i| i.id);
    assert_eq!(
        id(by_id().limit(2).last(pool).await.expect("limit")),
        Some(2)
    );
    assert_eq!(
        id(by_id().offset(1).last(pool).await.expect("offset")),
        Some(5)
    );
    assert_eq!(
        id(by_id().limit(2).offset(1).last(pool).await.expect("both")),
        Some(3)
    );
    assert_eq!(id(by_id().offset(9).last(pool).await.expect("past")), None);
    assert_eq!(id(by_id().last(pool).await.expect("whole")), Some(5));
}

/// `Err(UnknownField)` for `field`, so no database guessed at the name.
fn assert_unknown<T: fmt::Debug>(got: Result<T, ExecError>, field: &str) {
    assert!(
        matches!(&got, Err(ExecError::Query(QueryError::UnknownField { field: f, .. })) if f == field),
        "{field}: {got:?}"
    );
}

/// A typo in any aggregate fails before the database sees it.
async fn a_misspelled_aggregate_column_is_refused(pool: &Pool) {
    use rustango::core::aggregates as agg;
    use rustango::core::AggregateExpr as A;
    seed_scores(pool).await;
    let flat: Vec<A> = vec![
        agg::sum("scroe").into(),
        agg::avg("scroe").into(),
        agg::min("scroe").into(),
        agg::max("scroe").into(),
        agg::count("scroe").into(),
        agg::count_distinct("scroe").into(),
        agg::any_value("scroe").into(),
        agg::stddev("scroe").into(),
        agg::stddev_pop("scroe").into(),
        agg::variance("scroe").into(),
        agg::variance_pop("scroe").into(),
        agg::sum("scroe").default(0_i64).into(),
        agg::sum("scroe").filter(Item::id.gt(0_i64)).into(),
        A::array_agg("scroe"),
        A::jsonb_agg("scroe"),
        A::string_agg("scroe", ","),
        A::string_agg_ordered("title", ",", &[("scroe", false)]),
    ];
    for expr in flat {
        // One summary row, a grouped query, and one over a derived table.
        let whole = Item::objects().aggregate().annotate("v", expr.clone());
        assert_unknown(whole.fetch(pool).await, "scroe");
        let grouped = Item::objects()
            .values(&["category"])
            .annotate("v", expr.clone());
        assert_unknown(grouped.fetch(pool).await, "scroe");
        let derived = Item::objects()
            .distinct()
            .aggregate()
            .annotate("v", expr.clone());
        assert_unknown(derived.fetch(pool).await, "scroe");
        let hidden = Item::objects()
            .aggregate()
            .group_by("category")
            .alias("v", expr.clone())
            .order_by(&[("v", true)]);
        assert_unknown(hidden.fetch(pool).await, "scroe");
        let having = TypedExpr::from_where_expr(WhereExpr::Not(Box::new(WhereExpr::ExprCompare {
            lhs: Expr::Aggregate(Box::new(expr)),
            op: Op::Gt,
            rhs: Expr::Literal(0_i64.into()),
        })));
        let having = Item::objects()
            .values(&["category"])
            .annotate("n", A::Count(None))
            .having(having);
        assert_unknown(having.fetch(pool).await, "scroe");
    }
    assert_unknown(Item::objects().sum::<f64>("scroe", pool).await, "scroe");
}

/// The relation's own model names the column, for a many-to-many too.
async fn a_misspelled_relation_aggregate_column_is_refused(pool: &Pool) {
    let q = Basket::objects().annotate_sum("items", "scroe").compile();
    assert_unknown(q.map_err(ExecError::from), "scroe");
    let q = Basket::objects().annotate_sum("items", "score").compile();
    assert!(q.is_ok(), "{q:?}");
    // A partial, unmanaged model does not know the table's other columns.
    let q = Basket::objects().annotate_sum("parts", "weight").compile();
    assert!(q.is_ok(), "{q:?}");
    let _ = pool;
}

/// A bare column in `having` is checked; a column and an alias still work.
async fn a_misspelled_having_column_is_refused(pool: &Pool) {
    use rustango::core::AggregateExpr as A;
    use rustango::core::ColumnFilter;
    seed_scores(pool).await;
    let having = |w: WhereExpr| {
        Item::objects()
            .values(&["category"])
            .annotate("n", A::Count(None))
            .having(TypedExpr::from_where_expr(w))
    };
    let compare = |lhs, rhs| WhereExpr::ExprCompare {
        lhs,
        op: Op::Eq,
        rhs,
    };
    let bad = [
        WhereExpr::Predicate(Filter::new("categroy", Op::Eq, "a")),
        WhereExpr::ColumnCompare(ColumnFilter::new(
            "categroy",
            Op::Eq,
            Expr::Column("category"),
        )),
        WhereExpr::ColumnCompare(ColumnFilter::new(
            "category",
            Op::Eq,
            Expr::Column("categroy"),
        )),
        compare(Expr::Column("categroy"), Expr::Literal("a".into())),
        WhereExpr::Not(Box::new(WhereExpr::Predicate(Filter::new(
            "categroy",
            Op::Eq,
            "a",
        )))),
        WhereExpr::InSubquery {
            column: "categroy",
            negated: false,
            subquery: Box::new(Item::objects().compile().unwrap()),
        },
    ];
    for w in bad {
        assert_unknown(having(w).fetch(pool).await, "categroy");
    }
    // A joined column, on the joined rows and on the ones DISTINCT derives.
    let on = || WhereExpr::ExprCompare {
        lhs: aliased("c", "num"),
        op: Op::Eq,
        rhs: aliased("oqe_city", "country"),
    };
    for (alias, distinct) in [("c", false), ("c", true), ("oqe_city", false)] {
        let mut qs = City::objects().join(Join::inner(Country::SCHEMA, "c", on()));
        if distinct {
            qs = qs.distinct();
        }
        let q =
            qs.values(&["c.num"])
                .annotate("n", A::Count(None))
                .having(TypedExpr::from_where_expr(compare(
                    aliased(alias, "nmu"),
                    Expr::Literal(1_i64.into()),
                )));
        assert_unknown(q.fetch(pool).await, "nmu");
    }
    for w in [
        WhereExpr::Predicate(Filter::new("category", Op::Eq, "a")),
        compare(Expr::Column("category"), Expr::Literal("a".into())),
    ] {
        let rows = having(w).fetch(pool).await.expect("a grouped column");
        assert_eq!((rows.len(), &rows[0]["n"]), (1, &2_i64.into()));
    }
    for w in [
        WhereExpr::Predicate(Filter::new("n", Op::Gt, 1_i64)),
        WhereExpr::ColumnCompare(ColumnFilter::new("n", Op::Gt, Expr::Literal(1_i64.into()))),
        WhereExpr::ExprCompare {
            lhs: Expr::Column("n"),
            op: Op::Gt,
            rhs: Expr::Literal(1_i64.into()),
        },
    ] {
        let q = having(w);
        if pool.dialect().kind() == DialectKind::Postgres {
            // PostgreSQL knows no alias in HAVING; the check lets it through.
            assert!(q.compile().is_ok());
            continue;
        }
        let rows = q.fetch(pool).await.expect("an alias");
        assert_eq!((rows.len(), &rows[0]["n"]), (1, &2_i64.into()));
    }
}

async fn seed_scores(pool: &Pool) {
    for (id, category, score) in [(1, "a", 1.5), (2, "a", 2.0), (3, "b", 4.0)] {
        Item {
            id,
            category: category.into(),
            title: format!("t{id}"),
            middle: None,
            out: None,
            score,
            created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
        }
        .insert(pool)
        .await
        .expect("item");
    }
}

/// Columns, field names and a joined model's columns still aggregate.
async fn good_aggregate_columns_still_work(pool: &Pool) {
    use rustango::core::aggregates::count;
    use rustango::core::aggregates::max;
    for (id, num) in [(1, 100), (2, 200)] {
        Country { id, num }.insert(pool).await.expect("country");
        City {
            id,
            country: ForeignKey::new(num),
        }
        .insert(pool)
        .await
        .expect("city");
    }
    let join = || {
        Join::inner(
            Country::SCHEMA,
            "c",
            WhereExpr::ExprCompare {
                lhs: aliased("c", "num"),
                op: Op::Eq,
                rhs: aliased("oqe_city", "country"),
            },
        )
        .with_project(vec!["num"])
    };
    // A column only the joined model has, bare.
    let rows = City::objects()
        .join(join())
        .aggregate()
        .annotate("top", max("num").into())
        .fetch(pool)
        .await
        .expect("joined column");
    assert_eq!(rows[0]["top"], 200_i64.into());
    // The same one out of the derived table a DISTINCT needs.
    let rows = City::objects()
        .join(join())
        .distinct()
        .aggregate()
        .annotate("top", max("c__num").into())
        .fetch(pool)
        .await
        .expect("derived column");
    assert_eq!(rows[0]["top"], 200_i64.into());

    for n in [5, 7] {
        Renamed { id: Auto::Unset, n }
            .insert(pool)
            .await
            .expect("renamed");
    }
    // By column, by field name, and by typed column; the lifted HAVING too.
    for expr in [count("renamed_id"), count("id"), count(Renamed::id)] {
        let rows = Renamed::objects()
            .aggregate()
            .annotate("v", expr.into())
            .annotate("s", sum(Renamed::n).into())
            .filter("v", Op::Gt, 1_i64)
            .fetch(pool)
            .await
            .expect("renamed key");
        assert_eq!(
            (&rows[0]["v"], &rows[0]["s"]),
            (&2_i64.into(), &12_i64.into())
        );
    }
}

/// SQLite reads `LIMIT -1` as "no limit"; the others refused at run time.
async fn a_negative_limit_or_offset_is_refused(pool: &Pool) {
    fn refused<T: fmt::Debug>(got: Result<T, ExecError>, clause: &str, value: i64) {
        assert!(
            matches!(
                &got,
                Err(ExecError::Query(QueryError::NegativeSlice { clause: c, value: v, .. }))
                    if *c == clause && *v == value
            ),
            "{clause} {value}: {got:?}"
        );
    }
    seed_scores(pool).await;
    let items = Item::objects;
    refused(items().limit(-1).fetch(pool).await, "limit", -1);
    refused(items().offset(-2).fetch(pool).await, "offset", -2);
    refused(items().limit(5).offset(-1).fetch(pool).await, "offset", -1);
    refused(items().limit(-1).count(pool).await, "limit", -1);
    refused(items().offset(-1).last(pool).await, "offset", -1);
    refused(
        items().limit(-1).sum::<f64>("score", pool).await,
        "limit",
        -1,
    );
    refused(items().none().limit(-1).fetch(pool).await, "limit", -1);
    refused(
        items().limit(-1).values_dict(&["id"]).fetch(pool).await,
        "limit",
        -1,
    );
    // The first branch of a union, and the merged result.
    refused(
        items().limit(-1).union(items()).fetch(pool).await,
        "limit",
        -1,
    );
    refused(
        items().union(items()).offset(-1).fetch(pool).await,
        "offset",
        -1,
    );
    // The other branch: kept for the terminal, and never a panic.
    let bad = || items().limit(-1);
    refused(items().union(bad()).fetch(pool).await, "limit", -1);
    refused(items().union_all(bad()).fetch(pool).await, "limit", -1);
    refused(items().intersection(bad()).fetch(pool).await, "limit", -1);
    refused(items().difference(bad()).fetch(pool).await, "limit", -1);
    refused(items().union(bad()).count(pool).await, "limit", -1);
    let two = items().union(bad()).union(items().offset(-2));
    refused(two.fetch(pool).await, "limit", -1);
    let summed = items().union(bad()).aggregate();
    let summed = summed.annotate("n", AggregateExpr::Count(None));
    refused(summed.fetch(pool).await, "limit", -1);
    // A write must not lose the branch and reach every row.
    let gone = items().union(bad()).compile_delete();
    refused(gone.map_err(ExecError::from), "limit", -1);
    assert_eq!(items().count(pool).await.unwrap(), 3);
    let grouped = || {
        items()
            .values(&["category"])
            .annotate("n", AggregateExpr::Count(None))
    };
    refused(grouped().limit(-1).fetch(pool).await, "limit", -1);
    refused(grouped().offset(-3).fetch(pool).await, "offset", -3);
    // The pagers hand the page size on as it is.
    refused(Item::take(-1, pool).await, "limit", -1);
    refused(Item::for_page(1, -10, pool).await, "limit", -10);
    refused(items().paginate(1, -10, pool).await, "limit", -10);
    refused(
        Item::chunk(-1, pool, |_| async { Ok(()) }).await,
        "limit",
        -1,
    );

    // A corrected call wins, zero is fine, and a huge page is just empty.
    assert_eq!(
        items().limit(-1).limit(2).fetch(pool).await.unwrap().len(),
        2
    );
    assert_eq!(items().limit(0).fetch(pool).await.unwrap().len(), 0);
    assert_eq!(items().offset(0).fetch(pool).await.unwrap().len(), 3);
    let far = items()
        .paginate(i64::MAX, 10, pool)
        .await
        .expect("far page");
    assert_eq!((far.0.len(), far.1), (0, 3));
}

/// `paginate` pages inside the queryset's own limit and offset, as its total
/// counts; it used to replace both.
async fn paginate_keeps_the_querysets_window(pool: &Pool) {
    seed_scores(pool).await;
    let mut item = Item::objects().fetch(pool).await.unwrap().remove(0);
    for id in 4..=6 {
        item.id = id;
        item.insert(pool).await.expect("item");
    }
    let all = [1_i64, 2, 3, 4, 5, 6];
    type Build = fn() -> QuerySet<Item>;
    let every: Build = Item::objects;
    let merged: Build = || Item::objects().union(Item::objects());
    for (what, start) in [("plain", every), ("union", merged)] {
        let sorted = || start().order_by(&[("id", false)]);
        for (qs, want) in [
            (sorted().limit(3), &all[..3]),
            (sorted().offset(1).limit(3), &all[1..4]),
            (sorted().offset(2), &all[2..]),
            (sorted().limit(100), &all[..]),
            (sorted().limit(0), &all[..0]),
        ] {
            let mut seen = Vec::new();
            for page in 1..=4 {
                let (rows, total) = qs.clone().paginate(page, 2, pool).await.expect(what);
                assert_eq!(total, i64::try_from(want.len()).unwrap(), "{what}");
                seen.extend(rows.iter().map(|i| i.id));
            }
            assert_eq!(seen, want, "{what}");
        }
    }
}

/// What follows a set operation reaches the merged rows or is refused; it
/// must not reach the first queryset alone.
async fn calls_after_a_set_operation(pool: &Pool) {
    use rustango::sql::ExistsPool as _;
    seed_scores(pool).await;
    let of = |c: &str| Item::objects().filter("category", c);
    let both = || of("a").union(of("b"));
    let ids = |rows: Vec<Item>| rows.iter().map(|i| i.id).collect::<Vec<_>>();
    let refused = |what: &str, e: Option<ExecError>| {
        assert!(
            matches!(
                e,
                Some(ExecError::Query(QueryError::AfterSetOperation { .. }))
            ),
            "{what}: {e:?}"
        );
    };
    let late: Vec<(&str, QuerySet<Item>)> = vec![
        ("filter", both().filter("id", 1_i64)),
        ("where_", both().where_(Item::id.eq(1_i64))),
        ("exclude", both().exclude("id", 1_i64)),
        ("distinct", of("a").union_all(of("a")).distinct()),
        ("distinct_on", both().distinct_on(&["category"])),
        ("scopes", both().without_global_scopes()),
        (
            "difference",
            of("a").difference(of("b")).filter("id", 1_i64),
        ),
        (
            "intersection",
            of("a").intersection(of("a")).filter("id", 1_i64),
        ),
        ("between", both().filter("id", 1_i64).union(of("a"))),
    ];
    for (what, qs) in late {
        refused(what, qs.clone().count(pool).await.err());
        refused(what, qs.fetch(pool).await.err());
    }
    // These add a filter themselves; an id of no row was found.
    refused("find", both().find(99_i64, pool).await.err());
    refused("contains_pk", both().contains_pk(pool, 99_i64).await.err());
    let bulk = both().in_bulk(Item::id, vec![1_i64], |i| i.id, pool).await;
    refused("in_bulk", bulk.err());
    refused("latest", both().latest("middle", pool).await.err());
    let pets = || Pet::objects();
    let e = pets()
        .union(pets())
        .select_related("owner")
        .fetch(pool)
        .await;
    refused("select_related", e.err());
    // A projection reads no related row, so an earlier `select_related` is no
    // late call.
    let q = pets()
        .select_related("owner")
        .union(pets().select_related("owner"));
    q.values_list(&["id"]).fetch(pool).await.expect("values");
    // A typo keeps its own error.
    let e = both().filter("nope", 1_i64).compile().unwrap_err();
    assert!(!e.to_string().is_empty());

    // The merged rows have no owner to sort by.
    let e = pets().union(pets()).order_by(&[("owner__id", false)]);
    let e = e.fetch(pool).await.err();
    assert!(
        matches!(
            e,
            Some(ExecError::Query(
                QueryError::RelatedOrderAfterSetOperation { .. }
            ))
        ),
        "{e:?}"
    );
    let first = pets().order_by(&[("owner__id", false)]).limit(1);
    first.union(pets()).fetch(pool).await.expect("before it");

    let newest = both().latest("id", pool).await.expect("latest");
    assert_eq!(newest.map(|i| i.id), Some(3));
    let oldest = of("b").union(of("a")).earliest("id", pool).await;
    assert_eq!(oldest.expect("earliest").map(|i| i.id), Some(1));
    let page = both().order_by(&[("id", true)]).limit(2);
    assert_eq!(ids(page.fetch(pool).await.expect("page")), [3, 2]);
    let first = both().first(pool).await.expect("first");
    assert_eq!(first.map(|i| i.id), Some(1));
    // `none` empties the merged rows, or only the queryset it was called on.
    assert_eq!(both().none().count(pool).await.expect("none after"), 0);
    let kept = of("a").none().union(of("b"));
    assert_eq!(kept.clone().count(pool).await.expect("count"), 1);
    assert_eq!(ids(kept.fetch(pool).await.expect("fetch")), [3]);
    let kept = of("a").union(of("b").none()).order_by(&[("id", false)]);
    assert_eq!(ids(kept.fetch(pool).await.expect("fetch")), [1, 2]);

    // Global scopes still apply to each queryset on its own.
    for (id, shown) in [(1, true), (2, false), (3, true)] {
        Doc { id, shown }.insert(pool).await.expect("doc");
    }
    let up_to = |n: i64| Doc::objects().filter("id__lte", n);
    let docs = up_to(2).union(up_to(3)).order_by(&[("id", false)]);
    let docs = docs.fetch(pool).await.expect("docs");
    assert_eq!(docs.iter().map(|d| d.id).collect::<Vec<_>>(), [1, 3]);
}

/// Dates a MySQL `TIMESTAMP` cannot hold are stored, and found again: MariaDB
/// made them NULL.
async fn dates_outside_1970_to_2038_are_kept(pool: &Pool) {
    let days =
        [1905, 1969, 2024, 2039, 2150].map(|y| Utc.with_ymd_and_hms(y, 7, 3, 4, 5, 6).unwrap());
    for (id, at) in (1..).zip(days) {
        let ev = Ev {
            id,
            at: Some(at),
            d: None,
        };
        ev.insert(pool).await.expect("insert");
        let found = Ev::objects().where_(Ev::at.eq(Some(at))).fetch(pool).await;
        let found: Vec<_> = found.expect("fetch").iter().map(|e| (e.id, e.at)).collect();
        assert_eq!(found, [(id, Some(at))]);
    }
    let late = Ev::objects()
        .where_(Ev::at.gt(Some(days[2])))
        .count(pool)
        .await;
    assert_eq!(late.expect("count"), 2);
}

/// `values_list` gives the columns of a join the caller wrote, after its own.
async fn values_keep_the_columns_of_a_written_join(pool: &Pool) {
    seed_scores(pool).await;
    let mut twin = Join::new(
        Item::SCHEMA,
        "twin",
        rustango::core::JoinKind::Inner,
        WhereExpr::ExprCompare {
            lhs: aliased("twin", "id"),
            op: Op::Eq,
            rhs: aliased(Item::SCHEMA.table, "id"),
        },
    );
    twin.project = vec!["category"];
    let rows = Item::objects()
        .filter("id", 3_i64)
        .join(twin)
        .values_list(&["id"])
        .fetch(pool)
        .await
        .expect("values");
    assert_eq!(rows, [[SqlValue::I64(3), SqlValue::String("b".into())]]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        week_is_iso,
        length_counts_characters,
        f32_json_is_not_widened,
        fk_get_follows_the_on_column,
        ad_hoc_alias_clashing_a_relation_filter,
        ad_hoc_join_equal_to_the_relation_join,
        long_select_related_chains,
        in_bulk_on_past_the_bind_cap,
        in_bulk_on_dedupes_before_the_bind_cap,
        prefetch_soft_by_a_renamed_column,
        prefetch_reverse_generic_by_a_renamed_column,
        generic_reads_apply_global_scopes,
        in_lists_match_alike_and_share_a_statement,
        int_list_against_a_text_column,
        a_long_in_list_matches_like_a_short_one,
        a_sum_past_i64_is_an_error,
        distinct_values_ordered_by_another_column,
        page_past_the_end_keeps_its_total,
        date_buckets_are_utc,
        date_buckets_skip_nulls,
        dates_outside_1970_to_2038_are_kept,
        window_columns_beside_a_join,
        like_lookups_match_case,
        concat_with_null_is_null,
        round_to_on_a_float,
        lpad_matches_pg,
        xor_counts_null_as_false,
        update_set_twice_keeps_the_last,
        chunk_shortcuts_on_small_and_renamed_keys,
        key_list_shortcuts_past_the_bind_cap,
        destroy_past_the_bind_cap_is_all_or_none,
        split_key_lists_return_each_row_once,
        find_many_or_fail_follows_the_collation,
        find_takes_an_integer_of_any_width,
        get_or_create_survives_concurrent_callers,
        update_or_create_survives_concurrent_callers,
        get_or_create_keeps_a_violation_on_another_key,
        where_not_in_past_the_bind_cap,
        latest_and_earliest_skip_nulls,
        last_of_a_slice,
        a_dropped_column_is_an_error,
        a_misspelled_aggregate_column_is_refused,
        a_misspelled_relation_aggregate_column_is_refused,
        a_misspelled_having_column_is_refused,
        good_aggregate_columns_still_work,
        a_negative_limit_or_offset_is_refused,
        calls_after_a_set_operation,
        paginate_keeps_the_querysets_window,
        values_keep_the_columns_of_a_written_join,
        a_related_filter_checks_its_value,
    ],
}
