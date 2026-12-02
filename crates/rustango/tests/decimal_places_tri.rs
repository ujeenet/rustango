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
    let rows = rustango::sql::select_rows_as_json(pool, &q, &fields)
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
        .execute_pool(pool)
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
