//! ORM writers that must give the same result on every backend
//! (0.59.11 dialect batch). One body per scenario, three dialects.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use rustango::core::case::case;
use rustango::core::funcs::{self, now};
use rustango::core::joins::aliased;
use rustango::core::{
    aggregates, AggregateExpr, BinOp, BulkInsertQuery, ConflictClause, Expr, FieldType, Filter,
    InsertQuery, NullsOrder, Op, SearchClause, SqlValue, WhereExpr, F,
};
use rustango::prelude::*;
use rustango::sql::{
    raw_execute_tx, sqlx, Auto, DialectKind, ExecError, ForeignKey, InsertReturningPool, Pool,
};
use rustango::testkit::matrix;
#[cfg(feature = "postgres")]
use rustango::testkit::matrix::Backend;
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::{sql, tri_dialect_test, Model};
use std::f64::consts;

/// A natural string PK: no `id` column at all.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_code")]
#[rustango(app = "orm_dialect_tri")]
pub struct Code {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_post")]
#[rustango(app = "orm_dialect_tri")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64, unique)]
    pub slug: String,
    #[rustango(max_length = 64)]
    pub title: String,
    pub parent_id: Option<i64>,
}

/// An unbounded text column, for aggregates over 1 MiB.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_longtext")]
#[rustango(app = "orm_dialect_tri")]
pub struct LongText {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub body: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_blob")]
#[rustango(app = "orm_dialect_tri")]
pub struct Blob {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub token: uuid::Uuid,
    pub data: Vec<u8>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_meas")]
#[rustango(app = "orm_dialect_tri")]
pub struct Meas {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
    pub at: DateTime<Utc>,
    pub taken_on: NaiveDate,
}

/// A `now()` column default.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_stamp")]
#[rustango(app = "orm_dialect_tri")]
pub struct Stamp {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
    #[rustango(default = "now()")]
    pub at: DateTime<Utc>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_reading")]
#[rustango(app = "orm_dialect_tri")]
pub struct Reading {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub meas: ForeignKey<Meas>,
}

/// Comments ending in `\`, which closed nothing on MySQL.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_noted")]
#[rustango(app = "orm_dialect_tri")]
#[rustango(db_table_comment = "C:\\dir\\")]
pub struct Noted {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(db_comment = "C:\\path 'q' \\'\\")]
    pub n: i64,
}

/// Two unique keys besides the PK.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_account")]
#[rustango(app = "orm_dialect_tri")]
pub struct Account {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64, unique)]
    pub email: String,
    #[rustango(max_length = 64, unique)]
    pub username: String,
    #[rustango(max_length = 64)]
    pub note: String,
}

/// Seed one `Meas` row at the RFC 3339 instant `at`, plus a `Reading`
/// of it.
async fn seed_meas(pool: &Pool, n: i64, at: &str) {
    let at: DateTime<Utc> = at.parse().expect("instant");
    let mut m = Meas {
        id: Auto::default(),
        n,
        at,
        taken_on: at.date_naive(),
    };
    m.insert(pool).await.expect("seed meas");
    Reading {
        id: Auto::default(),
        meas: ForeignKey::new(m.id.get().copied().expect("id")),
    }
    .insert(pool)
    .await
    .expect("seed reading");
}

fn post(slug: &str, parent_id: Option<i64>) -> Post {
    Post {
        id: Auto::default(),
        slug: slug.into(),
        title: slug.into(),
        parent_id,
    }
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_ci")]
#[rustango(app = "orm_dialect_tri")]
pub struct CiName {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(citext, max_length = 40)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_price")]
#[rustango(app = "orm_dialect_tri")]
pub struct Price {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_digits = 12, decimal_places = 2)]
    pub amount: Decimal,
    pub weight: f64,
}

/// As in PG's citext, accents and trailing spaces still count.
async fn citext_keeps_accents_and_spaces(pool: &Pool) {
    fresh_table::<CiName>(pool).await;
    for (id, name) in [(1, "café"), (2, "bob")] {
        CiName {
            id,
            name: name.into(),
        }
        .insert(pool)
        .await
        .unwrap();
    }
    let ids = |name: &'static str| async move {
        let rows = CiName::objects().filter("name", name).fetch(pool).await;
        rows.unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>()
    };
    assert_eq!(ids("bob").await, [2]);
    assert_eq!(ids("cafe").await, Vec::<i64>::new(), "accents count");
    assert_eq!(
        ids("bob ").await,
        Vec::<i64>::new(),
        "trailing spaces count"
    );
}

/// A filter on a citext column ignores case; PG compared a text bind as text.
async fn citext_filter_ignores_case(pool: &Pool) {
    fresh_table::<CiName>(pool).await;
    CiName {
        id: 1,
        name: "bob".into(),
    }
    .insert(pool)
    .await
    .unwrap();
    let ids = |key: &'static str, v: SqlValue| async move {
        let rows = CiName::objects().filter(key, v).fetch(pool).await;
        rows.unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>()
    };
    assert_eq!(ids("name", "BOB".into()).await, [1], "=");
    let list = SqlValue::List(vec!["BOB".into(), "X".into()]);
    assert_eq!(ids("name__in", list).await, [1], "IN");
    assert_eq!(ids("name__ne", "BOB".into()).await, Vec::<i64>::new(), "<>");
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_ci_pet")]
#[rustango(app = "orm_dialect_tri")]
pub struct CiPet {
    #[rustango(primary_key)]
    pub id: i64,
    pub owner: ForeignKey<CiName>,
}

/// As above, over a relation.
async fn citext_filter_over_a_relation_ignores_case(pool: &Pool) {
    // The pets reference the names: they go first, also after a failed run.
    drop_table(pool, CiPet::SCHEMA.table).await;
    citext_filter_ignores_case(pool).await;
    fresh_table::<CiPet>(pool).await;
    let owner = ForeignKey::new(1);
    CiPet { id: 7, owner }.insert(pool).await.unwrap();
    let ids = |key: &'static str, v: SqlValue| async move {
        let rows = CiPet::objects().filter(key, v).fetch(pool).await;
        rows.unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>()
    };
    let list = |a: &str, b: &str| SqlValue::List(vec![a.into(), b.into()]);
    assert_eq!(ids("owner__name", "BOB".into()).await, [7], "=");
    assert_eq!(ids("owner__name__in", list("BOB", "X")).await, [7], "IN");
    let between = ids("owner__name__between", list("BOA", "BOC")).await;
    assert_eq!(between, [7], "BETWEEN");
    drop_table(pool, CiPet::SCHEMA.table).await;
}

/// A PK whose SQL column differs from its field name.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_acct")]
#[rustango(app = "orm_dialect_tri")]
pub struct Acct {
    #[rustango(primary_key, column = "acct_no")]
    pub number: i64,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_entry")]
#[rustango(app = "orm_dialect_tri")]
pub struct Entry {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub acct: ForeignKey<Acct, i64, rustango::col!(Acct::number)>,
}

/// A UUID PK whose DB default SQLite stores as TEXT.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_textkey")]
#[rustango(app = "orm_dialect_tri")]
pub struct TextKey {
    #[rustango(
        primary_key,
        auto_uuid,
        default = "'7c9e6679-7425-40de-944b-e07fc1f90ae7'"
    )]
    pub id: Auto<uuid::Uuid>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// The insert reads back a default-written UUID key, TEXT on SQLite.
async fn insert_reads_back_a_text_uuid_key(pool: &Pool) {
    let mut k = TextKey {
        id: Auto::default(),
        name: "k".into(),
    };
    let got = k.insert(pool).await;
    if pool.dialect().kind() == DialectKind::Mysql {
        assert!(got.is_err(), "MySQL cannot read the key back: {got:?}");
        return;
    }
    got.expect("insert");
    let want = uuid::uuid!("7c9e6679-7425-40de-944b-e07fc1f90ae7");
    assert_eq!(k.id.get().copied(), Some(want));
    assert_eq!(TextKey::objects().count(pool).await.expect("count"), 1);
}

/// PK lookups name the field, not the renamed column.
async fn pk_lookups_on_a_renamed_pk_column(pool: &Pool) {
    for (number, name) in [(1, "a"), (2, "b")] {
        Acct {
            number,
            name: name.into(),
        }
        .insert(pool)
        .await
        .expect("seed acct");
    }
    use rustango::sql::ExistsPool as _;
    assert!(Acct::objects()
        .contains_pk(pool, 2_i64)
        .await
        .expect("contains_pk"));
    let first = Acct::objects().first(pool).await.expect("first");
    assert_eq!(first.map(|a| a.number), Some(1));
    let by_no = Acct::objects()
        .in_bulk(Acct::number, [1_i64, 2], |a| a.number, pool)
        .await
        .expect("in_bulk");
    assert_eq!(by_no.len(), 2);
    let last = Acct::objects().last(pool).await.expect("last");
    assert_eq!(last.map(|a| a.number), Some(2));
    let on = Acct::objects()
        .in_bulk_on(Acct::number, [1_i64], |a| a.number, pool)
        .await
        .expect("in_bulk_on");
    assert_eq!(on.len(), 1);
    let pks = Acct::objects().pks::<i64>(pool).await.expect("pks");
    assert_eq!(pks.len(), 2);
    let mut e = Entry {
        id: Auto::default(),
        acct: ForeignKey::new(2),
    };
    e.insert(pool).await.expect("seed entry");
    assert_eq!(
        e.acct.clone().get_on(pool).await.expect("fk get_on").name,
        "b"
    );
    #[cfg(feature = "postgres")]
    assert_eq!(e.acct.get(pool).await.expect("fk get").name, "b");
}

/// An empty `HAVING` predicate keeps every group.
async fn empty_having_is_true(pool: &Pool) {
    seed(pool, &[("a", "apple"), ("b", "apple"), ("c", "banana")]).await;
    let rows = Post::objects()
        .values(&["title"])
        .annotate("n", AggregateExpr::Count(None))
        .having(rustango::core::TypedExpr::from_where_expr(WhereExpr::And(
            vec![],
        )))
        .fetch(pool)
        .await
        .expect("having");
    assert_eq!(rows.len(), 2);
}

/// The `distinct_on` fallback pages the survivors, not the ranked rows.
async fn distinct_on_pages_the_survivors(pool: &Pool) {
    seed(
        pool,
        &[
            ("a", "apple"),
            ("b", "apple"),
            ("c", "banana"),
            ("d", "cherry"),
        ],
    )
    .await;
    let by_title = || {
        Post::objects()
            .distinct_on(&["title"])
            .order_by(&[("title", false), ("id", false)])
    };
    let titles = |rows: Vec<Post>| rows.into_iter().map(|p| p.title).collect::<Vec<_>>();
    let page = by_title()
        .limit(1)
        .offset(1)
        .fetch(pool)
        .await
        .expect("page");
    assert_eq!(titles(page), ["banana"]);
    let rest = by_title().offset(1).fetch(pool).await.expect("offset only");
    assert_eq!(titles(rest), ["banana", "cherry"]);
}

/// The `distinct_on` fallback picks each survivor by the NULLS order too.
async fn distinct_on_honours_nulls_order(pool: &Pool) {
    for (slug, title, parent) in [
        ("a", "x", None),
        ("b", "x", Some(5)),
        ("c", "y", Some(3)),
        ("d", "y", None),
    ] {
        let mut p = post(slug, parent);
        p.title = title.into();
        p.insert(pool).await.expect("seed");
    }
    let winners = |desc: bool, nulls: NullsOrder| async move {
        let rows: Vec<Post> = Post::objects()
            .distinct_on(&["title"])
            .order_by(&[("title", false)])
            .order_by_with_nulls(&[("parent_id", desc, nulls)])
            .fetch(pool)
            .await
            .expect("distinct_on");
        rows.into_iter().map(|p| p.parent_id).collect::<Vec<_>>()
    };
    assert_eq!(winners(false, NullsOrder::Last).await, [Some(5), Some(3)]);
    assert_eq!(winners(true, NullsOrder::First).await, [None, None]);
}

/// `reverse()` is the flip `last()` uses: NULLs change ends, and each
/// `distinct_on` group keeps the row it picked.
async fn reverse_flips_nulls_and_keeps_distinct_on_rows(pool: &Pool) {
    for (slug, title, parent) in [
        ("a", "x", Some(5)),
        ("b", "x", Some(2)),
        ("c", "y", Some(3)),
        ("d", "z", None),
    ] {
        let mut p = post(slug, parent);
        p.title = title.into();
        p.insert(pool).await.expect("seed");
    }
    let parents = |rows: Vec<Post>| rows.into_iter().map(|p| p.parent_id).collect::<Vec<_>>();
    let nulls_last = Post::objects()
        .order_by_with_nulls(&[("parent_id", false, NullsOrder::Last)])
        .reverse()
        .fetch(pool)
        .await
        .expect("reversed");
    assert_eq!(parents(nulls_last), [None, Some(5), Some(3), Some(2)]);
    // Where `reverse()` sits in the chain does not matter.
    let order = [("title", false), ("parent_id", true)];
    let chains = [
        Post::objects()
            .distinct_on(&["title"])
            .order_by(&order)
            .reverse(),
        Post::objects()
            .order_by(&order)
            .reverse()
            .distinct_on(&["title"]),
        Post::objects()
            .reverse()
            .distinct_on(&["title"])
            .order_by(&order),
    ];
    for (i, qs) in chains.into_iter().enumerate() {
        let rows = qs.fetch(pool).await.expect("reversed distinct_on");
        assert_eq!(parents(rows), [None, Some(3), Some(5)], "chain {i}");
    }
}

/// A PG bulk insert reads back a default-written UUID key.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_bulk_insert_reads_back_a_default_uuid_key() {
    let _guard = matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    fresh_table::<TextKey>(&pool).await;
    let mut rows = [TextKey {
        id: Auto::default(),
        name: "k".into(),
    }];
    TextKey::bulk_insert(&mut rows, &pool).await.expect("bulk");
    let want = uuid::uuid!("7c9e6679-7425-40de-944b-e07fc1f90ae7");
    assert_eq!(rows[0].id.get().copied(), Some(want));
}

/// Seven columns: 10 000 rows bind 70 000 values, past PG's 65 535.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_wide")]
#[rustango(app = "orm_dialect_tri")]
pub struct Wide {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub a: i64,
    pub b: i64,
    pub c: i64,
    pub d: i64,
    pub e: i64,
    pub f: i64,
}

/// As [`Wide`], with no `Auto` key.
#[derive(Model, Debug, Clone)]
#[rustango(table = "orm_dialect_tri_wide_fixed")]
#[rustango(app = "orm_dialect_tri")]
pub struct WideFixed {
    #[rustango(primary_key)]
    pub id: i64,
    pub a: i64,
    pub b: i64,
    pub c: i64,
    pub d: i64,
    pub e: i64,
    pub f: i64,
}

/// The PG `bulk_insert` chunks past the bind cap and reads keys back in order.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_bulk_insert_chunks_past_the_bind_cap() {
    let _guard = matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    fresh_table::<Wide>(&pool).await;
    fresh_table::<WideFixed>(&pool).await;
    let pg = pool.as_postgres().expect("pg");
    let mut rows: Vec<Wide> = (0..10_000_i64)
        .map(|n| Wide {
            id: Auto::default(),
            a: n,
            b: n,
            c: n,
            d: n,
            e: n,
            f: n,
        })
        .collect();
    Wide::bulk_insert(&mut rows, &pg.clone().into())
        .await
        .expect("chunked bulk");
    let ids: Vec<i64> = rows
        .iter()
        .map(|r| *r.id.get().expect("read back"))
        .collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "keys in input order");
    let stored: Vec<Wide> = Wide::objects()
        .order_by(&[("id", false)])
        .fetch(&pool)
        .await
        .unwrap();
    assert_eq!(stored.len(), 10_000);
    assert_eq!(stored.last().map(|r| r.a), Some(9_999));
    let mut fixed: Vec<WideFixed> = (0..10_000_i64)
        .map(|n| WideFixed {
            id: n,
            a: n,
            b: n,
            c: n,
            d: n,
            e: n,
            f: n,
        })
        .collect();
    WideFixed::bulk_insert(&mut fixed, &pg.clone().into())
        .await
        .expect("chunked bulk");
    assert_eq!(WideFixed::objects().count(&pool).await.unwrap(), 10_000);
}

/// `bulk_insert_on` chunks past the bind cap on a connection or pool, keeps
/// read-back order, and a failing later chunk writes nothing.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_bulk_insert_on_chunks_and_stays_atomic() {
    let _guard = matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    fresh_table::<Wide>(&pool).await;
    fresh_table::<WideFixed>(&pool).await;
    // 12 000 rows x 6 columns is past the 65 535 bind cap.
    let mut rows: Vec<Wide> = (0..12_000_i64)
        .map(|n| Wide {
            id: Auto::default(),
            a: n,
            b: n,
            c: n,
            d: n,
            e: n,
            f: n,
        })
        .collect();
    let mut tx = sql::transaction_pool(&pool).await.unwrap();
    Wide::bulk_insert_on(&mut rows, &mut tx)
        .await
        .expect("chunked bulk on a transaction");
    tx.commit().await.unwrap();
    let ids: Vec<i64> = rows
        .iter()
        .map(|r| *r.id.get().expect("read back"))
        .collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "keys in input order");
    assert_eq!(Wide::objects().count(&pool).await.unwrap(), 12_000);

    // The last row repeats the first key, so only the final chunk fails.
    let mut fixed: Vec<WideFixed> = (0..10_000_i64)
        .map(|n| WideFixed {
            id: n,
            a: n,
            b: n,
            c: n,
            d: n,
            e: n,
            f: n,
        })
        .collect();
    fixed.last_mut().unwrap().id = 0;
    WideFixed::bulk_insert_on(&mut fixed, &pool)
        .await
        .expect_err("duplicate key in the last chunk");
    assert_eq!(
        WideFixed::objects().count(&pool).await.unwrap(),
        0,
        "earlier chunks rolled back"
    );
}

/// Every row `qs.iterator(2)` yields.
async fn drain(pool: &Pool, qs: rustango::query::QuerySet<Post>) -> Vec<String> {
    let mut it = qs.iterator(2).expect("compile");
    let mut out = Vec::new();
    while let Some(p) = it.next_row(pool).await.expect("chunk") {
        out.push(p.slug);
    }
    out
}

/// `iterator` pages inside the queryset's own limit/offset, and a set
/// operation's chunk window lands on the merged result.
async fn iterator_keeps_the_queryset_window(pool: &Pool) {
    for n in 0..10 {
        post(&format!("p{n:02}"), None)
            .insert(pool)
            .await
            .expect("seed");
    }
    let by_id = || Post::objects().order_by(&[("id", false)]);
    assert_eq!(
        drain(pool, by_id().limit(5).offset(2)).await,
        ["p02", "p03", "p04", "p05", "p06"]
    );
    let union = || {
        Post::objects()
            .filter("slug__lt", "p03")
            .union(Post::objects().filter("slug__gt", "p06"))
            .order_by(&[("slug", false)])
    };
    assert_eq!(
        drain(pool, union()).await,
        ["p00", "p01", "p02", "p07", "p08", "p09"]
    );
    assert_eq!(
        drain(pool, union().limit(3).offset(1)).await,
        ["p01", "p02", "p07"]
    );
}

/// An empty `And` is TRUE wherever it nests.
async fn nested_empty_and_is_true(pool: &Pool) {
    seed(pool, &[("a", "apple"), ("b", "banana")]).await;
    let slug = |s: &str| WhereExpr::Predicate(Filter::new("slug", Op::Eq, s));
    let count = |e: WhereExpr| async move {
        let qs = Post::objects().filter("title__ne", "x").where_raw(e);
        qs.count(pool).await.expect("count")
    };
    assert_eq!(count(WhereExpr::And(vec![])).await, 2, "AND ()");
    let or = WhereExpr::Or(vec![WhereExpr::And(vec![]), slug("zz")]);
    assert_eq!(count(or).await, 2, "TRUE OR x");
    let and = WhereExpr::And(vec![slug("a"), WhereExpr::And(vec![])]);
    assert_eq!(count(and).await, 1, "x AND TRUE");
    let not = WhereExpr::Not(Box::new(WhereExpr::And(vec![])));
    assert_eq!(count(not).await, 0, "NOT TRUE");
}

/// The MySQL / SQLite `distinct_on` fallback kept joined columns and
/// ordered by relation and unprojected columns.
async fn distinct_on_keeps_join_columns_and_order(pool: &Pool) {
    seed_meas(pool, 1, "2024-01-01T00:00:00Z").await;
    seed_meas(pool, 2, "2024-01-02T00:00:00Z").await;
    let first = Meas::objects()
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("meas")[0]
        .id;
    Reading {
        id: Auto::default(),
        meas: ForeignKey::new(first.get().copied().expect("id")),
    }
    .insert(pool)
    .await
    .expect("second reading");
    let per_meas = || {
        Reading::objects().distinct_on(&["meas"]).order_by(&[
            ("meas", true),
            ("meas__n", false),
            ("id", true),
        ])
    };
    let rows = per_meas()
        .select_related("meas")
        .fetch(pool)
        .await
        .expect("select_related");
    let ns: Vec<i64> = rows
        .iter()
        .map(|r| r.meas.value().expect("loaded").n)
        .collect();
    assert_eq!(ns, [2, 1]);
    let metas = per_meas()
        .values_list(&["meas"])
        .fetch(pool)
        .await
        .expect("values_list");
    assert_eq!(metas.len(), 2);
}

async fn setup(pool: &Pool) {
    fresh_table::<Code>(pool).await;
    fresh_table::<Post>(pool).await;
    fresh_table::<Blob>(pool).await;
    matrix::drop_table(pool, Reading::SCHEMA.table).await;
    fresh_table::<Meas>(pool).await;
    fresh_table::<Stamp>(pool).await;
    fresh_table::<Reading>(pool).await;
    fresh_table::<Noted>(pool).await;
    fresh_table::<Account>(pool).await;
    matrix::drop_table(pool, Entry::SCHEMA.table).await;
    fresh_table::<Acct>(pool).await;
    fresh_table::<Entry>(pool).await;
    fresh_table::<TextKey>(pool).await;
    fresh_table::<LongText>(pool).await;
}

async fn posts(pool: &Pool) -> Vec<Post> {
    Post::objects()
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("fetch posts")
}

/// The PK a single-row insert reports, whatever the backend's shape.
fn reported_id(r: InsertReturningPool) -> i64 {
    #[allow(unused_imports)]
    use rustango::sql::sqlx::Row as _;
    #[allow(unreachable_patterns)]
    match r {
        #[cfg(feature = "postgres")]
        InsertReturningPool::PgRow(row) => row.try_get("id").expect("id"),
        #[cfg(feature = "mysql")]
        InsertReturningPool::MySqlAutoId(id) => id,
        #[cfg(feature = "sqlite")]
        InsertReturningPool::SqliteRow(row) => row.try_get("id").expect("id"),
        _ => unreachable!(),
    }
}

/// MySQL wrote `id = id`, so a model without an `id` column failed.
async fn insert_or_ignore_on_a_natural_pk(pool: &Pool) {
    let mut first = Code {
        code: "a".into(),
        n: 1,
    };
    assert!(first.insert_or_ignore(pool).await.expect("first insert"));
    let mut dup = Code {
        code: "a".into(),
        n: 2,
    };
    assert!(
        !dup.insert_or_ignore(pool).await.expect("duplicate insert"),
        "a skipped row must report false"
    );
    let rows: Vec<Code> = Code::objects().fetch(pool).await.expect("fetch");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].n, 1, "the duplicate must not overwrite");
}

/// MySQL counted the skip as an affected row and said true.
async fn insert_or_ignore_reports_a_skip_on_an_auto_pk(pool: &Pool) {
    assert!(post("x", None)
        .insert_or_ignore(pool)
        .await
        .expect("insert"));
    assert!(
        !post("x", None).insert_or_ignore(pool).await.expect("dup"),
        "a skipped row must report false"
    );
    assert_eq!(Post::objects().count(pool).await.expect("count"), 1);

    // A skip returns no row, as an empty RETURNING does.
    let q = InsertQuery::new(
        Post::SCHEMA,
        vec!["slug", "title"],
        vec![SqlValue::from("x"), SqlValue::from("again")],
    )
    .returning(vec!["id"])
    .on_conflict(ConflictClause::DoNothing);
    let got = sql::insert_returning_pool(&q, pool).await;
    assert!(is_row_not_found(&got), "{got:?}");
}

fn is_row_not_found<T>(r: &Result<T, ExecError>) -> bool {
    matches!(r, Err(ExecError::Driver(sqlx::Error::RowNotFound)))
}

/// A skip in a transaction is `RowNotFound`, and the skip's MySQL session
/// id must not leak into the next insert's reported PK.
async fn skip_in_a_tx_leaves_no_stale_id(pool: &Pool) {
    post("x", None).insert(pool).await.expect("seed");
    let skip = InsertQuery::new(
        Post::SCHEMA,
        vec!["slug", "title"],
        vec![SqlValue::from("x"), SqlValue::from("again")],
    )
    .returning(vec!["id"])
    .on_conflict(ConflictClause::DoNothing);
    let explicit = InsertQuery::new(
        Post::SCHEMA,
        vec!["id", "slug", "title"],
        vec![SqlValue::I64(50), SqlValue::from("y"), SqlValue::from("y")],
    )
    .returning(vec!["id"]);
    let mut tx = sql::transaction_pool(pool).await.expect("begin");
    let got = sql::insert_returning_tx(&skip, &mut tx).await;
    assert!(is_row_not_found(&got), "{got:?}");
    let r = sql::insert_returning_tx(&explicit, &mut tx)
        .await
        .expect("explicit pk");
    assert_eq!(reported_id(r), 50, "the explicit PK, not a stale id");
    tx.commit().await.expect("commit");
}

/// MySQL's LAST_INSERT_ID() named a stale row after an update.
async fn upsert_reports_the_updated_row(pool: &Pool) {
    post("a", None).insert(pool).await.expect("seed a");
    post("b", None).insert(pool).await.expect("seed b");
    let a_id = posts(pool).await[0].id.get().copied().expect("a id");

    let q = InsertQuery::new(
        Post::SCHEMA,
        vec!["slug", "title"],
        vec![SqlValue::from("a"), SqlValue::from("A2")],
    )
    .returning(vec!["id"])
    .on_conflict(ConflictClause::do_update(vec!["slug"], vec!["title"]));
    let r = sql::insert_returning_pool(&q, pool).await.expect("upsert");
    assert_eq!(reported_id(r), a_id, "the id must name the updated row");
    assert_eq!(posts(pool).await[0].title, "A2");
}

fn post_rows(rows: &[(&str, &str)]) -> BulkInsertQuery {
    let rows = rows
        .iter()
        .map(|(s, t)| vec![SqlValue::from(*s), SqlValue::from(*t)])
        .collect();
    BulkInsertQuery::new(Post::SCHEMA, vec!["slug", "title"], rows)
}

/// MySQL failed with 1869 when two rows of one batch collided.
async fn batch_conflicts_inside_one_insert(pool: &Pool) {
    let mysql = pool.dialect().kind() == DialectKind::Mysql;
    // Exact duplicates: the first row wins on every backend.
    let q = post_rows(&[("x", "1"), ("x", "2"), ("y", "3")]).on_conflict_do_nothing();
    sql::bulk_insert_pool(&q, pool)
        .await
        .expect("do nothing, exact duplicates");
    let got: Vec<(String, String)> = posts(pool)
        .await
        .into_iter()
        .map(|p| (p.slug, p.title))
        .collect();
    assert_eq!(got, [("x".into(), "1".into()), ("y".into(), "3".into())]);

    // Case variants collide only under MySQL's ci collation.
    let q = post_rows(&[("c", "1"), ("C", "2")]).on_conflict_do_nothing();
    sql::bulk_insert_pool(&q, pool)
        .await
        .expect("do nothing, case variants");
    let q = post_rows(&[("d", "1"), ("D", "2")]).on_conflict_do_update(&["slug"], &["title"]);
    sql::bulk_insert_pool(&q, pool)
        .await
        .expect("do update, case variants");
    // The PK's insert id rides in the `slug` assignment; it must still get the new value.
    let q = post_rows(&[("e", "1"), ("E", "2"), ("x", "9")])
        .on_conflict_do_update(&["slug"], &["slug", "title"]);
    sql::bulk_insert_pool(&q, pool)
        .await
        .expect("do update of the conflict column");
    let got: Vec<(String, String)> = posts(pool)
        .await
        .into_iter()
        .map(|p| (p.slug, p.title))
        .collect();
    let want: Vec<(&str, &str)> = if mysql {
        vec![("x", "9"), ("y", "3"), ("c", "1"), ("d", "2"), ("E", "2")]
    } else {
        vec![
            ("x", "9"),
            ("y", "3"),
            ("c", "1"),
            ("C", "2"),
            ("d", "1"),
            ("D", "2"),
            ("e", "1"),
            ("E", "2"),
        ]
    };
    let got: Vec<(&str, &str)> = got.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
    assert_eq!(got, want);
}

/// PG typed an all-NULL VALUES column as text.
async fn bulk_update_sets_null_in_every_row(pool: &Pool) {
    post("a", Some(5)).insert(pool).await.expect("seed a");
    post("b", Some(6)).insert(pool).await.expect("seed b");
    let mut rows = posts(pool).await;
    for r in &mut rows {
        r.parent_id = None;
    }
    let n = Post::bulk_update(&rows, &["parent_id"], pool)
        .await
        .expect("bulk_update to NULL");
    assert_eq!(n, 2);
    assert!(posts(pool).await.iter().all(|p| p.parent_id.is_none()));
}

/// Each row gets its own values; MariaDB has no `VALUES ROW(…)`.
async fn bulk_update_writes_each_rows_values(pool: &Pool) {
    post("a", None).insert(pool).await.expect("seed a");
    post("b", Some(1)).insert(pool).await.expect("seed b");
    let mut rows = posts(pool).await;
    for r in &mut rows {
        r.title = format!("t-{}", r.slug);
        r.parent_id = (r.slug == "a").then_some(7);
    }
    let n = Post::bulk_update(&rows, &["title", "parent_id"], pool)
        .await
        .expect("bulk_update");
    assert_eq!(n, 2);
    let got: Vec<(String, Option<i64>)> = posts(pool)
        .await
        .into_iter()
        .map(|p| (p.title, p.parent_id))
        .collect();
    assert_eq!(got, vec![("t-a".into(), Some(7)), ("t-b".into(), None)]);
}

/// Seed `(slug, title)` rows in order.
async fn seed(pool: &Pool, rows: &[(&str, &str)]) {
    for (slug, title) in rows {
        let mut p = post(slug, None);
        p.title = (*title).into();
        p.insert(pool).await.expect("seed");
    }
}

fn slugs(rows: &[Post]) -> Vec<&str> {
    let mut out: Vec<&str> = rows.iter().map(|p| p.slug.as_str()).collect();
    out.sort_unstable();
    out
}

/// `<table>.id = <alias>.id`, for a derived-table join on the PK.
fn same_id(alias: &'static str) -> WhereExpr {
    WhereExpr::ExprCompare {
        lhs: aliased(alias, "id"),
        op: Op::Eq,
        rhs: aliased("orm_dialect_tri_post", "id"),
    }
}

/// A union's first branch dropped its derived-table join.
async fn union_keeps_the_first_branch_join(pool: &Pool) {
    seed(pool, &[("a", "a"), ("b", "b"), ("c", "c")]).await;
    let only_a = Post::objects().filter("slug", "a").compile().expect("sub");
    let rows = Post::objects()
        .join_sub(only_a, "s", same_id("s"))
        .union(Post::objects().filter("slug", "b"))
        .fetch(pool)
        .await
        .expect("union");
    assert_eq!(slugs(&rows), ["a", "b"]);
}

/// `values_list_flat` on a union projected only part of it.
async fn union_values_list_flat_in_a_subquery(pool: &Pool) {
    seed(pool, &[("a", "a"), ("b", "b"), ("c", "c")]).await;
    let ids = Post::objects()
        .filter("slug", "a")
        .union(Post::objects().filter("slug", "b"))
        .values_list_flat("id")
        .compile()
        .expect("ids");
    let rows = Post::objects()
        .where_in_subquery("id", ids)
        .fetch(pool)
        .await
        .expect("IN (union)");
    assert_eq!(slugs(&rows), ["a", "b"]);
}

/// A paginated union counted its first branch only.
async fn paginated_union_counts_every_branch(pool: &Pool) {
    seed(pool, &[("a", "a"), ("b", "b"), ("c", "c")]).await;
    let qs = Post::objects()
        .filter("slug", "a")
        .union(Post::objects().filter("slug", "b"))
        .order_by(&[("id", false)])
        .limit(1);
    let page = sql::fetch_paginated_pool(qs, pool)
        .await
        .expect("paginated union");
    assert_eq!(page.total, 2, "the total spans both branches");
    assert_eq!(slugs(&page.rows), ["a"]);
}

/// A union's page with an offset still counts every branch.
async fn paginated_union_with_an_offset(pool: &Pool) {
    seed(pool, &[("a", "a"), ("b", "b"), ("c", "c")]).await;
    let union = || {
        Post::objects()
            .filter("slug", "a")
            .union(Post::objects().filter("slug", "b"))
            .union(Post::objects().filter("slug", "c"))
            .order_by(&[("id", false)])
    };
    let page = sql::fetch_paginated_pool(union().offset(1).limit(1), pool)
        .await
        .expect("offset + limit");
    assert_eq!(page.total, 3);
    assert_eq!(slugs(&page.rows), ["b"]);
    // SQLite needs a LIMIT before OFFSET.
    let page = sql::fetch_paginated_pool(union().offset(1), pool)
        .await
        .expect("offset only");
    assert_eq!(page.total, 3);
    assert_eq!(slugs(&page.rows), ["b", "c"]);
}

/// A union's first branch dropped its DISTINCT.
async fn union_all_keeps_the_first_branch_distinct(pool: &Pool) {
    seed(pool, &[("a", "apple"), ("b", "apple"), ("c", "banana")]).await;
    let mut titles = Post::objects()
        .filter("title", "apple")
        .distinct()
        .union_all(Post::objects().filter("slug", "c"))
        .values_list(&["title"])
        .fetch(pool)
        .await
        .expect("union all");
    titles.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(
        titles,
        [
            vec![SqlValue::from("apple")],
            vec![SqlValue::from("banana")]
        ]
    );
}

/// The MySQL / SQLite `distinct_on` fallback dropped search and
/// derived-table joins.
async fn distinct_on_keeps_search_and_derived_joins(pool: &Pool) {
    seed(pool, &[("a", "apple"), ("b", "apple"), ("c", "banana")]).await;
    let by_title = || {
        Post::objects()
            .distinct_on(&["title"])
            .order_by(&[("title", false), ("id", false)])
    };

    let mut q = by_title().compile().expect("compile");
    q.search = Some(SearchClause::new(vec!["title"], "ban"));
    let rows: Vec<Post> = sql::select_rows_pool(&q, pool).await.expect("search");
    assert_eq!(slugs(&rows), ["c"]);

    let only_b = Post::objects().filter("slug", "b").compile().expect("sub");
    let rows = by_title()
        .join_sub(only_b, "s", same_id("s"))
        .fetch(pool)
        .await
        .expect("join");
    assert_eq!(slugs(&rows), ["b"]);
}

/// A DISTINCT page counted the rows before DISTINCT.
async fn paginated_distinct_counts_distinct_rows(pool: &Pool) {
    seed_meas(pool, 1, "2024-01-01T00:00:00Z").await;
    seed_meas(pool, 2, "2024-01-02T00:00:00Z").await;
    let first = Meas::objects().fetch(pool).await.expect("meas")[0].id;
    Reading {
        id: Auto::default(),
        meas: ForeignKey::new(first.get().copied().expect("id")),
    }
    .insert(pool)
    .await
    .expect("second reading");
    // Joined to its 3 readings, the 2 measurements are 3 rows before DISTINCT.
    let readings = Reading::objects().compile().expect("sub");
    let on = WhereExpr::ExprCompare {
        lhs: aliased("r", "meas"),
        op: Op::Eq,
        rhs: aliased("orm_dialect_tri_meas", "id"),
    };
    let qs = Meas::objects()
        .join_sub(readings, "r", on)
        .distinct()
        .order_by(&[("id", false)])
        .limit(1);
    let page = sql::fetch_paginated_pool(qs, pool)
        .await
        .expect("paginated distinct");
    assert_eq!((page.total, page.rows.len()), (2, 1));

    // The count subquery repeats the WHERE binds; swapped, `n >= 3 AND n <= 2`.
    seed_meas(pool, 3, "2024-01-03T00:00:00Z").await;
    let second = Meas::objects()
        .filter("n", 2_i64)
        .fetch(pool)
        .await
        .expect("n=2")[0]
        .id;
    Reading {
        id: Auto::default(),
        meas: ForeignKey::new(second.get().copied().expect("id")),
    }
    .insert(pool)
    .await
    .expect("another reading");
    let readings = Reading::objects().compile().expect("sub");
    let on = WhereExpr::ExprCompare {
        lhs: aliased("r", "meas"),
        op: Op::Eq,
        rhs: aliased("orm_dialect_tri_meas", "id"),
    };
    let qs = Meas::objects()
        .join_sub(readings, "r", on)
        .filter_op("n", Op::Gte, 2_i64)
        .filter_op("n", Op::Lte, 3_i64)
        .distinct()
        .order_by(&[("id", false)])
        .offset(1)
        .limit(1);
    let page = sql::fetch_paginated_pool(qs, pool)
        .await
        .expect("filtered distinct page");
    let ns: Vec<i64> = page.rows.iter().map(|m| m.n).collect();
    assert_eq!((page.total, ns), (2, vec![3]));

    seed(pool, &[("a", "apple"), ("b", "apple"), ("c", "banana")]).await;
    let qs = Post::objects()
        .distinct_on(&["title"])
        .order_by(&[("title", false), ("id", false)])
        .limit(1);
    let page = sql::fetch_paginated_pool(qs, pool)
        .await
        .expect("paginated distinct_on");
    assert_eq!((page.total, slugs(&page.rows)), (2, vec!["a"]));
}

/// `paginate()` sent no ORDER BY, so a page followed heap order.
async fn paginate_orders_by_pk(pool: &Pool) {
    seed(pool, &[("a", "a"), ("b", "b"), ("c", "c")]).await;
    // An UPDATE moves the row to the end of a PostgreSQL heap.
    let mut a = posts(pool).await.remove(0);
    a.title = "a2".into();
    a.save(pool).await.expect("update a");
    let (rows, total) = Post::objects()
        .paginate(1, 2, pool)
        .await
        .expect("paginate");
    assert_eq!(total, 3);
    let got: Vec<&str> = rows.iter().map(|p| p.slug.as_str()).collect();
    assert_eq!(got, ["a", "b"], "the first page is the two lowest PKs");
}

/// `values()` read a Uuid or bytes column as Null (SQLite and PG)
/// or a Uuid as text (MySQL).
async fn values_decode_uuid_and_bytes(pool: &Pool) {
    let tok = uuid::uuid!("6f1c2a4e-9b7d-4c3a-8e21-0d5f4b6a7c89");
    let mut b = Blob {
        id: Auto::default(),
        token: tok,
        data: vec![0, 1, 255],
    };
    b.insert(pool).await.expect("seed");
    let want = [SqlValue::Uuid(tok), SqlValue::Binary(vec![0, 1, 255])];

    let list = Blob::objects()
        .values_list(&["token", "data"])
        .fetch(pool)
        .await
        .expect("values_list");
    assert_eq!(list, [want.to_vec()]);

    let dict = Blob::objects()
        .values_dict(&["token", "data"])
        .fetch(pool)
        .await
        .expect("values_dict");
    assert_eq!(dict[0]["token"], want[0]);
    assert_eq!(dict[0]["data"], want[1]);

    let agg = Blob::objects()
        .values(&["token"])
        .annotate("n", AggregateExpr::Count(None))
        .fetch(pool)
        .await
        .expect("aggregate");
    assert_eq!(agg[0]["token"], want[0]);
}

/// Search and `__icontains` on an int or UUID column failed on PG.
async fn ilike_on_int_and_uuid_columns(pool: &Pool) {
    let mut ids = Vec::new();
    for tok in [
        uuid::uuid!("6f1c2a4e-9b7d-4c3a-8e21-0d5f4b6a7c89"),
        uuid::uuid!("00000000-0000-4000-8000-000000000000"),
    ] {
        let mut b = Blob {
            id: Auto::default(),
            token: tok,
            data: vec![],
        };
        b.insert(pool).await.expect("seed");
        ids.push(*b.id.get().expect("id"));
    }
    let got = |rows: Vec<Blob>| -> Vec<i64> { rows.iter().map(|b| *b.id.get().unwrap()).collect() };

    for (col, query, want) in [
        ("id", ids[1].to_string(), ids[1]),
        ("token", "2A4E-9B7D".to_owned(), ids[0]),
    ] {
        let mut q = Blob::objects().compile().expect("compile");
        q.search = Some(SearchClause::new(vec![col], query.clone()));
        let rows = sql::select_rows_pool(&q, pool).await;
        assert_eq!(got(rows.expect("search")), [want], "search {col}");

        // The lookup builder rejects a string on these fields; the IR does not.
        let mut q = Blob::objects().compile().expect("compile");
        q.where_clause =
            WhereExpr::Predicate(Filter::new(col, Op::ILikeEscaped, format!("%{query}%")));
        let rows = sql::select_rows_pool(&q, pool).await;
        assert_eq!(got(rows.expect("ilike")), [want], "ilike {col}");
    }
}

/// Case-sensitive LIKE, and any LIKE through a relation, on an
/// int or UUID column failed on PG.
async fn like_on_int_and_uuid_columns(pool: &Pool) {
    seed_meas(pool, 14, "2024-01-06T10:00:00Z").await;
    seed_meas(pool, 20, "2024-01-06T11:00:00Z").await;
    let n = Meas::objects()
        .where_(rustango::query::Q::like("n", "%4%"))
        .count(pool)
        .await;
    assert_eq!(n.expect("Q::like"), 1);
    for key in ["meas__n__contains", "meas__n__icontains"] {
        let n = Reading::objects().filter(key, "4").count(pool).await;
        assert_eq!(n.expect(key), 1, "{key}");
    }

    let tok = uuid::uuid!("6f1c2a4e-9b7d-4c3a-8e21-0d5f4b6a7c89");
    let mut b = Blob {
        id: Auto::default(),
        token: tok,
        data: vec![],
    };
    b.insert(pool).await.expect("seed");
    let mut q = Blob::objects().compile().expect("compile");
    q.where_clause = WhereExpr::Predicate(Filter::new("token", Op::Like, "%2a4e-9b7d%"));
    let rows: Result<Vec<Blob>, _> = sql::select_rows_pool(&q, pool).await;
    assert_eq!(rows.expect("like uuid").len(), 1);
}

/// MySQL inlined the delimiter with only `'` doubled, so a `\`
/// broke the statement.
async fn string_agg_delimiter_with_backslash(pool: &Pool) {
    seed(pool, &[("a", "x"), ("b", "y")]).await;
    for delim in ["\\", "\\'), x", "'\\'"] {
        let rows = Post::objects()
            .aggregate()
            .values(&[])
            .annotate(
                "t",
                AggregateExpr::string_agg_ordered("title", delim, &[("title", false)]),
            )
            .fetch(pool)
            .await
            .expect("string_agg");
        assert_eq!(
            rows[0]["t"],
            SqlValue::String(format!("x{delim}y")),
            "{delim}"
        );
    }
}

/// A comment ending in `\` must create the table and read back as written.
async fn comment_with_backslash(pool: &Pool) {
    if pool.dialect().kind() != DialectKind::Mysql {
        return; // `setup` already created the table on every backend.
    }
    let sql = format!(
        "SELECT CAST(COLUMN_COMMENT AS CHAR) FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {} AND COLUMN_NAME = 'n'",
        pool.dialect().placeholder(1)
    );
    let got: Vec<(String,)> = sql::raw_query_pool(
        &sql,
        vec![SqlValue::String(Noted::SCHEMA.table.into())],
        pool,
    )
    .await
    .expect("read comment");
    assert_eq!(got, [("C:\\path 'q' \\'\\".to_owned(),)]);
}

/// `values()` read date and timestamp cells as Null on PG and MySQL.
async fn values_decode_dates_and_timestamps(pool: &Pool) {
    if pool.dialect().kind() == DialectKind::Sqlite {
        return; // SQLite stores both as text.
    }
    seed_meas(pool, 0, "2024-01-06T12:30:00Z").await;
    let dict = Meas::objects()
        .values_dict(&["at", "taken_on"])
        .fetch(pool)
        .await
        .expect("values_dict");
    let at: DateTime<Utc> = "2024-01-06T12:30:00Z".parse().unwrap();
    assert_eq!(dict[0]["at"], SqlValue::DateTime(at));
    assert_eq!(dict[0]["taken_on"], SqlValue::Date(at.date_naive()));
}

/// MySQL's `/` gave 3.5 for two integers, stored as 4.
async fn integer_division_truncates(pool: &Pool) {
    seed_meas(pool, 7, "2024-01-01T00:00:00Z").await;
    let half = Expr::BinOp {
        left: Box::new(Expr::Column("n")),
        op: BinOp::Div,
        right: Box::new(Expr::Literal(SqlValue::I64(2))),
    };
    Meas::objects()
        .update()
        .set_expr("n", half)
        .execute(pool)
        .await
        .expect("update");
    let rows: Vec<Meas> = Meas::objects().fetch(pool).await.expect("fetch");
    assert_eq!(rows[0].n, 3);
}

/// PostgreSQL's `__second` rounded 59.7 up to 60.
async fn second_lookup_truncates(pool: &Pool) {
    seed_meas(pool, 0, "2024-01-01T10:00:59.7Z").await;
    let n = Meas::objects()
        .filter("at__second", 59_i64)
        .count(pool)
        .await
        .expect("count");
    assert_eq!(n, 1);
}

/// A date lookup across a relation reads the joined column.
async fn relation_date_lookup(pool: &Pool) {
    seed_meas(pool, 0, "2024-01-06T23:30:00Z").await;
    let day = NaiveDate::from_ymd_opt(2024, 1, 6).unwrap();
    for (key, v) in [
        ("meas__at__date", SqlValue::Date(day)),
        ("meas__at__hour", SqlValue::I64(23)),
        ("meas__taken_on__day", SqlValue::I64(6)),
    ] {
        let n = Reading::objects().filter(key, v).count(pool).await;
        assert_eq!(n.expect("count"), 1, "{key}");
    }
}

/// MySQL's upsert fired on any unique key, so a username clash
/// updated another row.
async fn upsert_never_updates_a_row_of_another_unique_key(pool: &Pool) {
    for (email, username) in [("a@x", "alice"), ("b@x", "bob")] {
        Account {
            id: Auto::default(),
            email: email.into(),
            username: username.into(),
            note: String::new(),
        }
        .insert(pool)
        .await
        .expect("seed account");
    }
    let q = InsertQuery::new(
        Account::SCHEMA,
        vec!["email", "username", "note"],
        vec![
            SqlValue::from("new@x"),
            SqlValue::from("bob"),
            SqlValue::from("changed"),
        ],
    )
    .on_conflict(ConflictClause::do_update(vec!["email"], vec!["note"]));
    let r = sql::insert_pool(&q, pool).await;
    assert!(r.is_err(), "a username clash is not an email conflict");
    let bob: Vec<Account> = Account::objects()
        .filter("username", "bob")
        .fetch(pool)
        .await
        .expect("fetch bob");
    assert_eq!((bob[0].email.as_str(), bob[0].note.as_str()), ("b@x", ""));
}

/// MySQL cut `GROUP_CONCAT` at 1024 bytes.
async fn string_agg_is_not_capped(pool: &Pool) {
    let title = "t".repeat(60);
    for i in 0..30 {
        let mut p = post(&format!("s{i:02}"), None);
        p.title = title.clone();
        p.insert(pool).await.expect("seed");
    }
    let rows = Post::objects()
        .aggregate()
        .values(&[])
        .annotate(
            "t",
            AggregateExpr::string_agg_ordered("title", ",", &[("title", false)]),
        )
        .fetch(pool)
        .await
        .expect("string_agg");
    let SqlValue::String(s) = &rows[0]["t"] else {
        panic!("not a string: {:?}", rows[0]["t"]);
    };
    assert_eq!(s.len(), 30 * 60 + 29);
}

/// MariaDB ignores the `SET_VAR` hint and cut `GROUP_CONCAT` at 1 MiB.
async fn string_agg_passes_one_mebibyte(pool: &Pool) {
    let chunk = 400_000;
    for c in ['a', 'b', 'c'] {
        let mut row = LongText {
            id: Auto::default(),
            body: c.to_string().repeat(chunk),
        };
        row.insert(pool).await.expect("seed");
    }
    let rows = LongText::objects()
        .aggregate()
        .values(&[])
        .annotate(
            "t",
            AggregateExpr::string_agg_ordered("body", ",", &[("body", false)]),
        )
        .fetch(pool)
        .await
        .expect("string_agg");
    let SqlValue::String(s) = &rows[0]["t"] else {
        panic!("not a string: {:?}", rows[0]["t"]);
    };
    assert_eq!(s.len(), 3 * chunk + 2, "over 1 MiB, uncut");
}

/// MySQL's `NOW()` and `CAST(.. AS DATETIME/TIME)` dropped the fraction.
async fn now_and_casts_keep_fractional_seconds(pool: &Pool) {
    use chrono::Timelike as _;
    seed_meas(pool, 0, "2024-01-01T10:00:00.5Z").await;
    let same = WhereExpr::ExprCompare {
        lhs: Expr::Cast {
            expr: Box::new(Expr::Column("at")),
            ty: FieldType::DateTime,
        },
        op: Op::Eq,
        rhs: Expr::Column("at"),
    };
    let n = Meas::objects().where_raw(same).count(pool).await;
    assert_eq!(n.expect("count"), 1, "CAST to DateTime keeps the fraction");
    let t = chrono::NaiveTime::from_hms_micro_opt(10, 0, 0, 250_000).unwrap();
    let time = WhereExpr::ExprCompare {
        lhs: Expr::Cast {
            expr: Box::new(Expr::Literal(SqlValue::from("10:00:00.250000"))),
            ty: FieldType::Time,
        },
        op: Op::Eq,
        rhs: Expr::Literal(SqlValue::Time(t)),
    };
    let n = Meas::objects().where_raw(time).count(pool).await;
    assert_eq!(n.expect("count"), 1, "CAST to Time keeps the fraction");
    // A whole-second NOW() three times in a row means the fraction is gone.
    let mut fractions = Vec::new();
    for _ in 0..3 {
        Meas::objects()
            .update()
            .set_expr("at", now())
            .execute(pool)
            .await
            .expect("set now()");
        let rows: Vec<Meas> = Meas::objects().fetch(pool).await.expect("fetch");
        fractions.push(rows[0].at.nanosecond());
        // SQLite counts milliseconds: without a pause all three can be `.000`.
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    assert!(
        fractions.iter().any(|f| *f != 0),
        "NOW() fraction: {fractions:?}"
    );
}

/// `now()` compares with bound UTC datetimes in a session whose time zone
/// is not UTC: MySQL's `NOW()` gave the session's local time.
async fn now_is_utc_in_a_non_utc_session(pool: &Pool) {
    let hour_ago = Utc::now() - chrono::Duration::hours(1);
    seed_meas(pool, 0, &hour_ago.to_rfc3339()).await;
    // (zone, reset): sqlx never resets a session variable on release.
    let zone = match pool.dialect().kind() {
        DialectKind::Mysql => Some(("SET time_zone = '-05:00'", Some("SET time_zone = '+00:00'"))),
        DialectKind::Postgres => Some(("SET LOCAL TIME ZONE '-05:00'", None)),
        _ => None,
    };
    let mut tx = sql::write_transaction(pool).await.expect("begin");
    if let Some((set, _)) = zone {
        raw_execute_tx(set, Vec::new(), &mut tx)
            .await
            .expect("set zone");
    }
    let past = WhereExpr::ExprCompare {
        lhs: Expr::Column("at"),
        op: Op::Lt,
        rhs: now(),
    };
    let n = Meas::objects().where_raw(past).count_on(&mut tx).await;
    if let Some((_, Some(reset))) = zone {
        raw_execute_tx(reset, Vec::new(), &mut tx)
            .await
            .expect("reset zone");
    }
    tx.rollback().await.expect("rollback");
    assert_eq!(n.expect("count"), 1, "an hour ago is before now()");
}

/// A `now()` column default stores UTC in a session whose time zone is not
/// UTC: MySQL's `CURRENT_TIMESTAMP` gave the session's local time.
async fn now_default_is_utc_in_a_non_utc_session(pool: &Pool) {
    let zone = match pool.dialect().kind() {
        DialectKind::Mysql => Some(("SET time_zone = '+05:00'", Some("SET time_zone = '+00:00'"))),
        DialectKind::Postgres => Some(("SET LOCAL TIME ZONE '+05:00'", None)),
        _ => None,
    };
    let before = Utc::now();
    let mut tx = sql::write_transaction(pool).await.expect("begin");
    if let Some((set, _)) = zone {
        raw_execute_tx(set, Vec::new(), &mut tx)
            .await
            .expect("set zone");
    }
    let q = InsertQuery::new(Stamp::SCHEMA, vec!["n"], vec![SqlValue::I64(1)]);
    sql::insert_tx(&q, &mut tx).await.expect("insert");
    if let Some((_, Some(reset))) = zone {
        raw_execute_tx(reset, Vec::new(), &mut tx)
            .await
            .expect("reset zone");
    }
    tx.commit().await.expect("commit");
    let at = Stamp::objects().fetch(pool).await.expect("fetch")[0].at;
    let drift = (at - before).num_seconds().abs();
    assert!(drift < 60, "default {at} is {drift}s from UTC now {before}");
}

/// SQLite bound a Decimal as text, which no number ever exceeds.
async fn decimal_compares_with_expressions(pool: &Pool) {
    seed_meas(pool, 100, "2024-01-01T00:00:00Z").await;
    seed_meas(pool, 105, "2024-01-01T00:00:00Z").await;
    let rows = Meas::objects()
        .aggregate()
        .group_by("taken_on")
        .annotate("total", aggregates::sum("n").into())
        .filter("total", Op::Gt, Decimal::from(200))
        .fetch(pool)
        .await
        .expect("having sum > decimal");
    assert_eq!(rows.len(), 1, "SUM(n) = 205 > 200");
    let d = |n: i64| SqlValue::Decimal(Decimal::from(n));
    let two = |a, b| SqlValue::List(vec![d(a), d(b)]);
    for (op, value, want) in [
        (Op::Gte, d(206), 0),
        (Op::Lt, d(206), 1),
        (Op::Eq, d(205), 1),
        (Op::Ne, d(205), 0),
        (Op::In, two(205, 1), 1),
        (Op::NotIn, two(205, 1), 0),
        (Op::Between, two(200, 206), 1),
        (Op::NotBetween, two(200, 206), 0),
    ] {
        // With a default the bound value is on both sides.
        for total in [
            aggregates::sum("n").into(),
            aggregates::sum("n").default(d(0)).into(),
        ] {
            let rows = Meas::objects()
                .aggregate()
                .group_by("taken_on")
                .annotate("total", total)
                .filter("total", op, value.clone())
                .fetch(pool)
                .await
                .expect("having on a decimal");
            assert_eq!(rows.len(), want, "{op:?} {value:?}");
        }
    }
    let doubled = WhereExpr::ExprCompare {
        lhs: Expr::BinOp {
            left: Box::new(Expr::Column("n")),
            op: BinOp::Mul,
            right: Box::new(Expr::Literal(SqlValue::I64(2))),
        },
        op: Op::Gt,
        rhs: Expr::Literal(SqlValue::Decimal(Decimal::new(2015, 1))),
    };
    let n = Meas::objects().where_raw(doubled).count(pool).await;
    assert_eq!(n.expect("count"), 1, "n * 2 > 201.5");
}

/// One group past `i64` fails the read; MySQL gave that group the largest one.
async fn a_group_sum_past_i64_is_an_error(pool: &Pool) {
    let (fits, over) = ("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");
    for (n, at) in [
        (i64::MIN + 1, fits),
        (-1, fits),
        (i64::MIN, over),
        (-1, over),
    ] {
        seed_meas(pool, n, at).await;
    }
    let sums = |n: i64| {
        Meas::objects()
            .filter_op("n", Op::Gt, n)
            .aggregate()
            .group_by("taken_on")
            .annotate("total", aggregates::sum("n").into())
            .order_by(&[("taken_on", false)])
            .fetch(pool)
    };
    let rows = sums(i64::MIN).await.expect("both groups fit");
    let totals: Vec<&SqlValue> = rows.iter().map(|r| &r["total"]).collect();
    assert_eq!(totals, [&SqlValue::I64(i64::MIN), &SqlValue::I64(-1)]);
    let all = Meas::objects()
        .aggregate()
        .group_by("taken_on")
        .annotate("total", aggregates::sum("n").into())
        .fetch(pool)
        .await;
    assert!(all.is_err(), "{all:?}");
}

fn compare(lhs: impl Into<Expr>, op: Op, rhs: impl Into<Expr>) -> WhereExpr {
    WhereExpr::ExprCompare {
        lhs: lhs.into(),
        op,
        rhs: rhs.into(),
    }
}

/// How many posts `lhs = rhs` finds.
async fn posts_where(pool: &Pool, lhs: Expr, rhs: impl Into<Expr>) -> i64 {
    let q = Post::objects().where_raw(compare(lhs, Op::Eq, rhs));
    q.count(pool).await.expect("count")
}

/// PG finds no `lpad(text, bigint, text)`: whole-number arguments are ints.
async fn whole_number_arguments_take_any_integer(pool: &Pool) {
    post("abc", Some(2)).insert(pool).await.expect("post");
    let slug = || F("slug");
    // The same statement each time, so a cached one sees every width.
    for n in [Expr::from(5_i64), 5_i32.into(), 5_i16.into(), 5_i64.into()] {
        let padded = funcs::lpad(slug(), n.clone(), "x");
        assert_eq!(posts_where(pool, padded, "xxabc").await, 1, "lpad {n:?}");
        let padded = funcs::rpad(slug(), n.clone(), "x");
        assert_eq!(posts_where(pool, padded, "abcxx").await, 1, "rpad {n:?}");
    }
    let part = funcs::substr(slug(), 2_i64, 2_i64);
    assert_eq!(posts_where(pool, part, "bc").await, 1, "substr");
    let twice = funcs::repeat(slug(), 2_i64);
    assert_eq!(posts_where(pool, twice, "abcabc").await, 1, "repeat");
    // `parent_id` is a bigint column.
    let twice = funcs::repeat(slug(), F("parent_id"));
    assert_eq!(posts_where(pool, twice, "abcabc").await, 1, "a column");
    let tenth = |n| SqlValue::Decimal(Decimal::new(n, 1));
    let rounded = funcs::round_to(tenth(124), 0_i64);
    assert_eq!(posts_where(pool, rounded, tenth(120)).await, 1, "round_to");
    if pool.dialect().kind() == DialectKind::Postgres {
        let days = |d: i64, h: i64| funcs::make_interval(0_i64, 0_i64, d, h, 0_i64, 0_i64);
        assert_eq!(posts_where(pool, days(1, 0), days(0, 24)).await, 1);
    }
}

/// `SIGN(NULL)` is NULL; SQLite gave 0.
async fn sign_of_null_is_null(pool: &Pool) {
    for (slug, n) in [("a", Some(-7)), ("b", Some(0)), ("c", Some(7)), ("d", None)] {
        post(slug, n).insert(pool).await.expect("post");
    }
    let sign = || funcs::sign(F("parent_id"));
    for n in [-1_i64, 0, 1] {
        assert_eq!(posts_where(pool, sign(), n).await, 1, "sign {n}");
    }
    assert_eq!(posts_where(pool, sign(), SqlValue::Null).await, 1, "NULL");
}

/// PG has only `log(numeric, numeric)`; a float argument found no function.
async fn a_log_in_a_base_takes_a_float(pool: &Pool) {
    if pool.dialect().kind() == DialectKind::Sqlite {
        return; // no math functions in the bundled build
    }
    post("a", None).insert(pool).await.expect("post");
    let near = SqlValue::List(vec![2.999_999_f64.into(), 3.000_001_f64.into()]);
    for (base, x) in [
        (Expr::from(2_i64), Expr::from(8.0_f64)),
        (2.0_f64.into(), 8_i64.into()),
        (2_i64.into(), 8_i64.into()),
    ] {
        let log = funcs::log_with_base(base, x);
        let q = Post::objects().where_raw(compare(log, Op::Between, near.clone()));
        assert_eq!(q.count(pool).await.expect("log"), 1);
    }
}

/// Constants, random numbers and the time functions, by value: a server may
/// take SQL that means something else.
async fn constants_and_time_gaps_have_the_right_value(pool: &Pool) {
    let kind = pool.dialect().kind();
    seed_meas(pool, 1, "2024-01-06T23:30:00Z").await;
    let rows = |lhs: Expr, op, rhs: Expr| {
        let q = Meas::objects().where_raw(compare(lhs, op, rhs));
        async move { q.count(pool).await.expect("count") }
    };
    let near =
        |x: f64| -> Expr { SqlValue::List(vec![(x - 1e-3).into(), (x + 1e-3).into()]).into() };

    let pi = rows(funcs::pi(), Op::Between, near(consts::PI));
    assert_eq!(pi.await, 1, "pi");
    // Each call draws again; only SQLite's are not in [0, 1).
    let drawn = rows(funcs::random(), Op::Ne, funcs::random());
    assert_eq!(drawn.await, 1, "random");
    if kind != DialectKind::Sqlite {
        for (op, bound) in [(Op::Gte, 0.0_f64), (Op::Lt, 1.0)] {
            assert_eq!(rows(funcs::random(), op, bound.into()).await, 1, "{op:?}");
        }
        let e = rows(funcs::exp(1.0_f64), Op::Between, near(consts::E));
        assert_eq!(e.await, 1, "exp");
        let ln = rows(funcs::log(10.0_f64), Op::Between, near(consts::LN_10));
        assert_eq!(ln.await, 1, "log");
    }

    // The later time first is a positive gap.
    let at = |s: &str| s.parse::<DateTime<Utc>>().expect("a time");
    let earlier = at("2024-01-06T22:30:00Z");
    let hours = |h: i64| -> (Op, Expr) {
        match kind {
            DialectKind::Postgres => {
                let gap = funcs::make_interval(0_i64, 0_i64, 0_i64, h, 0_i64, 0_i64);
                (Op::Eq, gap)
            }
            DialectKind::Mysql => (Op::Eq, (h * 3600).into()),
            _ => (Op::Between, near(h as f64 * 3600.0)),
        }
    };
    let (op, gap) = hours(1);
    let age = funcs::age(F("at"), earlier);
    assert_eq!(rows(age, op, gap).await, 1, "age");
    let (op, gap) = hours(-1);
    let age = funcs::age(earlier, F("at"));
    assert_eq!(rows(age, op, gap).await, 1, "a negative age");

    // Two hours east it is the next day. PG reads the sign of an offset the
    // other way round, so it gets the name of a zone.
    let next_day: Expr = match kind {
        DialectKind::Postgres => at("2024-01-07T00:00:00Z").into(),
        _ => "2024-01-07 00:00:00".into(),
    };
    let zone = match kind {
        DialectKind::Postgres => "Europe/Kyiv",
        _ => "+02:00",
    };
    let day = funcs::trunc_with_tz(F("at"), "day", zone);
    assert_eq!(rows(day, Op::Eq, next_day).await, 1, "trunc_with_tz");
}

/// A place and a JSON length are whole, so `/` drops the fraction; MySQL kept it.
async fn a_position_and_a_json_length_divide_whole(pool: &Pool) {
    post("abc", None).insert(pool).await.expect("post");
    let half = funcs::position("c", F("slug")) / 2_i64;
    assert_eq!(posts_where(pool, half, 1_i64).await, 1, "position / 2");
    let half = funcs::json_array_length(serde_json::json!([1, 2, 3])) / 2_i64;
    assert_eq!(posts_where(pool, half, 1_i64).await, 1, "length / 2");
}

/// A CASE condition and a null-safe compare read a column as WHERE does:
/// PG lost its type, so citext minded case and LIKE on a bigint failed.
async fn a_case_condition_keeps_the_column_type(pool: &Pool) {
    let when = |cond: Filter| {
        let one = case().when(WhereExpr::Predicate(cond), 1_i64);
        compare(one.default(0_i64), Op::Eq, 1_i64)
    };
    seed_meas(pool, 14, "2024-01-06T10:00:00Z").await;
    seed_meas(pool, 20, "2024-01-06T11:00:00Z").await;
    let q = Meas::objects().where_raw(when(Filter::new("n", Op::Like, "%4%")));
    assert_eq!(q.count(pool).await.expect("LIKE in CASE"), 1);

    fresh_table::<CiName>(pool).await;
    let name = "bob".to_owned();
    CiName { id: 1, name }.insert(pool).await.expect("name");
    let count = |cond: WhereExpr| CiName::objects().where_raw(cond).count(pool);
    let bob = |op| Filter::new("name", op, "BOB");
    assert_eq!(count(when(bob(Op::Eq))).await.expect("CASE"), 1, "CASE");
    let same = count(WhereExpr::Predicate(bob(Op::IsNotDistinctFrom)));
    assert_eq!(same.await.expect("null-safe"), 1, "IS NOT DISTINCT FROM");
    let same = count(compare(F("name"), Op::IsNotDistinctFrom, "BOB"));
    assert_eq!(same.await.expect("null-safe"), 1, "as an expression");
}

/// The one price, `amount` and `weight` as given.
async fn seed_price(pool: &Pool, amount: Decimal, weight: f64) {
    fresh_table::<Price>(pool).await;
    let price = Price {
        id: 1,
        amount,
        weight,
    };
    price.insert(pool).await.expect("price");
}

async fn prices_where(pool: &Pool, lhs: Expr, rhs: impl Into<Expr>) -> i64 {
    let q = Price::objects().where_raw(compare(lhs, Op::Eq, rhs));
    q.count(pool).await.expect("count")
}

/// SQLite keeps 7.00 as an integer, so `/ 2` gave 3, in an update too.
async fn a_whole_decimal_divides_as_a_decimal(pool: &Pool) {
    seed_price(pool, Decimal::new(700, 2), 7.5).await;
    let half = || F("amount") / 2_i64;
    let want = Decimal::new(35, 1);
    assert_eq!(prices_where(pool, half(), want).await, 1, "7.00 / 2");
    let up = Price::objects().update().set_expr("amount", half());
    up.execute(pool).await.expect("update");
    let got = Price::objects().fetch(pool).await.expect("fetch");
    assert_eq!(got[0].amount, want);
}

/// SQLite cuts both sides of `%`, so it refuses what it would get wrong.
async fn the_rest_of_a_decimal_is_right_or_refused(pool: &Pool) {
    seed_price(pool, Decimal::new(350, 2), 3.5).await;
    if pool.dialect().kind() == DialectKind::Sqlite {
        for column in ["amount", "weight"] {
            let rest = compare(F(column) % 2_i64, Op::Eq, 1_i64);
            let e = Price::objects().where_raw(rest).count(pool).await;
            assert!(e.is_err(), "`%` on {column}: {e:?}");
        }
        let rest = compare(F("id") % 2_i64, Op::Eq, 1_i64);
        let n = Price::objects().where_raw(rest).count(pool).await;
        assert_eq!(n.expect("whole"), 1);
    } else {
        let rest = F("amount") % 2_i64;
        assert_eq!(prices_where(pool, rest, Decimal::new(15, 1)).await, 1);
    }
}

/// SQLite cut 3.7 to 3 where the others give 4.
async fn a_cast_to_a_whole_number_rounds(pool: &Pool) {
    let whole = |e: Expr| funcs::cast(e, FieldType::I64);
    for sign in [1_i64, -1] {
        seed_price(pool, Decimal::new(370 * sign, 2), 3.7 * sign as f64).await;
        for column in ["amount", "weight"] {
            let n = prices_where(pool, whole(F(column).into()), 4 * sign).await;
            assert_eq!(n, 1, "{column}, {sign}");
        }
    }
    // Past what a float holds, so rounding must not touch it.
    let big = 9_007_199_254_740_993_i64;
    for e in [
        Expr::from(big),
        funcs::coalesce([big.into(), F("id").into()]),
    ] {
        assert_eq!(prices_where(pool, whole(e), big).await, 1);
    }
}

/// On SQLite the cast kept the whole text; PG used the session's zone.
async fn a_cast_gives_the_day_and_the_time_in_utc(pool: &Pool) {
    seed_meas(pool, 1, "2024-01-06T02:00:00Z").await;
    seed_meas(pool, 2, "2024-01-06T23:30:00.5Z").await;
    let count = |ty, v: SqlValue| {
        let at = compare(funcs::cast(F("at"), ty), Op::Eq, v);
        Meas::objects().where_raw(at).count(pool)
    };
    let day: NaiveDate = "2024-01-06".parse().unwrap();
    let n = count(FieldType::Date, SqlValue::Date(day)).await;
    assert_eq!(n.expect("day"), 2);
    for time in ["02:00:00", "23:30:00.5"] {
        let time = SqlValue::Time(time.parse().unwrap());
        assert_eq!(count(FieldType::Time, time).await.expect("time"), 1);
    }
    // A time stays as it is.
    let time = SqlValue::Time("10:00:00.123456".parse().unwrap());
    let same = compare(funcs::cast(time.clone(), FieldType::Time), Op::Eq, time);
    let n = Meas::objects().where_raw(same).count(pool).await;
    assert_eq!(n.expect("a time"), 2);
}

/// SQLite read negative places as 0.
async fn round_to_takes_negative_places(pool: &Pool) {
    seed_price(pool, Decimal::new(123_456, 2), -1250.0).await;
    let to = |c, places: i32| funcs::round_to(F(c), places);
    let whole = |n: i64| Decimal::from(n);
    assert_eq!(prices_where(pool, to("amount", -2), whole(1200)).await, 1);
    assert_eq!(prices_where(pool, to("amount", -9), whole(0)).await, 1);
    assert_eq!(prices_where(pool, to("weight", -3), -1000.0_f64).await, 1);
    let tenth = Decimal::new(12_346, 1);
    assert_eq!(prices_where(pool, to("amount", 1), tenth).await, 1);
}

/// MySQL found "a" in "ABC".
async fn position_minds_case(pool: &Pool) {
    post("xABÉa", None).insert(pool).await.expect("post");
    let at = |needle: &str| funcs::position(needle.to_owned(), F("slug"));
    for (needle, place) in [("a", 5_i64), ("A", 2), ("é", 0), ("É", 4), ("z", 0)] {
        assert_eq!(posts_where(pool, at(needle), place).await, 1, "{needle}");
    }
}

/// `eq_expr` with a plain value: PG compared citext by case.
async fn an_expression_filter_keeps_the_column_type(pool: &Pool) {
    fresh_table::<CiName>(pool).await;
    let name = "bob".to_owned();
    CiName { id: 1, name }.insert(pool).await.expect("name");
    let q = CiName::objects().where_(CiName::name.eq_expr(Expr::from("BOB")));
    assert_eq!(q.count(pool).await.expect("eq_expr"), 1);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_group_sum_past_i64_is_an_error,
        iterator_keeps_the_queryset_window,
        upsert_never_updates_a_row_of_another_unique_key,
        string_agg_is_not_capped,
        string_agg_passes_one_mebibyte,
        now_and_casts_keep_fractional_seconds,
        now_is_utc_in_a_non_utc_session,
        now_default_is_utc_in_a_non_utc_session,
        decimal_compares_with_expressions,
        insert_or_ignore_on_a_natural_pk,
        insert_or_ignore_reports_a_skip_on_an_auto_pk,
        skip_in_a_tx_leaves_no_stale_id,
        upsert_reports_the_updated_row,
        batch_conflicts_inside_one_insert,
        bulk_update_sets_null_in_every_row,
        bulk_update_writes_each_rows_values,
        union_keeps_the_first_branch_join,
        union_values_list_flat_in_a_subquery,
        paginated_union_counts_every_branch,
        paginated_union_with_an_offset,
        union_all_keeps_the_first_branch_distinct,
        distinct_on_keeps_search_and_derived_joins,
        paginate_orders_by_pk,
        paginated_distinct_counts_distinct_rows,
        values_decode_uuid_and_bytes,
        ilike_on_int_and_uuid_columns,
        like_on_int_and_uuid_columns,
        string_agg_delimiter_with_backslash,
        comment_with_backslash,
        values_decode_dates_and_timestamps,
        integer_division_truncates,
        second_lookup_truncates,
        relation_date_lookup,
        citext_keeps_accents_and_spaces,
        citext_filter_ignores_case,
        citext_filter_over_a_relation_ignores_case,
        pk_lookups_on_a_renamed_pk_column,
        nested_empty_and_is_true,
        distinct_on_keeps_join_columns_and_order,
        insert_reads_back_a_text_uuid_key,
        empty_having_is_true,
        distinct_on_pages_the_survivors,
        distinct_on_honours_nulls_order,
        reverse_flips_nulls_and_keeps_distinct_on_rows,
        whole_number_arguments_take_any_integer,
        sign_of_null_is_null,
        a_log_in_a_base_takes_a_float,
        constants_and_time_gaps_have_the_right_value,
        a_position_and_a_json_length_divide_whole,
        a_case_condition_keeps_the_column_type,
        a_whole_decimal_divides_as_a_decimal,
        the_rest_of_a_decimal_is_right_or_refused,
        a_cast_to_a_whole_number_rounds,
        a_cast_gives_the_day_and_the_time_in_utc,
        round_to_takes_negative_places,
        position_minds_case,
        an_expression_filter_keeps_the_column_type,
    ],
}

/// PostgreSQL date lookups followed the session TimeZone, while
/// MySQL and SQLite read the stored UTC value.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_date_lookups_use_utc() {
    let _guard = matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    seed_meas(&pool, 0, "2024-01-06T23:30:00Z").await;
    let day = NaiveDate::from_ymd_opt(2024, 1, 6).unwrap();
    // sqlx starts every session in UTC; SET LOCAL ends with the tx.
    let mut tx = pool.as_postgres().expect("pg").begin().await.unwrap();
    sqlx::query("SET LOCAL TIME ZONE 'Europe/Kyiv'")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (key, v) in [
        ("at__date", SqlValue::Date(day)),
        ("at__day", SqlValue::I64(6)),
        ("at__hour", SqlValue::I64(23)),
        ("at__week_day", SqlValue::I64(6)),
    ] {
        let n = Meas::objects()
            .filter(key, v.clone())
            .count_on(&mut *tx)
            .await;
        assert_eq!(n.unwrap(), 1, "{key}");
        // The same lookup through a relation reads the joined column.
        let span = format!("meas__{key}");
        let n = Reading::objects().filter(&span, v).count_on(&mut *tx).await;
        assert_eq!(n.unwrap(), 1, "{span}");
    }
    let time = "23:30:00".parse().unwrap();
    for (ty, v) in [
        (FieldType::Date, SqlValue::Date(day)),
        (FieldType::Time, SqlValue::Time(time)),
    ] {
        let cast = compare(funcs::cast(F("at"), ty), Op::Eq, v);
        let n = Meas::objects().where_raw(cast).count_on(&mut *tx).await;
        assert_eq!(n.unwrap(), 1, "cast to {ty:?}");
    }
}

/// A DATE has no zone, so the UTC shift must skip it. On a Tokyo
/// session `date AT TIME ZONE 'UTC'` is the day before.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_date_column_is_not_shifted() {
    let _guard = matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    seed_meas(&pool, 0, "2024-01-06T12:00:00Z").await;
    let mut tx = pool.as_postgres().expect("pg").begin().await.unwrap();
    sqlx::query("SET LOCAL TIME ZONE 'Asia/Tokyo'")
        .execute(&mut *tx)
        .await
        .unwrap();
    for key in ["taken_on__day", "meas__taken_on__day"] {
        let n = if key.starts_with("meas") {
            Reading::objects()
                .filter(key, 6_i64)
                .count_on(&mut *tx)
                .await
        } else {
            Meas::objects().filter(key, 6_i64).count_on(&mut *tx).await
        };
        assert_eq!(n.unwrap(), 1, "{key}");
    }
}

/// A PG `timestamp` (no zone) cell decodes as UTC, not Null.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_values_decode_a_timestamp_without_zone() {
    let _guard = matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    seed_meas(&pool, 0, "2024-01-06T12:30:00Z").await;
    let pg = pool.as_postgres().expect("pg");
    // The model maps `at` to `timestamptz`; turn it into a zoneless `timestamp`.
    sqlx::query(
        "ALTER TABLE orm_dialect_tri_meas ALTER COLUMN at TYPE timestamp USING at AT TIME ZONE 'UTC'",
    )
    .execute(pg)
    .await
    .unwrap();
    let dict = Meas::objects()
        .values_dict(&["at"])
        .fetch(&pool)
        .await
        .expect("values_dict");
    let at: DateTime<Utc> = "2024-01-06T12:30:00Z".parse().unwrap();
    assert_eq!(dict[0]["at"], SqlValue::DateTime(at));
}

/// `upsert` took a field `index(unique)` or a partial unique index
/// as its conflict target. `upsert` is PostgreSQL-only.
#[cfg(feature = "postgres")]
mod upsert_target_pg {
    use super::*;

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "orm_dialect_tri_tagged")]
    #[rustango(app = "orm_dialect_tri")]
    pub struct Tagged {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 64, index(unique))]
        pub slug: String,
    }

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "orm_dialect_tri_partial")]
    #[rustango(app = "orm_dialect_tri")]
    #[rustango(unique_when(columns = "slug", condition = "slug <> ''"))]
    pub struct Partial {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 64)]
        pub slug: String,
    }

    async fn pg_pool() -> Option<Pool> {
        let pool = rustango::testkit::matrix::Backend::Postgres.pool().await;
        if pool.is_none() {
            eprintln!("DATABASE_URL not set — skipping");
        }
        pool
    }

    /// An upsert on a set PK must update that row, not insert a second.
    #[tokio::test]
    async fn upsert_ignores_a_field_unique_index() {
        let _guard = matrix::live_lock().lock().await;
        let Some(pool) = pg_pool().await else { return };
        fresh_table::<Tagged>(&pool).await;
        let mut t = Tagged {
            id: Auto::default(),
            slug: "a".into(),
        };
        t.insert(&pool).await.expect("seed");
        t.slug = "b".into();
        t.upsert(&pool).await.expect("upsert");
        let rows: Vec<Tagged> = Tagged::objects().fetch(&pool).await.expect("fetch");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].slug, "b");
    }

    #[tokio::test]
    async fn upsert_ignores_a_partial_unique_index() {
        let _guard = matrix::live_lock().lock().await;
        let Some(pool) = pg_pool().await else { return };
        fresh_table::<Partial>(&pool).await;
        let mut p = Partial {
            id: Auto::default(),
            slug: "a".into(),
        };
        p.insert(&pool).await.expect("seed");
        p.slug = "b".into();
        p.upsert(&pool).await.expect("upsert");
        let rows: Vec<Partial> = Partial::objects().fetch(&pool).await.expect("fetch");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].slug, "b");
    }
}

/// NUMERIC affinity stores a whole decimal as INTEGER, which the
/// SQLite row decoder (admin, API) showed as null.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_whole_decimal_is_not_null() {
    let pool = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite");
    let row = sqlx::query("SELECT CAST('7' AS NUMERIC) AS n")
        .fetch_one(&pool)
        .await
        .expect("row");
    let mut f = *Code::SCHEMA.field("n").expect("field");
    f.ty = FieldType::Decimal;
    let f: &'static _ = Box::leak(Box::new(f));
    let json = sql::row_to_json_sqlite(&row, &[f]);
    assert_eq!(json["n"], "7");
}
