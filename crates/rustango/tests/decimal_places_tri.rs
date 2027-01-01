//! `max_digits` / `decimal_places` on a `Decimal`: every backend reads the
//! same text at the declared scale, and refuses a value the column cannot hold.

#![cfg(all(
    feature = "forms",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::collections::HashMap;

use rust_decimal::Decimal;
use rustango::core::{AggregateExpr, Column as _, Model as _, QueryError, SqlValue};
use rustango::forms::ModelForm;
use rustango::sql::{CounterPool as _, ExecError, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "dec_places_price", app = "dec_places")]
pub struct Price {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_digits = 10, decimal_places = 2)]
    pub amount: Decimal,
    #[rustango(max_digits = 6, decimal_places = 3)]
    pub rate: Option<Decimal>,
}

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

/// `12.5`, `10` and `13.00`: SUM 35.50. AVG is left as it was: a float on PG and MySQL.
async fn seed(pool: &Pool) {
    for (id, amount, rate) in [
        (1, "12.5", Some("1.5")),
        (2, "10", None),
        (3, "13.00", Some("0.25")),
    ] {
        Price {
            id,
            amount: dec(amount),
            rate: rate.map(dec),
        }
        .insert(pool)
        .await
        .expect("seed");
    }
}

fn texts(v: &[Decimal]) -> Vec<String> {
    v.iter().map(ToString::to_string).collect()
}

fn text(v: &SqlValue) -> String {
    match v {
        SqlValue::Decimal(d) => d.to_string(),
        other => panic!("not a decimal: {other:?}"),
    }
}

fn ordered() -> rustango::query::QuerySet<Price> {
    Price::objects().order_by(&[("id", false)])
}

async fn model_reads_keep_the_declared_scale(pool: &Pool) {
    seed(pool).await;
    let rows = ordered().fetch(pool).await.expect("fetch");
    let amounts: Vec<_> = rows.iter().map(|p| p.amount).collect();
    assert_eq!(texts(&amounts), ["12.50", "10.00", "13.00"]);
    let rates: Vec<_> = rows.iter().map(|p| p.rate.map(|r| r.to_string())).collect();
    assert_eq!(rates, [Some("1.500".into()), None, Some("0.250".into())]);
}

async fn values_reads_keep_the_declared_scale(pool: &Pool) {
    seed(pool).await;
    let list = ordered()
        .values_list(&["amount", "rate"])
        .fetch(pool)
        .await
        .expect("values_list");
    assert_eq!(text(&list[0][0]), "12.50");
    assert_eq!(text(&list[0][1]), "1.500");
    assert_eq!(list[1][1], SqlValue::Null);
    let dict = ordered()
        .values_dict(&["amount"])
        .fetch(pool)
        .await
        .expect("values_dict");
    assert_eq!(text(&dict[1]["amount"]), "10.00");
    let flat = ordered()
        .values_list_flat("amount")
        .fetch::<Decimal>(pool)
        .await
        .expect("flat");
    assert_eq!(texts(&flat), ["12.50", "10.00", "13.00"]);
    let pairs: Vec<(i64, Option<Decimal>)> = ordered()
        .pluck_pairs("id", "rate", pool)
        .await
        .expect("pairs");
    assert_eq!(pairs[2].1.map(|d| d.to_string()), Some("0.250".into()));
}

async fn aggregates_keep_the_declared_scale(pool: &Pool) {
    seed(pool).await;
    let sum: Option<Decimal> = Price::objects().sum("amount", pool).await.expect("sum");
    let min: Option<Decimal> = Price::objects().min("amount", pool).await.expect("min");
    let max: Option<Decimal> = Price::objects().max("rate", pool).await.expect("max");
    let got: Vec<_> = [sum, min, max]
        .iter()
        .map(|d| d.unwrap().to_string())
        .collect();
    assert_eq!(got, ["35.50", "10.00", "1.500"]);
    let rows = Price::objects()
        .aggregate()
        .annotate("s", AggregateExpr::Sum("amount"))
        .annotate("m", AggregateExpr::Max("amount"))
        .annotate("n", AggregateExpr::Count(Some("amount")))
        .fetch(pool)
        .await
        .expect("aggregate");
    let r = &rows[0];
    assert_eq!([text(&r["s"]), text(&r["m"])], ["35.50", "13.00"]);
    assert!(matches!(r["n"], SqlValue::I64(3)), "{:?}", r["n"]);
}

async fn json_reads_keep_the_declared_scale(pool: &Pool) {
    seed(pool).await;
    let q = ordered().compile().expect("compile");
    let fields: Vec<_> = Price::SCHEMA.scalar_fields().collect();
    let rows = rustango::sql::select_rows_as_json(&q, &fields, pool)
        .await
        .expect("json");
    assert_eq!(rows[0]["amount"], "12.50");
    assert_eq!(rows[0]["rate"], "1.500");
    assert_eq!(rows[1]["amount"], "10.00");
    assert!(rows[1]["rate"].is_null());
}

fn refused(e: &ExecError) -> &'static str {
    match e {
        ExecError::Query(QueryError::ValidatorFailed { validator, .. }) => validator,
        other => panic!("not a digit refusal: {other:?}"),
    }
}

/// PG and MySQL round extra fraction digits and SQLite keeps them, so the
/// ORM refuses them itself; extra whole digits too.
async fn writes_refuse_what_the_column_cannot_hold(pool: &Pool) {
    seed(pool).await;
    let too_fine = Price {
        id: 9,
        amount: dec("1.005"),
        rate: None,
    };
    let e = too_fine.insert(pool).await.expect_err("fraction");
    assert_eq!(refused(&e), "max_decimal_places");
    let too_big = Price {
        id: 9,
        amount: dec("123456789.5"),
        rate: None,
    };
    let e = too_big.insert(pool).await.expect_err("whole");
    assert_eq!(refused(&e), "max_whole_digits");
    let e = Price::objects()
        .where_(Price::id.eq(1_i64))
        .update()
        .set("rate", dec("0.0001"))
        .execute(pool)
        .await
        .expect_err("update");
    assert_eq!(refused(&e), "max_decimal_places");
    // The widest values that fit are kept as written.
    Price {
        id: 9,
        amount: dec("-99999999.99"),
        rate: Some(dec("999.999")),
    }
    .insert(pool)
    .await
    .expect("fits");
    let n = Price::objects().count(pool).await.expect("count");
    assert_eq!(n, 4, "nothing refused was written");
}

async fn forms_refuse_what_the_column_cannot_hold(_pool: &Pool) {
    let data = |amount: &str| {
        HashMap::from([
            ("id".to_owned(), "1".to_owned()),
            ("amount".to_owned(), amount.to_owned()),
        ])
    };
    let errors = ModelForm::new(Price::SCHEMA, data("12.345")).validate();
    assert!(errors.fields().contains_key("amount"), "{errors:?}");
    let errors = ModelForm::new(Price::SCHEMA, data("12.340")).validate();
    assert!(errors.is_empty(), "{errors:?}");
}

tri_dialect_test! {
    model: Price,
    scenarios: [
        model_reads_keep_the_declared_scale,
        values_reads_keep_the_declared_scale,
        aggregates_keep_the_declared_scale,
        json_reads_keep_the_declared_scale,
        writes_refuse_what_the_column_cannot_hold,
        forms_refuse_what_the_column_cannot_hold,
    ],
}

/// Totals over a joined model's or a relation's columns. The writer took a
/// column it did not find on the base model for an integer and rounded them.
mod joined {
    use super::*;
    use chrono::{DateTime, NaiveDate, TimeZone as _, Utc};
    use rustango::core::aggregates::{avg, max, min, sum};
    use rustango::core::window::{
        avg_over, first_value, lag, last_value, lead, max_over, min_over, sum_over, WindowBuilder,
    };
    use rustango::core::{joins::aliased, Join, Op, WhereExpr};
    use rustango::sql::ForeignKey;
    use rustango::testkit::matrix::{drop_table, fresh_table};
    use uuid::Uuid;

    #[derive(Model, Debug, Clone)]
    #[rustango(
        table = "dec_places_buyer",
        app = "dec_places",
        reverse_has(name = "bills", child = "Bill", child_fk_column = "buyer_id"),
        m2m(
            name = "seen",
            to = "dec_places_bill",
            through = "dec_places_seen",
            src = "buyer_id",
            dst = "bill_id",
            auto_create = false
        )
    )]
    pub struct Buyer {
        #[rustango(primary_key)]
        pub id: i64,
    }

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "dec_places_bill", app = "dec_places")]
    pub struct Bill {
        #[rustango(primary_key)]
        pub id: i64,
        #[rustango(column = "buyer_id")]
        pub buyer: ForeignKey<Buyer>,
        #[rustango(max_digits = 10, decimal_places = 2)]
        pub total: Decimal,
        pub weight: f64,
        pub qty: i64,
    }

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "dec_places_seen", app = "dec_places")]
    pub struct Seen {
        #[rustango(primary_key)]
        pub id: i64,
        pub buyer_id: i64,
        pub bill_id: i64,
    }

    /// One payment for each bill.
    #[derive(Model, Debug, Clone)]
    #[rustango(table = "dec_places_payment", app = "dec_places")]
    pub struct Payment {
        #[rustango(primary_key)]
        pub id: i64,
        #[rustango(column = "bill_id")]
        pub bill: ForeignKey<Bill>,
        #[rustango(max_length = 10)]
        pub way: String,
    }

    async fn setup(pool: &Pool) {
        for t in [Payment::SCHEMA, Seen::SCHEMA, Bill::SCHEMA] {
            drop_table(pool, t.table).await;
        }
        fresh_table::<Buyer>(pool).await;
        fresh_table::<Bill>(pool).await;
        fresh_table::<Seen>(pool).await;
        fresh_table::<Payment>(pool).await;
        Buyer { id: 1 }.insert(pool).await.expect("buyer");
        for (id, total, weight, way) in [
            (1, "10.25", 1.5, "card"),
            (2, "0.50", 0.75, "card"),
            (3, "2.40", 0.5, "cash"),
        ] {
            let bill = ForeignKey::new(id);
            let buyer = ForeignKey::new(1);
            let (total, qty) = (dec(total), id);
            Bill {
                id,
                buyer,
                total,
                weight,
                qty,
            }
            .insert(pool)
            .await
            .expect("bill");
            let seen = Seen {
                id,
                buyer_id: 1,
                bill_id: id,
            };
            seen.insert(pool).await.expect("seen");
            let way = way.into();
            Payment { id, bill, way }
                .insert(pool)
                .await
                .expect("payment");
        }
    }

    fn bill_join() -> Join {
        Join::inner(
            Bill::SCHEMA,
            "b",
            WhereExpr::ExprCompare {
                lhs: aliased("b", "id"),
                op: Op::Eq,
                rhs: aliased("dec_places_payment", "bill_id"),
            },
        )
        .with_project(vec!["total", "weight", "qty"])
    }

    fn float(v: &SqlValue) -> f64 {
        match v {
            SqlValue::F64(x) => *x,
            SqlValue::Decimal(d) => d.to_string().parse().unwrap(),
            other => panic!("not a number with a fraction: {other:?}"),
        }
    }

    fn close(v: &SqlValue, want: f64) {
        assert!((float(v) - want).abs() < 1e-6, "{v:?} is not {want}");
    }

    async fn joined_columns_keep_their_type(pool: &Pool) {
        // Plain, and out of the derived table a DISTINCT needs.
        for (qs, p) in [
            (Payment::objects().join(bill_join()), ""),
            (Payment::objects().join(bill_join()).distinct(), "b__"),
        ] {
            let c = |name: &str| -> &'static str { format!("{p}{name}").leak() };
            let rows = qs
                .aggregate()
                .annotate("total", sum(c("total")).into())
                .annotate(
                    "some",
                    sum(c("total")).filter(Payment::way.eq("card")).into(),
                )
                .annotate(
                    "none",
                    sum(c("total"))
                        .filter(Payment::way.eq("x"))
                        .default(dec("0.75"))
                        .into(),
                )
                .annotate("weight", sum(c("weight")).into())
                .annotate("qty", sum(c("qty")).into())
                .annotate("mean", avg(c("total")).into())
                .annotate("top", max(c("total")).into())
                .annotate("low", min(c("total")).into())
                .annotate("heavy", max(c("weight")).into())
                .fetch(pool)
                .await
                .expect("joined aggregates");
            let r = &rows[0];
            let texts = ["total", "some", "none", "top", "low"].map(|k| text(&r[k]));
            assert_eq!(texts, ["13.15", "10.75", "0.75", "10.25", "0.50"], "{p}");
            close(&r["weight"], 2.75);
            close(&r["mean"], 13.15 / 3.0);
            close(&r["heavy"], 1.5);
            assert_eq!(r["qty"], SqlValue::I64(6), "{p}");
        }
    }

    async fn joined_groups_and_having_keep_their_type(pool: &Pool) {
        let grouped = || {
            Payment::objects()
                .join(bill_join())
                .aggregate()
                .group_by("way")
                .annotate("total", sum("total").into())
                .annotate("weight", sum("weight").into())
                .order_by(&[("way", false)])
        };
        let rows = grouped().fetch(pool).await.expect("grouped");
        let totals: Vec<_> = rows.iter().map(|r| text(&r["total"])).collect();
        assert_eq!(totals, ["10.75", "2.40"]);
        close(&rows[0]["weight"], 2.25);
        close(&rows[1]["weight"], 0.5);
        for (alias, op, value, want) in [
            ("total", Op::Gt, SqlValue::Decimal(dec("10.74")), 1),
            ("total", Op::Lt, SqlValue::Decimal(dec("10.76")), 2),
            ("total", Op::Eq, SqlValue::Decimal(dec("2.40")), 1),
            ("weight", Op::Eq, SqlValue::F64(2.25), 1),
        ] {
            let q = grouped().filter(alias, op, value.clone());
            let rows = q.fetch(pool).await.expect("having");
            assert_eq!(rows.len(), want, "{alias} {op:?} {value:?}");
        }
    }

    async fn relation_totals_keep_their_type(pool: &Pool) {
        for rel in ["bills", "seen"] {
            let rows = Buyer::objects()
                .annotate_sum(rel, "total")
                .annotate_sum(rel, "weight")
                .annotate_sum(rel, "qty")
                .annotate_avg(rel, "total")
                .annotate_max(rel, "total")
                .annotate_min(rel, "total")
                .fetch(pool)
                .await
                .expect("relation aggregates");
            let r = &rows[0];
            let v = |kind: &str, col: &str| &r[&format!("{rel}_{kind}_{col}")];
            let texts = ["sum", "max", "min"].map(|k| text(v(k, "total")));
            assert_eq!(texts, ["13.15", "10.25", "0.50"], "{rel}");
            close(v("sum", "weight"), 2.75);
            close(v("avg", "total"), 13.15 / 3.0);
            assert_eq!(*v("sum", "qty"), SqlValue::I64(6), "{rel}");
        }
    }

    /// A windowed total has the value kind of the plain one, on every backend.
    async fn windowed_totals_read_as_plain_ones(pool: &Pool) {
        let plain = Bill::objects()
            .aggregate()
            .annotate("s_total", sum("total").into())
            .annotate("s_weight", sum("weight").into())
            .annotate("s_qty", sum("qty").into())
            .annotate("a_total", avg("total").into())
            .annotate("a_qty", avg("qty").into());
        let plain = plain.fetch(pool).await.expect("plain").remove(0);
        let rows = Bill::objects()
            .aggregate()
            .group_by("id")
            .group_by("total")
            .group_by("weight")
            .group_by("qty")
            .annotate("s_total", sum_over("total").into())
            .annotate("s_weight", sum_over("weight").into())
            .annotate("s_qty", sum_over("qty").into())
            .annotate("a_total", avg_over("total").into())
            .annotate("a_qty", avg_over("qty").into());
        let rows = rows.fetch(pool).await.expect("windowed");
        assert_eq!(rows.len(), 3);
        for r in &rows {
            assert_eq!(text(&r["s_total"]), "13.15");
            assert_eq!(r["s_qty"], SqlValue::I64(6));
            for (k, v) in &plain {
                let (a, b) = (std::mem::discriminant(&r[k]), std::mem::discriminant(v));
                assert_eq!(a, b, "{k}: {:?} and {v:?}", r[k]);
            }
            close(&r["s_weight"], 2.75);
            close(&r["a_total"], 13.15 / 3.0);
            close(&r["a_qty"], 2.0);
        }
    }

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "dec_places_reading", app = "dec_places")]
    pub struct Reading {
        #[rustango(primary_key)]
        pub id: i64,
        #[rustango(max_digits = 10, decimal_places = 2)]
        pub price: Decimal,
        pub loose: Decimal,
        pub small: i32,
        pub ratio: f64,
        #[rustango(max_length = 10)]
        pub label: String,
        pub day: NaiveDate,
        pub at: DateTime<Utc>,
        pub live: bool,
        pub token: Uuid,
    }

    /// A window function that returns a column's value gives the column's kind.
    async fn windowed_values_keep_the_columns_kind(pool: &Pool) {
        fresh_table::<Reading>(pool).await;
        let at = Utc.with_ymd_and_hms(2026, 7, 3, 4, 5, 6).unwrap();
        let (day, token) = (at.date_naive(), Uuid::from_u128(7));
        for id in [1, 2] {
            Reading {
                id,
                price: dec("2.50"),
                loose: dec("1.25"),
                small: 7,
                ratio: 0.5,
                label: "a".into(),
                day,
                at,
                live: true,
                token,
            }
            .insert(pool)
            .await
            .expect("reading");
        }
        // PostgreSQL has no MIN of a bool or a UUID.
        for (col, want, has_min) in [
            ("price", SqlValue::Decimal(dec("2.50")), true),
            ("loose", SqlValue::Decimal(dec("1.25")), true),
            ("small", SqlValue::I32(7), true),
            ("ratio", SqlValue::F64(0.5), true),
            ("label", SqlValue::String("a".into()), true),
            ("day", SqlValue::Date(day), true),
            ("at", SqlValue::DateTime(at), true),
            ("live", SqlValue::Bool(true), false),
            ("token", SqlValue::Uuid(token), false),
        ] {
            let by_id = |w: WindowBuilder| w.order_by(&[("id", false)]);
            let mut q = Reading::objects()
                .aggregate()
                .group_by("id")
                .group_by(col)
                .annotate("first", by_id(first_value(col)).into())
                .annotate("last", by_id(last_value(col)).into())
                .annotate("lag", by_id(lag(col, 1, None)).into())
                .annotate("lead", by_id(lead(col, 1, None)).into())
                .annotate("lag_or", by_id(lag(col, 1, Some(want.clone()))).into())
                .order_by(&[("id", false)]);
            if has_min {
                q = q
                    .annotate("min", min_over(col).into())
                    .annotate("max", max_over(col).into());
            }
            let rows = q.fetch(pool).await;
            let rows = rows.unwrap_or_else(|e| panic!("{col}: {e:?}"));
            for (i, row) in rows.iter().enumerate() {
                for (name, got) in row.iter().filter(|(k, _)| *k != "id") {
                    // No row before the first, none after the last.
                    let none = (i == 0 && name == "lag") || (i == 1 && name == "lead");
                    let want = if none { &SqlValue::Null } else { &want };
                    assert_eq!(got, want, "{name} of {col}, row {i}");
                }
            }
            let SqlValue::Decimal(d) = &want else {
                continue;
            };
            assert_eq!(text(&rows[0]["max"]), d.to_string(), "{col}");
        }
    }

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "dec_places_wide", app = "dec_places")]
    pub struct Wide {
        #[rustango(primary_key)]
        pub id: i64,
        pub n: Decimal,
    }

    /// Whole decimals past `i64`: exact, or an error on SQLite, whose sum of
    /// whole numbers is 64 bits wide.
    async fn a_wide_total_is_exact_or_an_error(pool: &Pool) {
        fresh_table::<Wide>(pool).await;
        let big = dec("9000000000000000000");
        for id in [1, 2] {
            Wide { id, n: big }.insert(pool).await.expect("wide");
        }
        let flat = Wide::objects().sum::<Decimal>("n", pool).await;
        let rows = Wide::objects()
            .aggregate()
            .annotate("s", sum("n").into())
            .fetch(pool)
            .await;
        let one = Wide::objects()
            .where_(Wide::id.eq(1_i64))
            .sum::<Decimal>("n", pool)
            .await;
        assert_eq!(one.expect("one"), Some(big));
        if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
            assert!(flat.is_err() && rows.is_err(), "{flat:?} {rows:?}");
            return;
        }
        let want = dec("18000000000000000000");
        assert_eq!(flat.expect("flat"), Some(want));
        assert_eq!(rows.expect("rows")[0]["s"], SqlValue::Decimal(want));
    }

    tri_dialect_test! {
        setup: setup,
        scenarios: [
            joined_columns_keep_their_type,
            joined_groups_and_having_keep_their_type,
            relation_totals_keep_their_type,
            a_wide_total_is_exact_or_an_error,
            windowed_totals_read_as_plain_ones,
            windowed_values_keep_the_columns_kind,
        ],
    }
}

/// The reads a derive writes for itself: an audit's before-image and the
/// generated column after an insert.
mod written_back {
    use super::*;
    use rustango::orm::audit::{self, AuditLog};
    use rustango::prelude::*;
    use rustango::sql::Auto;
    use rustango::testkit::matrix::fresh_table;

    #[derive(Model, Debug, Clone)]
    #[rustango(
        table = "dec_places_audited",
        app = "dec_places",
        audit(track = "amount, rate")
    )]
    pub struct Audited {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_digits = 10, decimal_places = 2)]
        pub amount: Decimal,
        #[rustango(max_digits = 10, decimal_places = 1)]
        pub rate: Option<Decimal>,
        #[rustango(max_digits = 10, decimal_places = 2, generated_as = "amount + 1")]
        pub next: Decimal,
    }

    /// No declared scale: MySQL pads `price` to 28 places.
    #[derive(Model, Debug, Clone)]
    #[rustango(
        table = "dec_places_loose",
        app = "dec_places",
        audit(track = "price, fee, note")
    )]
    pub struct Loose {
        #[rustango(primary_key)]
        pub id: i64,
        pub price: Decimal,
        #[rustango(max_digits = 10, decimal_places = 2)]
        pub fee: Decimal,
        #[rustango(max_length = 20)]
        pub note: String,
    }

    async fn loose_changes(pool: &Pool) -> Vec<serde_json::Value> {
        let rows = AuditLog::objects()
            .filter("entity_table", Loose::SCHEMA.table)
            .filter("operation", "update")
            .order_by(&[("id", false)]);
        let rows = rows.fetch(pool).await.expect("audit rows");
        rows.into_iter().map(|r| r.changes).collect()
    }

    /// The old and new value are written the same way, with every real digit.
    async fn an_unsized_decimal_is_logged_only_when_it_changed(pool: &Pool) {
        fresh_table::<Loose>(pool).await;
        let old = AuditLog::delete_where("entity_table", Loose::SCHEMA.table, pool);
        old.await.expect("clear audit rows");
        let mut row = Loose {
            id: 1,
            price: dec("1.5"),
            fee: dec("20.00"),
            note: "a".into(),
        };
        row.insert(pool).await.expect("insert");
        // The same numbers typed another way.
        (row.price, row.fee, row.note) = (dec("1.50"), dec("20"), "b".into());
        row.save(pool).await.expect("save the note");
        row.price = dec("2.25");
        row.save(pool).await.expect("save the price");
        let log = loose_changes(pool).await;
        let want = serde_json::json!([
            {"note": {"before": "a", "after": "b"}},
            {"price": {"before": "1.5", "after": "2.25"}},
        ]);
        assert_eq!(serde_json::Value::from(log), want);

        // SQLite keeps 15 digits of a number.
        if pool.dialect().kind() != rustango::sql::DialectKind::Sqlite {
            let long = "1.2345678901234567890123456789";
            row.price = dec(long);
            row.save(pool).await.expect("save a long price");
            row.price = dec("3");
            row.save(pool).await.expect("save a whole price");
            let log = loose_changes(pool).await;
            assert_eq!(log[2]["price"]["after"], long);
            assert_eq!(log[3]["price"]["before"], long);
            assert_eq!(log[3]["price"]["after"], "3");
        }
    }

    async fn setup(pool: &Pool) {
        fresh_table::<Audited>(pool).await;
        audit::ensure_table(pool).await.expect("audit table");
        let old = AuditLog::delete_where("entity_table", Audited::SCHEMA.table, pool);
        old.await.expect("clear audit rows");
    }

    /// SQLite logged `null` for the old value, and an unchanged one as changed.
    async fn an_audited_decimal_keeps_its_old_value(pool: &Pool) {
        let mut row = Audited {
            id: Auto::Unset,
            amount: dec("12.50"),
            rate: Some(dec("1.5")),
            next: Decimal::ZERO,
        };
        row.insert(pool).await.expect("insert");
        if pool.dialect().kind() != rustango::sql::DialectKind::Mysql {
            assert_eq!(row.next.to_string(), "13.50", "the generated column");
        }
        row.amount = dec("20.00");
        row.save(pool).await.expect("save");
        let updates = AuditLog::objects()
            .filter("entity_table", Audited::SCHEMA.table)
            .filter("operation", "update");
        let updates = updates.fetch(pool).await.expect("audit rows");
        let changes = &updates[0].changes;
        assert_eq!(changes["amount"]["before"], "12.50", "{changes}");
        assert_eq!(changes["amount"]["after"], "20.00", "{changes}");
        assert!(changes.get("rate").is_none(), "{changes}");
    }

    tri_dialect_test! {
        setup: setup,
        scenarios: [
            an_audited_decimal_keeps_its_old_value,
            an_unsized_decimal_is_logged_only_when_it_changed,
        ],
    }
}
