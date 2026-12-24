//! The SQL of a total over a plain column never changes: expression indexes
//! and query plans are built on its text.

use rustango::core::aggregates::{
    any_value, avg, count, count_all, count_distinct, max, min, stddev, stddev_pop, sum, variance,
    variance_pop,
};
use rustango::core::{Column as _, Op};
use rustango::sql::{Dialect, MySql, Postgres, Sqlite};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "agg_golden")]
#[allow(dead_code)]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    pub qty: i32,
    pub price: f64,
    pub cost: rust_decimal::Decimal,
    pub live: bool,
}

/// The select list of `q`, or why it has none.
fn list(d: &dyn Dialect, q: &rustango::core::AggregateQuery) -> String {
    match d.compile_aggregate(q) {
        Ok(stmt) => {
            let sql = stmt.sql;
            sql.split(" FROM ").next().unwrap()["SELECT ".len()..].to_owned()
        }
        Err(e) => format!("{e}"),
    }
}

#[test]
fn a_column_total_keeps_its_sql() {
    let mut got = String::new();
    for e in [
        count_all(),
        count("qty"),
        count_distinct("qty"),
        sum("qty"),
        sum("price"),
        sum("cost"),
        avg("qty"),
        max("qty"),
        min("cost"),
        any_value("qty"),
        stddev("price"),
        stddev_pop("price"),
        variance("price"),
        variance_pop("price"),
        count_all().filter(Item::live.eq(true)),
        count_distinct("qty").filter(Item::live.eq(true)),
        sum("qty").filter(Item::live.eq(true)).default(0_i64),
        avg("cost").filter(Item::live.eq(true)),
        any_value("qty").filter(Item::live.eq(true)),
        max("price").default(1_i64),
    ] {
        let q = Item::objects().aggregate().annotate("t", e.into());
        let q = q.compile().unwrap();
        for d in [&Postgres as &dyn Dialect, &MySql, &Sqlite] {
            got += &format!("{}: {}\n", d.name(), list(d, &q));
        }
    }
    let q = Item::objects()
        .aggregate()
        .group_by("live")
        .annotate("n", sum("qty").filter(Item::price.gt(1.5)).into())
        .filter("n", Op::Gt, 3_i64)
        .order_by(&[("n", true), ("live", false)])
        .compile()
        .unwrap();
    for d in [&Postgres as &dyn Dialect, &MySql, &Sqlite] {
        got += &format!("{}: {}\n", d.name(), d.compile_aggregate(&q).unwrap().sql);
    }
    let want = include_str!("goldens/aggregate_columns.txt");
    assert_eq!(got, want, "\n{got}");
}
