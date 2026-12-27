//! JSON path lookups on every backend — one body, three dialects.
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
use rustango::core::{Expr, JsonAs, JsonPathStep, Op, SqlValue, WhereExpr, F};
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
    assert_expr_executes(pool, json_path(F("data"), &["city"], JsonAs::Text)).await;
}

async fn a_nested_key_path_executes(pool: &Pool) {
    assert_expr_executes(
        pool,
        json_path(F("data"), &["address", "city"], JsonAs::Text),
    )
    .await;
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
            JsonAs::Text,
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
            lhs: json_path(F("data"), &[key], JsonAs::Text),
            op: Op::Eq,
            rhs: Expr::Literal(SqlValue::String(s.into())),
        })
        .count(pool)
        .await
        .expect("count")
}

/// MySQL compared a JSON column to the JSON bound as text.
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

/// SQLite's as_text path returned the number 1 and the bool 1.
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
            lhs: json_path(
                F("data"),
                &[key],
                if as_text { JsonAs::Text } else { JsonAs::Json },
            ),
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

/// `(stored, value, want, want on MySQL)`: `want` is PG's `@>`, and SQLite's.
/// MySQL also looks inside nested arrays, which the last column shows.
const CONTAINS: &[(&str, &str, bool, bool)] = &[
    // Objects, nested ones and key order.
    (r#"{"a": 1, "b": 2}"#, r#"{"b": 2}"#, true, true),
    (r#"{"a": 1, "b": 2}"#, r#"{"b": 2, "a": 1}"#, true, true),
    (r#"{"a": 1}"#, r#"{"a": 1, "b": 2}"#, false, false),
    (r#"{"a": 1}"#, r#"{"a": 2}"#, false, false),
    (
        r#"{"o": {"k": "v", "x": 1}}"#,
        r#"{"o": {"k": "v"}}"#,
        true,
        true,
    ),
    (r#"{"o": {"k": "v"}}"#, r#"{"k": "v"}"#, false, false),
    (
        r#"{"o": {"p": {"q": [1, 2]}}}"#,
        r#"{"o": {"p": {"q": [2]}}}"#,
        true,
        true,
    ),
    (
        r#"{"a\"b'c\n é": {"k": 1}}"#,
        r#"{"a\"b'c\n é": {"k": 1}}"#,
        true,
        true,
    ),
    (r#"{"0": {"k": 1}}"#, r#"[{"k": 1}]"#, false, false),
    // Arrays: order and repeats do not count.
    (
        r#"{"tags": ["a", "b"]}"#,
        r#"{"tags": ["b", "a"]}"#,
        true,
        true,
    ),
    (
        r#"{"tags": ["a", "b"]}"#,
        r#"{"tags": ["a", "a"]}"#,
        true,
        true,
    ),
    (
        r#"{"tags": ["a", "b"]}"#,
        r#"{"tags": ["a", "c"]}"#,
        false,
        false,
    ),
    ("[1, 2]", "[2, 2, 1]", true, true),
    ("[1, 1]", "[1]", true, true),
    ("[[1, 2], [3]]", "[[2]]", true, true),
    ("[[1, 2], [3]]", "[[1, 3]]", false, false),
    (r#"[{"a": 1, "b": 2}]"#, r#"[{"b": 2}]"#, true, true),
    (
        r#"[{"a": 1}, {"b": 2}]"#,
        r#"[{"a": 1, "b": 2}]"#,
        false,
        false,
    ),
    // Plain values, alone and in an array.
    (r#""x""#, r#""x""#, true, true),
    (r#""x""#, r#""X""#, false, false),
    ("5", "5", true, true),
    ("[5, 6]", "6", true, true),
    ("5", "[5]", false, false),
    (r#"{"a": 5}"#, "5", false, false),
    // 1 is 1.0, but not "1" and not true.
    ("1", "1.0", true, true),
    (r#"{"n": 1.0}"#, r#"{"n": 1}"#, true, true),
    ("[1.5]", "[1.50]", true, true),
    (r#"{"n": 1}"#, r#"{"n": "1"}"#, false, false),
    (r#"{"n": 1}"#, r#"{"n": true}"#, false, false),
    (r#"{"n": true}"#, r#"{"n": 1}"#, false, false),
    (
        r#"{"n": 9007199254740993}"#,
        r#"{"n": 9007199254740992}"#,
        false,
        false,
    ),
    // JSON null is a value; a missing key is not.
    ("null", "null", true, true),
    ("[null, 1]", "null", true, true),
    (r#"{"n": null}"#, r#"{"n": null}"#, true, true),
    (r#"{"m": 1}"#, r#"{"n": null}"#, false, false),
    (r#"{"n": 0}"#, r#"{"n": null}"#, false, false),
    (r#"{"n": 0}"#, r#"{"n": false}"#, false, false),
    // Empty objects and arrays ask for the type only.
    (r#"{"a": 1}"#, "{}", true, true),
    ("[1]", "[]", true, true),
    ("{}", "{}", true, true),
    ("[]", "[]", true, true),
    ("[]", "{}", false, false),
    ("{}", "[]", false, false),
    ("5", "[]", false, false),
    (r#"{"a": []}"#, r#"{"a": []}"#, true, true),
    (r#"{"a": {}}"#, r#"{"a": []}"#, false, false),
    (r#"{"a": 1}"#, r#"{"a": {}}"#, false, false),
    // MySQL looks for a value in an array where PG and SQLite want an array.
    (r#"{"tags": ["a"]}"#, r#"{"tags": "a"}"#, false, true),
    ("[[1, 2]]", "1", false, true),
    ("[[1, 2]]", "[1]", false, true),
    (r#"[{"a": 1}]"#, r#"{"a": 1}"#, false, true),
];

/// MariaDB says yes here: it mixes the arrays inside an array, and reads long
/// whole numbers as doubles.
const MARIADB_FINDS: [&str; 2] = ["[[1, 3]]", r#"{"n": 9007199254740992}"#];

/// One table of cases for every backend; `exclude` finds the other rows.
async fn json_contains_agrees_on_every_backend(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).expect(text);
    let mysql = pool.dialect().kind() == rustango::sql::DialectKind::Mysql;
    let mariadb = mysql && {
        let sql = "SELECT CAST(VERSION() AS CHAR)";
        let v: Vec<(String,)> = rustango::sql::raw_query_pool(sql, vec![], pool)
            .await
            .expect("version");
        v[0].0.contains("MariaDB")
    };
    let mut wrong = Vec::new();
    for (stored, value, want, want_mysql) in CONTAINS {
        let all = rustango::query::QuerySet::<Demo>::default();
        all.clone().delete_on(pool).await.expect("clear");
        Demo {
            id: Auto::Unset,
            data: parse(stored),
        }
        .insert(pool)
        .await
        .expect("seed");
        let want = if mysql { *want_mysql } else { *want };
        let want = Ok(i64::from(want || mariadb && MARIADB_FINDS.contains(value)));
        let got = count_contains(pool, parse(value)).await;
        let not = all
            .exclude("data__contains", SqlValue::Json(parse(value)))
            .count(pool)
            .await
            .map(|n| 1 - n)
            .map_err(|e| e.to_string());
        if got != want || not != want {
            wrong.push(format!(
                "{stored} @> {value}: {got:?}, exclude {not:?}, want {want:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Containment below a key: a string stays a string, `true` is not 1, and
/// binds before and after it keep their order.
async fn json_contains_below_a_key(pool: &Pool) {
    seed_key_paths(pool).await;
    let hits =
        |v: serde_json::Value| labels(pool, "data__a__b__contains", SqlValue::Json(v), false);
    assert_eq!(hits(serde_json::json!("Hello")).await, ["hello"]);
    assert_eq!(hits(serde_json::json!(true)).await, ["true"]);
    assert_eq!(hits(serde_json::json!(5)).await, ["array", "dec5", "int5"]);
    assert_eq!(hits(serde_json::json!([6, 5])).await, ["array"]);

    use rustango::sql::FetcherPool as _;
    let v = serde_json::json!({"a": {"b": [5]}, "t": "array"});
    let rows: Vec<Demo> = rustango::query::QuerySet::<Demo>::default()
        .filter("data__t__ne", "int5")
        .filter("data__contains", SqlValue::Json(v))
        .filter("data__t", "array")
        .fetch(pool)
        .await
        .expect("fetch");
    assert_eq!(rows.len(), 1);
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "json_path_tri_maybe", app = "json_path_tri")]
pub struct Maybe {
    #[rustango(primary_key)]
    pub id: i64,
    /// Also the name of a column inside the SQLite containment SQL.
    pub value: Option<serde_json::Value>,
}

/// Long lists, many keys, long text and deep nesting; `json_contained_by`
/// stays refused on SQLite.
async fn json_contains_of_a_large_value(pool: &Pool) {
    use serde_json::{json, Value};
    let long = "é'\"\\".repeat(20_000);
    let deep = |leaf: i64| (0..20).fold(json!([leaf]), |v, _| json!({ "d": v }));
    let rows: Vec<Value> = (0..40).map(|i| json!({"i": i, "in": [i]})).collect();
    let data = json!({
        "ids": (0..5_000).collect::<Vec<_>>(),
        "keys": (0..500).map(|i| (format!("k{i}"), json!(i))).collect::<serde_json::Map<_, _>>(),
        "long": long,
        "deep": deep(1),
        "rows": rows.clone(),
    });
    let row = Demo {
        id: Auto::Unset,
        data: data.clone(),
    };
    row.clone().insert(pool).await.expect("seed");
    assert_eq!(count_contains(pool, data).await, Ok(1), "itself");
    for (value, want) in [
        (json!({"ids": (0..5_000).rev().collect::<Vec<_>>()}), 1),
        (json!({"ids": (1..5_001).collect::<Vec<_>>()}), 0),
        (json!({"keys": {"k0": 0, "k499": 499}}), 1),
        (json!({"keys": {"k0": 0, "k499": 0}}), 0),
        (json!({ "long": long }), 1),
        (json!({ "long": format!("{long}x") }), 0),
        (json!({ "deep": deep(1) }), 1),
        (json!({ "deep": deep(2) }), 0),
        (json!({ "rows": rows }), 1),
    ] {
        assert_eq!(count_contains(pool, value).await, Ok(want));
    }
    // Past SQLite's expression depth the query fails, never answers wrong.
    let wide = json!({ "rows": vec![json!({ "i": 0 }); 1_000] });
    let got = count_contains(pool, wide).await;
    let sqlite = pool.dialect().kind() == rustango::sql::DialectKind::Sqlite;
    match got {
        Err(e) if sqlite => assert!(e.contains("too large"), "{e}"),
        got => assert_eq!((got, sqlite), (Ok(1), false)),
    }
    let by = rustango::query::QuerySet::<Demo>::default()
        .filter_op("data", Op::JsonContainedBy, SqlValue::Json(json!({})))
        .to_sql(pool);
    assert_eq!(by.is_err(), sqlite, "{by:?}");
}

/// A NULL column is neither in `filter` nor in `exclude`, as `@>` gives NULL.
async fn json_contains_of_a_null_column_is_null(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    rustango::testkit::matrix::fresh_table::<Maybe>(pool).await;
    for (id, value) in [(1, None), (2, Some(serde_json::json!({"a": 1})))] {
        Maybe { id, value }.insert(pool).await.expect("seed");
    }
    let one = || SqlValue::Json(serde_json::json!({"a": 1}));
    let two = || SqlValue::Json(serde_json::json!({"a": 2}));
    let has = Maybe::objects().filter("value__contains", one());
    assert_eq!(has.count(pool).await.expect("has"), 1);
    let not = Maybe::objects().exclude("value__contains", two());
    assert_eq!(not.count(pool).await.expect("not"), 1);
    let gone = Maybe::objects().filter("value__contains", one());
    assert_eq!(gone.delete_on(pool).await.expect("delete"), 1);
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
    assert_eq!(count("data__contains", json).await, Ok(1));
}

/// Rows for the key-path matrix, each labelled by `t`.
async fn seed_key_paths(pool: &Pool) {
    for data in [
        serde_json::json!({"t": "int5", "a": {"b": 5}}),
        serde_json::json!({"t": "dec5", "a": {"b": 5.0}}),
        serde_json::json!({"t": "str5", "a": {"b": "5"}}),
        serde_json::json!({"t": "null", "a": {"b": null}}),
        serde_json::json!({"t": "missing", "a": {}}),
        serde_json::json!({"t": "array", "a": {"b": [5, 6]}}),
        serde_json::json!({"t": "true", "a": {"b": true}}),
        serde_json::json!({"t": "hello", "a": {"b": "Hello"}}),
        serde_json::json!({"t": "big", "a": {"b": 9_007_199_254_740_993_i64}}),
        serde_json::json!({"t": "digit", "0": {"b": 1}}),
        serde_json::json!({"t": "gt", "gt": {"b": 1}}),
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

/// The `t` labels of rows matching `key = v`, sorted; `exclude` negates.
async fn labels(pool: &Pool, key: &str, v: SqlValue, exclude: bool) -> Vec<String> {
    use rustango::sql::FetcherPool as _;
    let qs = rustango::query::QuerySet::<Demo>::default();
    let qs = if exclude {
        qs.exclude(key, v)
    } else {
        qs.filter(key, v)
    };
    let rows: Vec<Demo> = qs
        .fetch(pool)
        .await
        .unwrap_or_else(|e| panic!("{key}: {e}"));
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(|r| r.data.get("t").and_then(|t| t.as_str()).map(str::to_owned))
        .collect();
    out.sort();
    out
}

/// `data__a__b[__op]`: typed by the value, missing / null / other types
/// never match a comparison, and `exclude` is the exact complement.
async fn key_path_lookups_match_the_null_table(pool: &Pool) {
    seed_key_paths(pool).await;
    let l = |k: &'static str, v: SqlValue| labels(pool, k, v, false);
    let v = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        l("data__a__b", SqlValue::I64(5)).await,
        v(&["dec5", "int5"])
    );
    assert_eq!(
        l("data__a__b__exact", SqlValue::F64(5.0)).await,
        v(&["dec5", "int5"])
    );
    assert_eq!(l("data__a__b__ne", SqlValue::I64(5)).await, v(&["big"]));
    assert_eq!(
        l("data__a__b__gt", SqlValue::I64(4)).await,
        v(&["big", "dec5", "int5"])
    );
    assert_eq!(
        l("data__a__b__lt", SqlValue::F64(5.5)).await,
        v(&["dec5", "int5"])
    );
    assert_eq!(
        l("data__a__b", SqlValue::I64(9_007_199_254_740_993)).await,
        v(&["big"]),
        "integers above 2^53 compare exactly"
    );
    assert_eq!(
        l("data__a__b", SqlValue::I64(9_007_199_254_740_992)).await,
        Vec::<String>::new()
    );
    let dec = SqlValue::Decimal("4.99".parse().unwrap());
    assert_eq!(l("data__a__b__gte", dec).await, v(&["big", "dec5", "int5"]));
    assert_eq!(
        l(
            "data__a__b__in",
            SqlValue::List(vec![SqlValue::I64(5), SqlValue::I64(7)])
        )
        .await,
        v(&["dec5", "int5"])
    );
    assert_eq!(
        l("data__a__b", SqlValue::String("5".into())).await,
        v(&["str5"])
    );
    assert_eq!(
        l("data__a__b", SqlValue::String("hello".into())).await,
        Vec::<String>::new(),
        "exact is case-sensitive"
    );
    assert_eq!(
        l("data__a__b__iexact", SqlValue::String("hello".into())).await,
        v(&["hello"])
    );
    assert_eq!(
        l("data__a__b__contains", SqlValue::String("ELL".into())).await,
        Vec::<String>::new()
    );
    assert_eq!(
        l("data__a__b__icontains", SqlValue::String("ELL".into())).await,
        v(&["hello"])
    );
    assert_eq!(
        l("data__a__b__startswith", SqlValue::String("He".into())).await,
        v(&["hello"])
    );
    assert_eq!(
        l("data__a__b__ne", SqlValue::String("5".into())).await,
        v(&["hello"])
    );
    assert_eq!(l("data__a__b", SqlValue::Bool(true)).await, v(&["true"]));
    assert_eq!(
        l("data__a__b__ne", SqlValue::Bool(false)).await,
        v(&["true"])
    );
    assert_eq!(
        l("data__a__b__isnull", SqlValue::Bool(true)).await,
        v(&["digit", "gt", "missing", "null"])
    );
    assert_eq!(
        l("data__a__b__isnull", SqlValue::Bool(false)).await,
        v(&["array", "big", "dec5", "hello", "int5", "str5", "true"])
    );
    assert_eq!(
        l("data__a__b", SqlValue::Null).await,
        v(&["digit", "gt", "missing", "null"])
    );
    // Digit segments are keys.
    assert_eq!(l("data__0__b", SqlValue::I64(1)).await, v(&["digit"]));
    // exclude() is the complement: rows without the key are kept.
    let all = labels(pool, "data__t__isnull", SqlValue::Bool(false), false).await;
    let five = l("data__a__b", SqlValue::I64(5)).await;
    let not_five = labels(pool, "data__a__b", SqlValue::I64(5), true).await;
    assert_eq!(not_five.len() + five.len(), all.len(), "{not_five:?}");
    let not_hello = labels(
        pool,
        "data__a__b__icontains",
        SqlValue::String("ell".into()),
        true,
    )
    .await;
    assert_eq!(not_hello.len() + 1, all.len(), "{not_hello:?}");
    // Bool and string lists (MySQL chains `=` for JSON `IN`).
    let bools = |xs: &[bool]| SqlValue::List(xs.iter().map(|b| SqlValue::Bool(*b)).collect());
    assert_eq!(
        l("data__a__b__in", bools(&[true, false])).await,
        v(&["true"])
    );
    assert_eq!(l("data__a__b__not_in", bools(&[false])).await, v(&["true"]));
    let strs =
        |xs: &[&str]| SqlValue::List(xs.iter().map(|s| SqlValue::String((*s).into())).collect());
    assert_eq!(
        l("data__a__b__in", strs(&["5", "Hello", "nope"])).await,
        v(&["hello", "str5"])
    );
    assert_eq!(l("data__a__b__not_in", strs(&["5"])).await, v(&["hello"]));
    // An empty list: `in` matches nothing, `not_in` every row.
    let empty = || SqlValue::List(vec![]);
    assert_eq!(l("data__a__b__in", empty()).await, Vec::<String>::new());
    assert_eq!(l("data__a__b__not_in", empty()).await, all);
    assert!(labels(pool, "data__a__b__not_in", empty(), true)
        .await
        .is_empty());
}

/// JSON-valued `exact`, `ne` and `contains` never give NULL: `exclude` is
/// the exact complement of `filter`, rows with a missing key included.
async fn json_valued_lookups_have_an_exact_complement(pool: &Pool) {
    seed_key_paths(pool).await;
    let all = labels(pool, "data__t__isnull", SqlValue::Bool(false), false)
        .await
        .len();
    for (key, val) in [
        ("data__a__exact", serde_json::json!({"b": 5})),
        ("data__a__ne", serde_json::json!({"b": 5})),
        ("data__a__b__exact", serde_json::json!([5, 6])),
    ] {
        let hit = labels(pool, key, SqlValue::Json(val.clone()), false).await;
        let miss = labels(pool, key, SqlValue::Json(val), true).await;
        assert_eq!(hit.len() + miss.len(), all, "{key}: {hit:?} + {miss:?}");
    }
    // "digit" and "gt" have no `a` key: `exclude` keeps them.
    let val = || SqlValue::Json(serde_json::json!({"b": 5}));
    let hit = labels(pool, "data__a__contains", val(), false).await;
    let miss = labels(pool, "data__a__contains", val(), true).await;
    assert_eq!(hit.len() + miss.len(), all, "{hit:?} + {miss:?}");
    assert!(miss.contains(&"digit".to_owned()), "{miss:?}");
}

/// A key named like a lookup needs `funcs::json_path`; then it matches.
async fn a_suffix_named_key_needs_json_path(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    seed_key_paths(pool).await;
    let err = rustango::query::QuerySet::<Demo>::default()
        .filter("data__gt__b", SqlValue::I64(1))
        .count(pool)
        .await
        .expect_err("a lookup-named key is refused");
    assert!(
        matches!(
            err,
            rustango::sql::ExecError::Query(rustango::core::QueryError::UnknownLookup { .. })
        ),
        "{err:?}"
    );
    let n = rustango::query::QuerySet::<Demo>::default()
        .where_raw(WhereExpr::ExprCompare {
            lhs: json_path(F("data"), &["gt", "b"], JsonAs::Number),
            op: Op::Eq,
            rhs: Expr::Literal(SqlValue::I64(1)),
        })
        .count(pool)
        .await
        .expect("count");
    assert_eq!(n, 1);
}

/// Update and delete take key paths too (no JOIN needed).
async fn key_path_lookups_work_on_update_and_delete(pool: &Pool) {
    use rustango::sql::CounterPool as _;
    seed_key_paths(pool).await;
    let q = rustango::query::QuerySet::<Demo>::default()
        .filter("data__a__b__gte", SqlValue::I64(5))
        .compile_delete()
        .expect("compile");
    let gone = rustango::sql::delete_pool(&q, pool).await.expect("delete");
    assert_eq!(gone, 3);
    let left = rustango::query::QuerySet::<Demo>::default()
        .count(pool)
        .await
        .expect("count");
    assert_eq!(left, 9);
}

/// SQLite: invalid JSON text reads as a missing key instead of raising.
async fn invalid_json_reads_as_missing_on_sqlite(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Sqlite {
        return;
    }
    seed_key_paths(pool).await;
    rustango::sql::raw_execute_pool(
        "INSERT INTO json_path_tri_demo (data) VALUES ('not json')",
        vec![],
        pool,
    )
    .await
    .expect("seed invalid");
    use rustango::sql::CounterPool as _;
    let count = |k: &'static str, v: SqlValue| async move {
        rustango::query::QuerySet::<Demo>::default()
            .filter(k, v)
            .count(pool)
            .await
    };
    assert_eq!(
        count("data__a__b__gt", SqlValue::I64(4)).await.expect("gt"),
        3
    );
    assert_eq!(
        count("data__a__b__isnull", SqlValue::Bool(true))
            .await
            .expect("isnull"),
        6
    );
    let any = || SqlValue::Json(serde_json::json!({}));
    let objects = count("data__contains", any()).await.expect("contains");
    let others = rustango::query::QuerySet::<Demo>::default()
        .exclude("data__contains", any())
        .count(pool)
        .await
        .expect("exclude");
    assert_eq!((objects, others), (12, 1), "invalid JSON contains nothing");
    // Nested in OR / NOT the guard still holds: no raise, invalid reads as missing.
    let typed = |op, v| WhereExpr::ExprCompare {
        lhs: json_path(F("data"), &["a", "b"], JsonAs::Number),
        op,
        rhs: Expr::Literal(v),
    };
    let or = rustango::query::QuerySet::<Demo>::default()
        .where_raw(WhereExpr::Or(vec![
            typed(Op::Gt, SqlValue::I64(4)),
            typed(Op::Lt, SqlValue::I64(0)),
        ]))
        .count(pool)
        .await
        .expect("or");
    assert_eq!(or, 3);
    let not = rustango::query::QuerySet::<Demo>::default()
        .where_raw(WhereExpr::Not(Box::new(typed(Op::Gt, SqlValue::I64(4)))))
        .count(pool)
        .await
        .expect("not");
    let total = rustango::query::QuerySet::<Demo>::default()
        .count(pool)
        .await
        .expect("total");
    assert_eq!(not, total - 3, "every row but the three numbers above 4");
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
        json_contains_agrees_on_every_backend,
        json_contains_below_a_key,
        json_contains_of_a_large_value,
        json_contains_of_a_null_column_is_null,
        string_contains_lookup_on_a_json_column,
        key_path_lookups_match_the_null_table,
        json_valued_lookups_have_an_exact_complement,
        a_suffix_named_key_needs_json_path,
        key_path_lookups_work_on_update_and_delete,
        invalid_json_reads_as_missing_on_sqlite,
    ],
}
