//! Totals over an expression, date buckets, group keys that are expressions
//! `decimal_div` and trigonometry give one answer on every backend.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rust_decimal::Decimal;
use rustango::core::aggregates::{avg, count, count_all, count_distinct, max, min, sum};
use rustango::core::funcs::{self, bucket, decimal_div};
use rustango::core::joins::aliased;
use rustango::core::{
    case, AggregateQuery, Bucket, Column as _, DateKind, Expr, FieldType, Join, Model as _, Op,
    QueryError, SqlValue, WeekStart, WhereExpr, Zone, F,
};
use rustango::query::AggregateBuilder;
use rustango::sql::{DialectKind, ExecError, ForeignKey, Pool, SqlError};
use rustango::{tri_dialect_test, Model};
use std::collections::HashMap;

#[derive(Model, Debug, Clone)]
#[rustango(table = "oagg_shop")]
pub struct Shop {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
    #[rustango(max_digits = 6, decimal_places = 3)]
    pub rate: Decimal,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oagg_sale")]
pub struct Sale {
    #[rustango(primary_key)]
    pub id: i64,
    pub shop: ForeignKey<Shop>,
    #[rustango(max_digits = 10, decimal_places = 2)]
    pub price: Decimal,
    pub qty: i32,
    pub big: i64,
    pub weight: f64,
    #[rustango(max_digits = 10, decimal_places = 2)]
    pub refund: Option<Decimal>,
    pub placed_at: DateTime<Utc>,
    pub paid_on: Option<NaiveDate>,
}

type Row = HashMap<String, SqlValue>;

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn day(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

fn text(v: &SqlValue) -> String {
    match v {
        SqlValue::Decimal(d) => d.to_string(),
        other => panic!("not a decimal: {other:?}"),
    }
}

fn close(v: &SqlValue, want: f64) {
    match v {
        SqlValue::F64(x) => assert!((x - want).abs() < 1e-3, "{x} is not {want}"),
        other => panic!("not an f64: {other:?}"),
    }
}

/// Times around midnight, a quarter and a new year.
const SALES: [(i64, i64, &str, i32, &str, Option<&str>); 6] = [
    (
        1,
        1,
        "10.00",
        3,
        "2025-12-31T23:59:59.999999Z",
        Some("2025-12-31"),
    ),
    (2, 1, "2.50", 2, "2026-01-01T00:00:00Z", Some("2026-01-01")),
    (3, 1, "0.99", 0, "2026-01-04T23:30:00Z", None),
    (4, 2, "7.00", 7, "2026-01-05T00:30:00Z", Some("2026-01-05")),
    (5, 2, "1.25", 4, "2026-06-30T23:00:00Z", Some("2026-06-30")),
    (6, 2, "4.00", 1, "2026-07-01T00:00:00Z", None),
];

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, Sale::SCHEMA.table).await;
    fresh_table::<Shop>(pool).await;
    fresh_table::<Sale>(pool).await;
    for (id, name, rate) in [(1, "north", "0.125"), (2, "south", "2.000")] {
        let (name, rate) = (name.to_owned(), dec(rate));
        Shop { id, name, rate }.insert(pool).await.expect("shop");
    }
    for (id, shop, price, qty, at, paid) in SALES {
        let sale = Sale {
            id,
            shop: ForeignKey::new(shop),
            price: dec(price),
            qty,
            big: 1,
            weight: 0.5,
            refund: (id == 2).then(|| dec("0.50")),
            placed_at: at.parse().unwrap(),
            paid_on: paid.map(day),
        };
        sale.insert(pool).await.expect("sale");
    }
}

async fn one(pool: &Pool, q: AggregateBuilder<Sale>) -> Row {
    let mut rows = q.fetch(pool).await.expect("totals");
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.remove(0)
}

fn revenue() -> Expr {
    F("price") * F("qty")
}

fn joined() -> Join {
    Join::inner(
        Shop::SCHEMA,
        "s",
        WhereExpr::ExprCompare {
            lhs: aliased("s", "id"),
            op: Op::Eq,
            rhs: aliased("oagg_sale", "shop"),
        },
    )
}

// ---------- totals over an expression ----------

async fn a_total_over_an_expression_keeps_its_type(pool: &Pool) {
    let r = one(
        pool,
        Sale::objects()
            .aggregate()
            .annotate("revenue", sum(Sale::price.f() * Sale::qty).into())
            .annotate("pieces", sum(Sale::qty.f() * 2_i32).into())
            .annotate("top", max(Sale::price.f() * Sale::qty).into())
            .annotate("low", min(Sale::qty.f() - 1_i32).into())
            .annotate("mean", avg(Sale::qty.f() * 2_i32).into())
            .annotate("mean_price", avg("price").into())
            .annotate("load", sum(Sale::weight.f() * Sale::qty).into())
            .annotate("kinds", count_distinct(Sale::qty.f() % 2_i32).into())
            .annotate("refunded", count(F("refund") + F("price")).into())
            .annotate(
                "many",
                sum(case().when(Sale::qty.gt(2), 1_i32).default(0_i32)).into(),
            ),
    )
    .await;
    // 30.00 + 5.00 + 0 + 49.00 + 5.00 + 4.00, at the column's two places.
    assert_eq!(text(&r["revenue"]), "93.00");
    assert_eq!(text(&r["top"]), "49.00");
    assert_eq!(r["pieces"], SqlValue::I64(34));
    assert_eq!(r["low"], SqlValue::I64(-1));
    assert_eq!(r["kinds"], SqlValue::I64(2));
    assert_eq!(r["refunded"], SqlValue::I64(1));
    assert_eq!(r["many"], SqlValue::I64(3));
    close(&r["mean"], 34.0 / 6.0);
    close(&r["mean_price"], 25.74 / 6.0);
    close(&r["load"], 8.5);
}

/// Each `?` has its own value, so a bind out of place changes the answer.
async fn binds_keep_their_order(pool: &Pool) {
    let q = Sale::objects()
        .where_(Sale::id.lte(5_i64))
        .aggregate()
        .group_by("shop")
        .annotate(
            "t",
            sum(F("qty") * 10_i64 + 1_i64)
                .filter(Sale::qty.gt(1))
                .default(7_i64)
                .into(),
        )
        .filter("t", Op::Gt, 60_i64)
        .order_by(&[("t", true)]);
    let rows = q.fetch(pool).await.expect("binds");
    let totals: Vec<_> = rows.iter().map(|r| r["t"].clone()).collect();
    assert_eq!(totals, [SqlValue::I64(112)]);
}

async fn an_empty_table_gives_null_or_the_default(pool: &Pool) {
    let r = one(
        pool,
        Sale::objects()
            .where_(Sale::id.gt(100_i64))
            .aggregate()
            .annotate("none", sum(revenue()).into())
            .annotate("zero", sum(revenue()).default(dec("0.00")).into())
            .annotate("ints", sum(F("qty") * 2_i32).default(0_i64).into())
            .annotate("last", max(bucket(F("placed_at"), DateKind::Month)).into())
            .annotate("rows", count_all().into()),
    )
    .await;
    assert_eq!(r["none"], SqlValue::Null);
    assert_eq!(text(&r["zero"]), "0.00");
    assert_eq!(r["ints"], SqlValue::I64(0));
    assert_eq!(r["last"], SqlValue::Null);
    assert_eq!(r["rows"], SqlValue::I64(0));
    // A NULL in the formula leaves the row out.
    let r = one(
        pool,
        Sale::objects()
            .aggregate()
            .annotate("net", sum(F("price") - F("refund")).into()),
    )
    .await;
    assert_eq!(text(&r["net"]), "2.00");
}

async fn an_integer_overflow_is_never_a_wrong_number(pool: &Pool) {
    let set = |qty: i32, big: i64| {
        let q = Sale::objects().where_(Sale::id.lte(2_i64)).update();
        q.set("qty", qty).set("big", big)
    };
    use rustango::sql::UpdaterPool as _;
    // Past 32 bits in each row: right.
    set(2_000_000_000, 1).execute(pool).await.expect("wide");
    let total = |e: Expr| {
        Sale::objects()
            .where_(Sale::id.lte(2_i64))
            .aggregate()
            .annotate("t", sum(e).into())
            .fetch(pool)
    };
    let rows = total(F("qty") * F("qty")).await.expect("wide");
    assert_eq!(rows[0]["t"], SqlValue::I64(8_000_000_000_000_000_000));
    // Past 64 bits in one row, then only in the sum.
    set(3, 4_000_000_000_000_000_000)
        .execute(pool)
        .await
        .expect("big");
    let row = total(F("big") * F("qty")).await;
    assert!(row.is_err(), "{row:?}");
    let sum = total(F("big") * 2_i64).await;
    assert!(sum.is_err(), "{sum:?}");
    // The same inside a CASE, and in MAX.
    let nested = total(
        case()
            .when(Sale::qty.gt(0), F("big") * F("qty"))
            .default(0_i64)
            .into(),
    );
    let nested = nested.await;
    assert!(nested.is_err(), "{nested:?}");
    let top = Sale::objects().aggregate();
    let top = top.annotate("t", max(F("big") * F("qty")).into());
    let top = top.fetch(pool).await;
    assert!(top.is_err(), "{top:?}");
}

fn refused(e: ExecError) -> String {
    match e {
        ExecError::Sql(e @ (SqlError::Arithmetic { .. } | SqlError::DateBucket { .. })) => {
            e.to_string()
        }
        other => panic!("not refused by the ORM: {other:?}"),
    }
}

async fn arithmetic_without_one_answer_is_refused(pool: &Pool) {
    let total = |e: Expr| {
        Sale::objects()
            .aggregate()
            .annotate("t", sum(e).into())
            .fetch(pool)
    };
    let e = total(F("price") * F("weight")).await.unwrap_err();
    assert!(refused(e).contains("cast"));
    let e = total(F("price") / F("qty")).await.unwrap_err();
    assert!(refused(e).contains("decimal_div"));
    let e = total(funcs::abs(F("price") * 1.5_f64)).await.unwrap_err();
    assert!(refused(e).contains("float"));
    let mixed = funcs::cast(F("price"), FieldType::F64) * F("weight");
    let rows = total(mixed).await.expect("cast");
    close(&rows[0]["t"], 12.87);
}

/// `%` cuts both sides to whole numbers on SQLite, and PostgreSQL has none
/// for a float.
async fn a_remainder_takes_whole_numbers(pool: &Pool) {
    let total = |e: Expr| Sale::objects().aggregate().annotate("t", sum(e).into());
    let bad = [
        F("price") % 5_i32,
        F("weight") % 1_i32,
        F("qty") % F("price"),
        funcs::abs(F("price") % 1_i32),
    ];
    for e in bad {
        let e = total(e).fetch(pool).await.unwrap_err();
        assert!(refused(e).contains("whole numbers"));
    }
    let key = Sale::objects().aggregate();
    let key = key.group_by_expr("k", F("price") % 5_i32);
    assert!(refused(key.fetch(pool).await.unwrap_err()).contains("round"));
    // What the error says to write: 50 + 99 + 25 cents.
    let cents = funcs::cast(funcs::round(F("price") * 100_i32), FieldType::I64);
    let r = one(pool, total(cents % 100_i32)).await;
    assert_eq!(r["t"], SqlValue::I64(174));
}

/// `floor` and `ceil` keep the kind of number they get, on every database.
async fn floor_and_ceil_have_one_type(pool: &Pool) {
    use funcs::{ceil, floor};
    let q = Sale::objects()
        .aggregate()
        .group_by_expr("euros", floor(F("price")))
        .group_by_expr("load", ceil(F("weight")))
        .group_by_expr("whole", floor(F("qty")))
        .order_by(&[("euros", false)]);
    let rows = q.fetch(pool).await.expect("keys");
    let euros: Vec<_> = rows.iter().map(|r| text(&r["euros"])).collect();
    assert_eq!(euros, ["0", "1", "2", "4", "7", "10"]);
    assert_eq!(rows[0]["load"], SqlValue::F64(1.0));
    assert_eq!(rows[0]["whole"], SqlValue::I64(0));
    let q = Sale::objects().aggregate();
    let q = q
        .annotate("down", sum(floor(F("price"))).into())
        .annotate("up", sum(ceil(F("price"))).into())
        .annotate("top", max(floor(F("price"))).into())
        .annotate("low", min(floor(F("weight"))).into())
        .annotate("load", sum(ceil(F("weight"))).into())
        .annotate("pieces", sum(floor(F("qty"))).into())
        .annotate("most", max(ceil(F("qty")) + 1_i32).into())
        .annotate("half", sum(floor(F("qty")) / 2_i32).into());
    let r = one(pool, q).await;
    for (name, want) in [("down", "24"), ("up", "27"), ("top", "10")] {
        assert_eq!(text(&r[name]), want, "{name}");
    }
    assert_eq!(r["low"], SqlValue::F64(0.0));
    assert_eq!(r["load"], SqlValue::F64(6.0));
    assert_eq!(r["pieces"], SqlValue::I64(17));
    assert_eq!(r["most"], SqlValue::I64(8));
    assert_eq!(r["half"], SqlValue::I64(7));
}

/// MySQL's bit operators give an unsigned number: a negative one was huge.
async fn bits_are_whole_numbers(pool: &Pool) {
    let int = |n| SqlValue::I64(n);
    let q = Sale::objects().aggregate();
    let q = q.group_by_expr("odd", F("qty") & 1_i32);
    let q = q.annotate("n", count_all().into());
    let rows = q.order_by(&[("odd", false)]).fetch(pool).await;
    let rows = rows.expect("key");
    let got: Vec<_> = rows
        .iter()
        .map(|r| (r["odd"].clone(), r["n"].clone()))
        .collect();
    assert_eq!(got, [(int(0), int(3)), (int(1), int(3))]);
    let below = || (F("qty") - 4_i32) & -2_i32;
    let mut q = Sale::objects()
        .aggregate()
        .annotate("and", sum(F("qty") & 6_i32).into())
        .annotate("or", max(F("qty") | 8_i32).into())
        .annotate("left", sum(F("qty") << 1_i32).into())
        .annotate("wide", max(F("qty") << 40_i64).into())
        .annotate("right", sum(F("qty") >> 1_i32).into())
        .annotate("least", min(below()).into())
        .annotate("below", sum(below()).into());
    let mut want = vec![
        ("and", 14),
        ("or", 15),
        ("left", 34),
        ("wide", 7 << 40),
        ("right", 7),
        ("least", -4),
        ("below", -10),
    ];
    // SQLite has no XOR.
    if pool.dialect().kind() != DialectKind::Sqlite {
        q = q.annotate("xor", max(F("qty") ^ 8_i32).into());
        want.push(("xor", 15));
    }
    let r = one(pool, q).await;
    for (name, want) in want {
        assert_eq!(r[name], int(want), "{name}");
    }
}

async fn a_decimal_constant_goes_into_a_formula(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    let big = case().when(Sale::qty.gt(2), F("price")).default(dec("0"));
    let q = Sale::objects()
        .aggregate()
        .annotate(
            "taxed",
            sum(Sale::price.f() * Sale::qty * dec("1.2")).into(),
        )
        .annotate("untyped", sum(F("price") * dec("1.2")).into())
        .annotate("big", sum(big).into())
        .annotate(
            "top",
            max(funcs::greatest([F("price").into(), dec("5").into()])).into(),
        )
        .annotate(
            "low",
            min(funcs::greatest([F("price").into(), dec("5").into()])).into(),
        )
        .annotate("part", sum(decimal_div(F("price"), dec("4"))).into());
    let r = one(pool, q).await;
    for (name, want) in [
        ("taxed", "111.6"),
        ("untyped", "30.888"),
        ("big", "18.25"),
        ("top", "10"),
        ("low", "5"),
        ("part", "6.435"),
    ] {
        assert_eq!(dec(&text(&r[name])), dec(want), "{name}");
    }
    let dear = WhereExpr::ExprCompare {
        lhs: F("price") + dec("0.5"),
        op: Op::Gte,
        rhs: dec("7.5").into(),
    };
    let n = Sale::objects().where_raw(dear).count(pool).await;
    assert_eq!(n.expect("filter"), 2);
}

// ---------- joined columns ----------

async fn a_joined_column_works_in_totals_and_keys(pool: &Pool) {
    let q = |distinct: bool| {
        let qs = Sale::objects().join(joined());
        let qs = if distinct { qs.distinct() } else { qs };
        qs.aggregate()
            .group_by_expr("region", funcs::upper(aliased("s", "name")))
            .annotate("fee", sum(F("price") * aliased("s", "rate")).into())
            .order_by(&[("region", true)])
    };
    // Plain, and out of the derived table a DISTINCT needs.
    for distinct in [false, true] {
        let rows = q(distinct).fetch(pool).await.expect("joined");
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r["region"].clone(), text(&r["fee"])))
            .collect();
        let name = |s: &str| SqlValue::String(s.to_owned());
        // 12.25 * 2.000 and 13.49 * 0.125, at 2 + 3 places.
        let want = [
            (name("SOUTH"), "24.50000".to_owned()),
            (name("NORTH"), "1.68625".to_owned()),
        ];
        assert_eq!(got, want, "distinct: {distinct}");
    }
}

// ---------- date buckets ----------

/// The bucket of each sale, by id.
async fn buckets(pool: &Pool, b: Bucket) -> Vec<NaiveDate> {
    let q = Sale::objects()
        .aggregate()
        .group_by("id")
        .group_by_expr("bucket", b)
        .order_by(&[("id", false)]);
    let rows = q.fetch(pool).await.expect("buckets");
    let date = |r: &Row| match r["bucket"] {
        SqlValue::Date(d) => d,
        ref other => panic!("not a date: {other:?}"),
    };
    rows.iter().map(date).collect()
}

async fn a_bucket_is_the_same_date_everywhere(pool: &Pool) {
    const MON: DateKind = DateKind::Week(WeekStart::Monday);
    const SUN: DateKind = DateKind::Week(WeekStart::Sunday);
    let at = |unit| bucket(Sale::placed_at.f(), unit);
    let east = FixedOffset::east_opt(19_800).unwrap();
    let west = FixedOffset::west_opt(19_800).unwrap();
    let cases = [
        (
            at(DateKind::Day),
            "2025-12-31 2026-01-01 2026-01-04 2026-01-05 2026-06-30 2026-07-01",
        ),
        // The week holds the new year: 29 December starts it.
        (
            at(MON),
            "2025-12-29 2025-12-29 2025-12-29 2026-01-05 2026-06-29 2026-06-29",
        ),
        (
            at(SUN),
            "2025-12-28 2025-12-28 2026-01-04 2026-01-04 2026-06-28 2026-06-28",
        ),
        (
            at(DateKind::Month),
            "2025-12-01 2026-01-01 2026-01-01 2026-01-01 2026-06-01 2026-07-01",
        ),
        (
            at(DateKind::Quarter),
            "2025-10-01 2026-01-01 2026-01-01 2026-01-01 2026-04-01 2026-07-01",
        ),
        (
            at(DateKind::Year),
            "2025-01-01 2026-01-01 2026-01-01 2026-01-01 2026-01-01 2026-01-01",
        ),
        // +05:30 moves the evening sales into the next day.
        (
            at(DateKind::Day).zone(east),
            "2026-01-01 2026-01-01 2026-01-05 2026-01-05 2026-07-01 2026-07-01",
        ),
        (
            at(MON).zone(east),
            "2025-12-29 2025-12-29 2026-01-05 2026-01-05 2026-06-29 2026-06-29",
        ),
        (
            at(SUN).zone(east),
            "2025-12-28 2025-12-28 2026-01-04 2026-01-04 2026-06-28 2026-06-28",
        ),
        (
            at(DateKind::Month).zone(east),
            "2026-01-01 2026-01-01 2026-01-01 2026-01-01 2026-07-01 2026-07-01",
        ),
        (
            at(DateKind::Quarter).zone(east),
            "2026-01-01 2026-01-01 2026-01-01 2026-01-01 2026-07-01 2026-07-01",
        ),
        (
            at(DateKind::Year).zone(east),
            "2026-01-01 2026-01-01 2026-01-01 2026-01-01 2026-01-01 2026-01-01",
        ),
        // -05:30 moves the early ones into the day before.
        (
            at(DateKind::Day).zone(west),
            "2025-12-31 2025-12-31 2026-01-04 2026-01-04 2026-06-30 2026-06-30",
        ),
        (
            at(MON).zone(west),
            "2025-12-29 2025-12-29 2025-12-29 2025-12-29 2026-06-29 2026-06-29",
        ),
        (
            at(DateKind::Quarter).zone(west),
            "2025-10-01 2025-10-01 2026-01-01 2026-01-01 2026-04-01 2026-04-01",
        ),
        (
            at(DateKind::Day).zone(Zone::Utc),
            "2025-12-31 2026-01-01 2026-01-04 2026-01-05 2026-06-30 2026-07-01",
        ),
    ];
    for (b, want) in cases {
        let want: Vec<_> = want.split(' ').map(day).collect();
        assert_eq!(buckets(pool, b.clone()).await, want, "{b:?}");
    }
}

/// Rows per month, and the empty dates in a group of their own.
async fn sales_per_month_of_a_plain_date(pool: &Pool) {
    let rows: Vec<(Option<NaiveDate>, i64)> = {
        let q = Sale::objects()
            .aggregate()
            .group_by_expr("month", bucket(F("paid_on"), DateKind::Month))
            .annotate("n", count_all().into())
            .compile()
            .expect("compile");
        rustango::sql::fetch_aggregate_pool(&q, pool)
            .await
            .expect("typed")
    };
    let mut rows = rows;
    rows.sort();
    let on = |s: &str| Some(day(s));
    let want = [
        (None, 2),
        (on("2025-12-01"), 1),
        (on("2026-01-01"), 2),
        (on("2026-06-01"), 1),
    ];
    assert_eq!(rows, want);
}

async fn dates_takes_weeks_and_quarters(pool: &Pool) {
    use rustango::sql::fetch_dates_pool;
    let dates = |unit| fetch_dates_pool(Sale::objects().dates("placed_at", unit), pool);
    let weeks = dates(DateKind::Week(WeekStart::Sunday))
        .await
        .expect("weeks");
    let want = ["2025-12-28", "2026-01-04", "2026-06-28"].map(day);
    assert_eq!(weeks, want);
    let quarters = dates(DateKind::Quarter).await.expect("quarters");
    let want = ["2025-10-01", "2026-01-01", "2026-04-01", "2026-07-01"].map(day);
    assert_eq!(quarters, want);
}

async fn a_bucket_without_a_time_is_refused(pool: &Pool) {
    let by = |b: Bucket| {
        Sale::objects()
            .aggregate()
            .group_by_expr("bucket", b)
            .fetch(pool)
    };
    let east = FixedOffset::east_opt(3_600).unwrap();
    let e = by(bucket(F("paid_on"), DateKind::Day).zone(east)).await;
    assert!(refused(e.unwrap_err()).contains("no time zone"));
    let e = by(bucket(F("qty"), DateKind::Day)).await;
    assert!(refused(e.unwrap_err()).contains("cast"));
}

// ---------- group keys ----------

async fn a_key_with_binds_groups_sorts_and_filters(pool: &Pool) {
    let key = F("qty") % 3_i32 + 100_i32;
    let named = || {
        Sale::objects()
            .where_(Sale::id.gt(0_i64))
            .aggregate()
            .group_by("shop")
            .group_by_expr("k", key.clone())
            .annotate("n", count_all().into())
            .annotate("pieces", sum(F("qty") * 1_i32).into())
    };
    // qty is 3, 2, 0 in shop 1 and 7, 4, 1 in shop 2.
    let int = |n| SqlValue::I64(n);
    let row = |r: &Row| ["shop", "k", "n", "pieces"].map(|c| r[c].clone());
    let q = named().order_by(&[("k", true), ("shop", false)]);
    let rows = q.fetch(pool).await.expect("sorted");
    let got: Vec<_> = rows.iter().map(row).collect();
    let want = [
        [int(1), int(102), int(1), int(2)],
        [int(2), int(101), int(3), int(12)],
        [int(1), int(100), int(2), int(3)],
    ];
    assert_eq!(got, want);
    // HAVING and a NULLS order repeat the key, each with a value of its own.
    let mut q: AggregateQuery = named().filter("n", Op::Gte, 1_i64).compile().unwrap();
    let above = WhereExpr::ExprCompare {
        lhs: key.clone(),
        op: Op::Gt,
        rhs: Expr::Literal(int(100)),
    };
    q.having.as_mut().unwrap().push_and(above);
    let nulls = rustango::core::NullsOrder::Last;
    let by = rustango::core::OrderItem::expr_with_nulls(key.clone(), false, nulls);
    q.order_by.push(by);
    let rows = rustango::sql::fetch_aggregate_dict(&q, pool).await;
    let rows = rows.expect("having");
    let got: Vec<_> = rows.iter().map(row).collect();
    assert_eq!(got, [want[1].clone(), want[0].clone()]);
}

async fn a_key_adds_to_values_and_alone_lists_its_values(pool: &Pool) {
    let year = || funcs::extract_year(F("placed_at"));
    let q = Sale::objects()
        .values(&["shop"])
        .group_by_expr("yr", year())
        .annotate("n", count_all().into())
        .order_by(&[("shop", false), ("yr", false)]);
    let rows = q.fetch(pool).await.expect("values");
    let got: Vec<_> = rows
        .iter()
        .map(|r| (r["shop"].clone(), r["yr"].clone(), r["n"].clone()))
        .collect();
    let int = |n| SqlValue::I64(n);
    let want = [
        (int(1), int(2025), int(1)),
        (int(1), int(2026), int(2)),
        (int(2), int(2026), int(3)),
    ];
    assert_eq!(got, want);
    let q = Sale::objects().aggregate().group_by_expr("yr", year());
    let rows = q
        .order_by(&[("yr", true)])
        .fetch(pool)
        .await
        .expect("alone");
    let years: Vec<_> = rows.iter().map(|r| r["yr"].clone()).collect();
    assert_eq!(years, [int(2026), int(2025)]);
    // Every integer expression reads as an `i64`, whatever the database calls it.
    let q = Shop::objects().aggregate();
    let q = q.group_by_expr("letters", funcs::length(F("name")));
    let q = q.annotate("m", max(funcs::length(F("name"))).into());
    let rows = q.fetch(pool).await.expect("length");
    assert_eq!((&rows[0]["letters"], &rows[0]["m"]), (&int(5), &int(5)));
}

// ---------- decimal_div ----------

async fn a_division_is_decimal_and_null_for_zero(pool: &Pool) {
    let q = Sale::objects()
        .aggregate()
        .group_by("id")
        .group_by_expr("each", decimal_div(F("price"), F("qty")))
        .group_by_expr("third", decimal_div(F("qty"), 3_i32))
        .group_by_expr("light", decimal_div(F("qty"), F("weight")))
        .group_by_expr("neg", decimal_div(-7_i32, F("qty")))
        .order_by(&[("id", false)]);
    let rows = q.fetch(pool).await.expect("division");
    let col = |c: &str| -> Vec<Option<Decimal>> {
        rows.iter()
            .map(|r| match &r[c] {
                SqlValue::Null => None,
                v => Some(dec(&text(v))),
            })
            .collect()
    };
    let some = |v: &[&str]| -> Vec<Option<Decimal>> {
        v.iter().map(|s| (*s != "-").then(|| dec(s))).collect()
    };
    // Sale 3 has a quantity of zero.
    assert_eq!(
        col("each"),
        some(&["3.3333333333", "1.25", "-", "1", "0.3125", "4"])
    );
    assert_eq!(
        col("third"),
        some(&[
            "1",
            "0.6666666667",
            "0",
            "2.3333333333",
            "1.3333333333",
            "0.3333333333"
        ])
    );
    assert_eq!(col("light"), some(&["6", "4", "0", "14", "8", "2"]));
    assert_eq!(
        col("neg"),
        some(&["-2.3333333333", "-3.5", "-", "-1", "-1.75", "-7"])
    );
    // In a total, the row without an answer is left out.
    let r = one(
        pool,
        Sale::objects()
            .aggregate()
            .annotate("t", sum(decimal_div(F("price"), F("qty"))).into()),
    )
    .await;
    assert_eq!(dec(&text(&r["t"])), dec("9.8958333333"));
    // And as a filter: NULL matches nothing.
    use rustango::sql::CounterPool as _;
    let big = WhereExpr::ExprCompare {
        lhs: decimal_div(F("price"), F("qty")),
        op: Op::Gt,
        rhs: Expr::Literal(SqlValue::Decimal(dec("1.1"))),
    };
    let n = Sale::objects().where_raw(big).count(pool).await;
    assert_eq!(n.expect("filter"), 3);
}

/// The session's own time zone never moves a bucket.
async fn a_session_time_zone_changes_nothing(pool: &Pool) {
    use rustango::sql::raw_execute_tx;
    // (zone, reset): sqlx never resets a session variable on release.
    let zone = match pool.dialect().kind() {
        DialectKind::Mysql => Some(("SET time_zone = '-05:00'", "SET time_zone = '+00:00'")),
        DialectKind::Postgres => Some(("SET LOCAL TIME ZONE 'America/New_York'", "SELECT 1")),
        _ => None,
    };
    let mut tx = rustango::sql::write_transaction(pool).await.expect("begin");
    if let Some((set, _)) = zone {
        raw_execute_tx(set, Vec::new(), &mut tx)
            .await
            .expect("zone");
    }
    let q = Sale::objects()
        .aggregate()
        .group_by_expr("at", bucket(F("placed_at"), DateKind::Month))
        .group_by_expr("paid", bucket(F("paid_on"), DateKind::Month))
        .order_by(&[("at", false), ("paid", true)]);
    let rows = q.fetch_on(&mut tx).await;
    if let Some((_, reset)) = zone {
        raw_execute_tx(reset, Vec::new(), &mut tx)
            .await
            .expect("reset");
    }
    tx.rollback().await.expect("rollback");
    let rows = rows.expect("buckets");
    let all = |c: &str| -> Vec<SqlValue> {
        let days = rows.iter().map(|r| r[c].clone());
        let mut days: Vec<_> = days.filter(|v| *v != SqlValue::Null).collect();
        days.dedup();
        days
    };
    let want =
        |days: &[&str]| -> Vec<SqlValue> { days.iter().map(|d| SqlValue::Date(day(d))).collect() };
    let months = ["2025-12-01", "2026-01-01", "2026-06-01", "2026-07-01"];
    assert_eq!(all("at"), want(&months));
    assert_eq!(all("paid"), want(&months[..3]));
}

/// A name that is a column would win over the key on some backends.
async fn a_taken_name_is_refused(_: &Pool) {
    let by = |q: AggregateBuilder<Sale>| q.group_by_expr("k", F("qty") % 2_i32);
    let taken = |q: AggregateBuilder<Sale>| {
        let e = q.compile().unwrap_err();
        assert!(matches!(e, QueryError::GroupNameTaken { .. }), "{e:?}");
    };
    let q = || Sale::objects().aggregate();
    taken(q().group_by_expr("price", F("qty") % 2_i32));
    taken(by(by(q())));
    taken(by(q()).annotate("k", count_all().into()));
    // A typo inside a formula is found before the database sees it.
    for q in [
        q().annotate("t", sum(F("price") * F("qtty")).into()),
        q().group_by_expr("k", F("qtty") % 2_i32),
    ] {
        let e = q.compile().unwrap_err();
        assert!(matches!(e, QueryError::UnknownField { .. }), "{e:?}");
    }
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oagg_angle")]
pub struct Angle {
    #[rustango(primary_key)]
    pub id: i64,
    pub x: Option<f64>,
    pub n: i32,
    #[rustango(max_digits = 8, decimal_places = 3)]
    pub d: Decimal,
}

const ANGLES: [(Option<f64>, i32, &str); 6] = [
    (Some(0.0), 0, "0"),
    (Some(-0.5), 1, "-90.250"),
    (Some(std::f64::consts::FRAC_PI_4), -180, "180"),
    (Some(1.0e6), 360, "0.001"),
    (Some(-1.0e-9), i32::MAX, "99999.999"),
    (None, 1, "1"),
];

/// Each formula against the same one in Rust, NULL included.
async fn angles_are(
    pool: &Pool,
    formulas: Vec<(&'static str, Expr, fn(f64, f64, f64) -> f64)>,
    needs_x: bool,
) {
    let names: Vec<_> = formulas.iter().map(|(name, ..)| *name).collect();
    let mut q = Angle::objects().aggregate().group_by("id");
    for (name, e, _) in &formulas {
        q = q.annotate(name, max(e.clone()).into());
    }
    let rows = q.order_by(&[("id", false)]).fetch(pool).await;
    let rows = rows.unwrap_or_else(|e| panic!("{names:?}: {e}"));
    assert_eq!(rows.len(), ANGLES.len());
    for (row, (x, n, d)) in rows.iter().zip(ANGLES) {
        for (name, _, rust) in &formulas {
            let want = match x {
                None if needs_x => {
                    assert_eq!(row[*name], SqlValue::Null, "{name} of NULL");
                    continue;
                }
                x => rust(
                    x.unwrap_or_default(),
                    f64::from(n),
                    d.parse().expect("a number"),
                ),
            };
            match row[*name] {
                SqlValue::F64(got) => assert!(
                    (got - want).abs() <= 1e-9 * want.abs().max(1.0),
                    "{name} of {x:?}, {n}, {d}: {got} is not {want}"
                ),
                ref other => panic!("{name} is no f64: {other:?}"),
            }
        }
    }
}

/// One answer for float, integer and decimal arguments; SQLite refuses the
/// functions its build lacks, before anything runs.
async fn trigonometry_agrees(pool: &Pool) {
    use funcs::{atan2, cos, degrees, radians, sin, tan};
    use rustango::sql::FetcherPool as _;
    rustango::testkit::matrix::fresh_table::<Angle>(pool).await;
    for (id, (x, n, d)) in (1..).zip(ANGLES) {
        let d = dec(d);
        Angle { id, x, n, d }.insert(pool).await.expect("angle");
    }
    angles_are(
        pool,
        vec![
            ("rad_x", radians(F("x")), |x, _, _| x.to_radians()),
            ("deg_x", degrees(F("x")), |x, _, _| x.to_degrees()),
            // The factor applies to the whole argument.
            ("rad_sum", radians(F("x") + 90.0_f64), |x, _, _| {
                (x + 90.0).to_radians()
            }),
            ("back", degrees(radians(F("x"))), |x, _, _| x),
        ],
        true,
    )
    .await;
    angles_are(
        pool,
        vec![
            ("rad_n", radians(F("n")), |_, n, _| n.to_radians()),
            ("deg_n", degrees(F("n")), |_, n, _| n.to_degrees()),
            ("rad_d", radians(F("d")), |_, _, d| d.to_radians()),
            ("deg_d", degrees(F("d")), |_, _, d| d.to_degrees()),
            ("rad_lit", radians(180_i64), |_, _, _| std::f64::consts::PI),
        ],
        false,
    )
    .await;

    // Binds on both sides of the function, and in it.
    let half_turn = |lhs: Expr| {
        Angle::objects()
            .where_(Angle::n.gte(-200))
            .where_raw(WhereExpr::ExprCompare {
                lhs,
                op: Op::Lt,
                rhs: Expr::Literal(SqlValue::F64(-3.0)),
            })
            .where_(Angle::id.lt(100_i64))
    };
    let found = half_turn(radians(F("n") + 0_i32)).fetch(pool).await;
    let found: Vec<_> = found.expect("where").iter().map(|a| a.id).collect();
    assert_eq!(found, [3]);

    let refused = |e: Expr| async move {
        let e = Angle::objects()
            .where_raw(WhereExpr::ExprCompare {
                lhs: e,
                op: Op::Lt,
                rhs: Expr::Literal(SqlValue::F64(0.0)),
            })
            .fetch(pool)
            .await
            .expect_err("SQLite has no such function");
        assert!(
            matches!(e, ExecError::Sql(SqlError::OpNotSupportedInDialect { .. })),
            "{e:?}"
        );
    };
    if pool.dialect().kind() == DialectKind::Sqlite {
        for e in [sin(F("x")), cos(F("x")), tan(F("x")), atan2(F("x"), 1_i64)] {
            refused(e).await;
        }
        return;
    }
    angles_are(
        pool,
        vec![
            ("sin_x", sin(F("x")), |x, _, _| x.sin()),
            ("cos_x", cos(F("x")), |x, _, _| x.cos()),
            ("tan_x", tan(F("x")), |x, _, _| x.tan()),
            // `y` first: the quadrant tells the two apart.
            ("at_xn", atan2(F("x"), F("n")), |x, n, _| x.atan2(n)),
            ("at_nx", atan2(F("n"), F("x")), |x, n, _| n.atan2(x)),
            ("mix", sin(radians(F("d"))) * F("x"), |x, _, d| {
                d.to_radians().sin() * x
            }),
        ],
        true,
    )
    .await;
    angles_are(
        pool,
        vec![
            ("sin_n", sin(F("n")), |_, n, _| n.sin()),
            ("cos_d", cos(F("d")), |_, _, d| d.cos()),
            ("west", atan2(0_i64, -1_i64), |_, _, _| std::f64::consts::PI),
        ],
        false,
    )
    .await;
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_total_over_an_expression_keeps_its_type,
        binds_keep_their_order,
        an_empty_table_gives_null_or_the_default,
        an_integer_overflow_is_never_a_wrong_number,
        arithmetic_without_one_answer_is_refused,
        a_remainder_takes_whole_numbers,
        floor_and_ceil_have_one_type,
        bits_are_whole_numbers,
        a_decimal_constant_goes_into_a_formula,
        a_joined_column_works_in_totals_and_keys,
        a_bucket_is_the_same_date_everywhere,
        sales_per_month_of_a_plain_date,
        dates_takes_weeks_and_quarters,
        a_bucket_without_a_time_is_refused,
        a_key_with_binds_groups_sorts_and_filters,
        a_key_adds_to_values_and_alone_lists_its_values,
        a_division_is_decimal_and_null_for_zero,
        a_session_time_zone_changes_nothing,
        a_taken_name_is_refused,
        trigonometry_agrees,
    ],
}
