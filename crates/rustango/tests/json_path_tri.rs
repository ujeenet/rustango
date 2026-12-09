//! JSON path lookups on every backend — one body, three dialects
//! (#296, #1461).
//!
//! Replaces `json_path_mysql_live.rs` and `json_path_sqlite_live.rs`.
//! **PostgreSQL had no JSON-path suite at all**, which is the odd part:
//! it has the richest JSON support of the three — `jsonb`, `->`, `->>`,
//! `#>` — and the least coverage of it here. Not a decision, just the
//! cost of writing a third copy by hand.
//!
//! What is asserted is that the *emitted SQL executes*. Each dialect
//! spells the extraction differently —
//!
//! | | emission |
//! |---|---|
//! | PostgreSQL | `data ->> 'city'` |
//! | MySQL | `JSON_UNQUOTE(JSON_EXTRACT(data, '$.city'))` |
//! | SQLite | `json_extract(data, '$.city')` |
//!
//! — so a writer that produces something plausible but unparseable is
//! the failure this catches, and it can only be caught by handing the
//! statement to a real database. `EXPLAIN` does that without depending
//! on the row data matching.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::funcs::{json_path, json_path_indexed};
use rustango::core::{Expr, JsonPathStep, Op, SqlValue, WhereExpr, F};
use rustango::sql::{explain_pool, Auto, ExplainOptions, Pool};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "json_path_tri_demo")]
#[rustango(app = "json_path_tri")]
#[allow(dead_code)]
pub struct Demo {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// `JSONB` on PostgreSQL, `JSON` on MySQL, `TEXT` on SQLite — picked
    /// by the emitter. The three files this replaces each hand-wrote
    /// their own column type, which is why none of them could be run
    /// anywhere else.
    pub data: serde_json::Value,
}

async fn seeded(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Demo>(pool).await;

    let mut row = Demo {
        id: Auto::Unset,
        data: serde_json::json!({
            "address": { "city": "NYC" },
            "items": [ { "name": "x" } ],
        }),
    };
    row.insert(pool).await.expect("seed JSON row");
}

/// Compile a predicate around `e` and hand it to the database.
///
/// `EXPLAIN` rather than `SELECT`: the claim is that the emission is
/// executable SQL for this dialect, and a plan proves the server
/// accepted it without the test also having to agree about what the
/// rows contain.
async fn assert_expr_executes(pool: &Pool, e: Expr) {
    use rustango::query::QuerySet;

    let qs = QuerySet::<Demo>::default().where_raw(WhereExpr::ExprCompare {
        lhs: e,
        op: Op::Eq,
        rhs: Expr::Literal(SqlValue::String("NYC".into())),
    });
    let q = qs.compile().expect("compile");
    let plan = explain_pool(&q, ExplainOptions::default(), pool)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "the emitted JSON-path SQL was rejected by {}: {e}",
                pool.dialect().name()
            )
        });
    assert!(!plan.is_empty(), "expected a non-empty plan");
}

async fn a_single_key_path_executes(pool: &Pool) {
    assert_expr_executes(pool, json_path(F("data"), &["city"], true)).await;
}

async fn a_nested_key_path_executes(pool: &Pool) {
    assert_expr_executes(pool, json_path(F("data"), &["address", "city"], true)).await;
}

/// Array indexing is where the three spellings diverge most — `->0`,
/// `$[0]`, `$.items[0]` — so it is the step most likely to emit
/// something one backend cannot parse.
async fn an_array_indexed_path_executes(pool: &Pool) {
    assert_expr_executes(
        pool,
        json_path_indexed(
            F("data"),
            [
                JsonPathStep::Key("items".into()),
                JsonPathStep::Index(0),
                JsonPathStep::Key("name".into()),
            ],
            true,
        ),
    )
    .await;
}

/// Rows where `data` equals `v`, or `json_path(data, key, text) = s`.
async fn count_json_eq(pool: &Pool, v: serde_json::Value) -> i64 {
    use rustango::sql::CounterPool as _;
    rustango::query::QuerySet::<Demo>::default()
        .filter("data", SqlValue::Json(v))
        .count(pool)
        .await
        .expect("count")
}

async fn count_text_eq(pool: &Pool, key: &str, s: &str) -> i64 {
    use rustango::sql::CounterPool as _;
    rustango::query::QuerySet::<Demo>::default()
        .where_raw(WhereExpr::ExprCompare {
            lhs: json_path(F("data"), &[key], true),
            op: Op::Eq,
            rhs: Expr::Literal(SqlValue::String(s.into())),
        })
        .count(pool)
        .await
        .expect("count")
}

/// #1898: MySQL compared a JSON column to the JSON bound as text.
async fn json_equality_matches(pool: &Pool) {
    let v = serde_json::json!({"n": 1, "b": true});
    Demo {
        id: Auto::Unset,
        data: v.clone(),
    }
    .insert(pool)
    .await
    .expect("seed");
    assert_eq!(count_json_eq(pool, v.clone()).await, 1);
    assert_eq!(count_json_eq(pool, serde_json::json!({"n": 2})).await, 0);
    // The null-safe `<=>` binds JSON the same way.
    use rustango::sql::CounterPool as _;
    let same = rustango::query::QuerySet::<Demo>::default()
        .filter_op("data", Op::IsNotDistinctFrom, SqlValue::Json(v))
        .count(pool)
        .await
        .expect("count");
    assert_eq!(same, 1, "IS NOT DISTINCT FROM");
}

/// A JSON column compares by value, not by its text (MariaDB and SQLite store text).
async fn json_column_equality_compares_values(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"a": 1, "b": [1, 2]}),
    }
    .insert(pool)
    .await
    .expect("seed");
    let same = serde_json::json!({"b": [1, 2], "a": 1.0});
    assert_eq!(count_json_eq(pool, same.clone()).await, 1, "1 = 1.0");
    let ne = rustango::query::QuerySet::<Demo>::default()
        .filter_op("data", Op::Ne, SqlValue::Json(same))
        .count(pool)
        .await
        .expect("count");
    assert_eq!(ne, 1, "<> matches only the seeded row");
    let swapped = serde_json::json!({"a": 1, "b": [2, 1]});
    assert_eq!(count_json_eq(pool, swapped).await, 0, "array order");
    Demo {
        id: Auto::Unset,
        data: serde_json::json!(1.0),
    }
    .insert(pool)
    .await
    .expect("seed");
    assert_eq!(
        count_json_eq(pool, serde_json::json!(1)).await,
        1,
        "scalar 1 = 1.0"
    );
    assert_eq!(
        count_json_eq(pool, serde_json::json!(true)).await,
        0,
        "true <> 1"
    );
}

/// #1898: SQLite's as_text path returned the number 1 and the bool 1.
async fn json_as_text_is_text(pool: &Pool) {
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"n": 1, "b": true, "f": false, "s": "x", "z": null}),
    }
    .insert(pool)
    .await
    .expect("seed");
    assert_eq!(count_text_eq(pool, "n", "1").await, 1, "number as text");
    assert_eq!(count_text_eq(pool, "b", "true").await, 1, "bool as text");
    assert_eq!(count_text_eq(pool, "f", "false").await, 1, "false as text");
    assert_eq!(count_text_eq(pool, "s", "x").await, 1, "string unquoted");
    assert_eq!(
        count_text_eq(pool, "z", "null").await,
        0,
        "JSON null is NULL"
    );
}

async fn count_path(pool: &Pool, key: &str, as_text: bool, op: Op, v: SqlValue) -> i64 {
    use rustango::sql::CounterPool as _;
    rustango::query::QuerySet::<Demo>::default()
        .where_raw(WhereExpr::ExprCompare {
            lhs: json_path(F("data"), &[key], as_text),
            op,
            rhs: Expr::Literal(v),
        })
        .count(pool)
        .await
        .expect("count")
}

async fn seed_counts(pool: &Pool) {
    for data in [
        serde_json::json!({"c": 7, "s": "foo", "b": true}),
        serde_json::json!({"c": 10}),
        serde_json::json!({"c": 3}),
    ] {
        Demo {
            id: Auto::Unset,
            data,
        }
        .insert(pool)
        .await
        .expect("seed");
    }
}

/// SQLite compared the as_text path with a number as text vs integer.
async fn json_as_text_compares_with_a_number(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        return; // PG has no `text > bigint`.
    }
    seed_counts(pool).await;
    assert_eq!(
        count_path(pool, "c", true, Op::Gt, SqlValue::I64(5)).await,
        2
    );
    assert_eq!(
        count_path(pool, "c", true, Op::Lt, SqlValue::I64(5)).await,
        1
    );
    assert_eq!(
        count_path(pool, "c", true, Op::Eq, SqlValue::F64(10.0)).await,
        1
    );
}

/// SQLite compared the extracted SQL value with the JSON text.
async fn json_path_equals_a_json_scalar(pool: &Pool) {
    seed_counts(pool).await;
    for (key, v) in [
        ("c", serde_json::json!(7)),
        ("s", serde_json::json!("foo")),
        ("b", serde_json::json!(true)),
    ] {
        let n = count_path(pool, key, false, Op::Eq, SqlValue::Json(v.clone())).await;
        assert_eq!(n, 1, "{key} = {v}");
    }
}

/// SQLite matched no JSON null and compared objects as text.
async fn json_path_equals_null_and_reordered_object(pool: &Pool) {
    for data in [
        serde_json::json!({"z": null, "o": {"a": 1, "b": [1, 2]}}),
        serde_json::json!({"o": {"a": 1}}),
    ] {
        Demo {
            id: Auto::Unset,
            data,
        }
        .insert(pool)
        .await
        .expect("seed");
    }
    let json = |v: serde_json::Value| SqlValue::Json(v);
    let null = || json(serde_json::Value::Null);
    assert_eq!(
        count_path(pool, "z", false, Op::Eq, null()).await,
        1,
        "= null"
    );
    assert_eq!(
        count_path(pool, "z", false, Op::Ne, null()).await,
        0,
        "<> null"
    );
    let reordered = || json(serde_json::json!({"b": [1, 2], "a": 1}));
    assert_eq!(
        count_path(pool, "o", false, Op::Eq, reordered()).await,
        1,
        "key order"
    );
    assert_eq!(
        count_path(pool, "o", false, Op::Ne, reordered()).await,
        1,
        "<> object"
    );
    let swapped = json(serde_json::json!({"a": 1, "b": [2, 1]}));
    assert_eq!(
        count_path(pool, "o", false, Op::Eq, swapped).await,
        0,
        "array order"
    );
    let empty = json(serde_json::json!({}));
    assert_eq!(
        count_path(pool, "o", false, Op::Eq, empty).await,
        0,
        "empty object"
    );
}

/// Numbers inside an object compare by value, as PG and MySQL do: 1 = 1.0.
async fn json_object_numbers_compare_by_value(pool: &Pool) {
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"n": {"x": 1, "y": 9007199254740993_i64}}),
    }
    .insert(pool)
    .await
    .expect("seed");
    let obj = |x: serde_json::Value| {
        SqlValue::Json(serde_json::json!({"x": x, "y": 9007199254740993_i64}))
    };
    for (x, want) in [
        (serde_json::json!(1.0), 1),
        (serde_json::json!(1), 1),
        (serde_json::json!(1.5), 0),
        (serde_json::json!("1"), 0),
    ] {
        let n = count_path(pool, "n", false, Op::Eq, obj(x.clone())).await;
        assert_eq!(n, want, "x = {x}");
    }
}

/// A key starting with a digit is a valid path step on every backend.
async fn a_digit_led_key_matches(pool: &Pool) {
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"2fa": "on", "e1": "x"}),
    }
    .insert(pool)
    .await
    .expect("seed");
    assert_eq!(count_text_eq(pool, "2fa", "on").await, 1);
    assert_eq!(count_text_eq(pool, "e1", "x").await, 1);
}

/// MariaDB has no `CAST(… AS JSON)`; a JSON insert and a text path must
/// still run there under the MySQL dialect.
async fn json_round_trips_on_every_mysql_flavour(pool: &Pool) {
    use rustango::sql::FetcherPool as _;
    let data = serde_json::json!({"s": "x", "z": null});
    let mut row = Demo {
        id: Auto::Unset,
        data: data.clone(),
    };
    row.insert(pool).await.expect("insert JSON");
    let id = row.id.get().copied().expect("id");
    let back: Vec<Demo> = rustango::query::QuerySet::<Demo>::default()
        .filter("id", id)
        .fetch(pool)
        .await
        .expect("fetch");
    assert_eq!(back[0].data, data);
    assert_eq!(count_text_eq(pool, "s", "x").await, 1);
    assert_eq!(
        count_text_eq(pool, "z", "null").await,
        0,
        "JSON null is NULL"
    );
}

/// Rows matching `Demo::data.<lookup>(needle)`, a LIKE over the JSON text.
async fn count_like(pool: &Pool, lookup: &str, needle: &str) -> i64 {
    use rustango::core::Column as _;
    use rustango::sql::CounterPool as _;
    let filter = match lookup {
        "contains" => Demo::data.contains(needle),
        _ => Demo::data.icontains(needle),
    };
    rustango::query::QuerySet::<Demo>::default()
        .where_(filter)
        .count(pool)
        .await
        .expect("count")
}

/// LIKE over a JSON column agrees across backends for a substring of one
/// key or string value; the text around values differs (SQLite is compact).
async fn json_text_search_agrees_inside_a_value(pool: &Pool) {
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"name": "Alice Smith", "tags": ["red"]}),
    }
    .insert(pool)
    .await
    .expect("seed");
    assert_eq!(count_like(pool, "icontains", "alice").await, 1);
    assert_eq!(count_like(pool, "contains", "Alice Sm").await, 1);
    assert_eq!(count_like(pool, "contains", "red").await, 1);
    assert_eq!(count_like(pool, "icontains", "nobody").await, 0);
    // Outside the subset: PG and MySQL 8 print `": "`, SQLite (and MariaDB,
    // which keeps the text as sent) `":"`.
    let spaced = count_like(pool, "contains", "\"name\": \"Alice").await;
    match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => {
            assert_eq!(spaced, 1, "documented spacing difference")
        }
        rustango::sql::DialectKind::Sqlite => {
            assert_eq!(spaced, 0, "documented spacing difference")
        }
        rustango::sql::DialectKind::Mysql => {}
        _ => unreachable!("unhandled variant"),
    }
}

/// Rows whose `data` contains `v`.
async fn count_contains(pool: &Pool, v: serde_json::Value) -> Result<i64, String> {
    use rustango::sql::CounterPool as _;
    rustango::query::QuerySet::<Demo>::default()
        .filter_op("data", Op::JsonContains, SqlValue::Json(v))
        .count(pool)
        .await
        .map_err(|e| e.to_string())
}

/// `json_contains` agrees on PG and MySQL when the candidate has the
/// target's shape at each key; SQLite has no containment operator.
async fn json_containment_agrees_on_matching_shapes(pool: &Pool) {
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"tags": ["a", "b"], "n": 1, "o": {"k": "v"}}),
    }
    .insert(pool)
    .await
    .expect("seed");
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        let err = count_contains(pool, serde_json::json!({"n": 1})).await;
        assert!(err.is_err(), "SQLite refuses containment: {err:?}");
        return;
    }
    for (v, want) in [
        (serde_json::json!({"tags": ["a"]}), 1),
        (serde_json::json!({"tags": ["b", "a"]}), 1),
        (serde_json::json!({"o": {"k": "v"}}), 1),
        (serde_json::json!({"n": 1}), 1),
        (serde_json::json!({"n": 2}), 0),
        (serde_json::json!({"tags": ["c"]}), 0),
    ] {
        assert_eq!(count_contains(pool, v.clone()).await, Ok(want), "{v}");
    }
    // Outside the subset: MySQL matches a scalar inside an array, PG does not.
    let loose = count_contains(pool, serde_json::json!({"tags": "a"})).await;
    let want = i64::from(pool.dialect().kind() == rustango::sql::DialectKind::Mysql);
    assert_eq!(loose, Ok(want), "documented MySQL difference");
}

/// The string lookup `data__contains` agrees with the typed one: a text
/// value is a LIKE over the JSON text, a JSON value is containment.
async fn string_contains_lookup_on_a_json_column(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    Demo {
        id: Auto::Unset,
        data: serde_json::json!({"name": "Alice Smith", "tags": ["red"]}),
    }
    .insert(pool)
    .await
    .expect("seed");
    let count = |key: &'static str, v: SqlValue| async move {
        rustango::query::QuerySet::<Demo>::default()
            .filter(key, v)
            .count(pool)
            .await
            .map_err(|e| e.to_string())
    };
    assert_eq!(
        count("data__contains", SqlValue::String("Alice Sm".into())).await,
        Ok(count_like(pool, "contains", "Alice Sm").await)
    );
    assert_eq!(
        count("data__icontains", SqlValue::String("alice".into())).await,
        Ok(1)
    );
    let json = SqlValue::Json(serde_json::json!({"tags": ["red"]}));
    let contained = count("data__contains", json).await;
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        assert!(
            contained.is_err(),
            "SQLite refuses containment: {contained:?}"
        );
    } else {
        assert_eq!(contained, Ok(1));
    }
}

tri_dialect_test! {
    setup: seeded,
    scenarios: [
        json_round_trips_on_every_mysql_flavour,
        a_digit_led_key_matches,
        json_object_numbers_compare_by_value,
        json_path_equals_null_and_reordered_object,
        json_as_text_compares_with_a_number,
        json_path_equals_a_json_scalar,
        a_single_key_path_executes,
        a_nested_key_path_executes,
        an_array_indexed_path_executes,
        json_equality_matches,
        json_column_equality_compares_values,
        json_as_text_is_text,
        json_text_search_agrees_inside_a_value,
        json_containment_agrees_on_matching_shapes,
        string_contains_lookup_on_a_json_column,
    ],
}
