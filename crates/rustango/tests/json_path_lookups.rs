//! JSON path lookups — closes #296 / T2.3.
//!
//! Per-dialect emission snapshots for `Expr::JsonPath` /
//! `funcs::json_path` / `funcs::json_path_indexed`. Same IR produces
//! per-dialect-correct SQL on PG / MySQL / SQLite:
//!
//!   PG     — `<source> -> 'k1' -> 'k2' ->> 'k3'`
//!   MySQL  — `JSON_UNQUOTE(JSON_EXTRACT(<source>, '$.k1.k2.k3'))`
//!   SQLite — `json_extract(<source>, '$.k1.k2.k3')`

use rustango::core::funcs::{json_path, json_path_indexed};
use rustango::core::{Expr, JsonAs, JsonPathStep, F};
use rustango::sql::{Dialect, MySql, Postgres, SqlError, Sqlite};

fn pg(e: &Expr) -> Result<String, SqlError> {
    write_for_test(&Postgres, e)
}

fn my(e: &Expr) -> Result<String, SqlError> {
    write_for_test(&MySql, e)
}

fn sqlite(e: &Expr) -> Result<String, SqlError> {
    write_for_test(&Sqlite, e)
}

fn write_for_test(dialect: &dyn Dialect, e: &Expr) -> Result<String, SqlError> {
    use rustango::core::{Op, SqlValue, WhereExpr};
    let qs = rustango::query::QuerySet::<NoModel>::default().where_raw(WhereExpr::ExprCompare {
        lhs: e.clone(),
        op: Op::Eq,
        rhs: Expr::Literal(SqlValue::Bool(true)),
    });
    let select = qs.compile().unwrap();
    Ok(dialect.compile_select(&select)?.sql)
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "json_path_demo")]
#[allow(dead_code)]
pub struct NoModel {
    #[rustango(primary_key)]
    id: i64,
    data: serde_json::Value,
}

// ---------- Single-key path ----------

#[test]
fn single_key_as_text_emits_double_arrow_on_pg() {
    let e = json_path(F("data"), &["city"], JsonAs::Text);
    let pg = pg(&e).unwrap();
    assert!(pg.contains(r#""data" ->> 'city'"#), "PG `->>` form: {pg}");
}

#[test]
fn single_key_json_typed_emits_single_arrow_on_pg() {
    let e = json_path(F("data"), &["address"], JsonAs::Json);
    let pg = pg(&e).unwrap();
    assert!(
        pg.contains(r#""data" -> 'address'"#),
        "PG `->` JSON-typed form: {pg}"
    );
    assert!(!pg.contains("->>"), "must not use `->>` form: {pg}");
}

#[test]
fn single_key_emits_json_extract_on_sqlite_and_mysql() {
    let e = json_path(F("data"), &["city"], JsonAs::Text);
    let my = my(&e).unwrap();
    let lite = sqlite(&e).unwrap();
    assert!(
        my.contains(
            r#"JSON_UNQUOTE(NULLIF(JSON_EXTRACT(`data`, '$."city"'), /*!80000 CAST(*/'null'/*!80000 AS JSON)*/))"#
        ),
        "MySQL JSON_UNQUOTE form: {my}"
    );
    assert!(
        lite.contains(r#"json_extract("data", '$.city')"#),
        "SQLite json_extract: {lite}"
    );
}

// ---------- Multi-key chain ----------

#[test]
fn multi_key_chain_emits_arrow_chain_on_pg() {
    let e = json_path(F("data"), &["address", "city"], JsonAs::Text);
    let pg = pg(&e).unwrap();
    // Last hop uses `->>`, prior hops use `->`.
    assert!(
        pg.contains(r#""data" -> 'address' ->> 'city'"#),
        "PG chain: {pg}"
    );
}

#[test]
fn multi_key_chain_emits_dotted_path_on_mysql_and_sqlite() {
    let e = json_path(F("data"), &["address", "city"], JsonAs::Text);
    let my = my(&e).unwrap();
    let lite = sqlite(&e).unwrap();
    assert!(
        my.contains(
            r#"JSON_UNQUOTE(NULLIF(JSON_EXTRACT(`data`, '$."address"."city"'), /*!80000 CAST(*/'null'/*!80000 AS JSON)*/))"#
        ),
        "MySQL: {my}"
    );
    assert!(
        lite.contains(r#"json_extract("data", '$.address.city')"#),
        "SQLite: {lite}"
    );
}

// ---------- Array index step ----------

#[test]
fn array_index_step_emits_per_dialect_form() {
    let e = json_path_indexed(
        F("data"),
        [
            JsonPathStep::Key("items".into()),
            JsonPathStep::Index(0),
            JsonPathStep::Key("name".into()),
        ],
        JsonAs::Text,
    );
    let pg = pg(&e).unwrap();
    let my = my(&e).unwrap();
    let lite = sqlite(&e).unwrap();
    // PG: keys and indices inline, so an expression index matches.
    assert!(
        pg.contains(r#""data" -> 'items' -> 0 ->> 'name'"#),
        "PG indexed: {pg}"
    );
    // MySQL quotes keys: `$."items"[0]."name"`; SQLite does not.
    assert!(
        my.contains(r#"'$."items"[0]."name"'"#),
        "MySQL indexed: {my}"
    );
    assert!(
        lite.contains(r#"'$.items[0].name'"#),
        "SQLite indexed: {lite}"
    );
}

/// SQLite takes a bare digit-led key; only MySQL needs it quoted.
#[test]
fn digit_led_key_is_quoted_on_mysql_only() {
    let e = json_path(F("data"), &["2fa"], JsonAs::Json);
    assert!(my(&e).unwrap().contains(r#"'$."2fa"'"#));
    let lite = sqlite(&e).unwrap();
    assert!(
        lite.contains("'$.2fa'") && !lite.contains(r#"$."2fa""#),
        "{lite}"
    );
}

/// SQLite before 3.45 rewrites `json_tree` fullkeys (`$."k"` to `$.k`,
/// `$.2fa` to `$."2fa"`), so the relative key is cut at the root row's
/// fullkey, not at the path text's length.
#[test]
fn sqlite_object_equality_cuts_keys_at_the_root_fullkey() {
    use rustango::core::{Op, SqlValue, WhereExpr};
    let qs = rustango::query::QuerySet::<NoModel>::default().where_raw(WhereExpr::ExprCompare {
        lhs: json_path(F("data"), &["2fa"], JsonAs::Json),
        op: Op::Eq,
        rhs: Expr::Literal(SqlValue::Json(serde_json::json!({"a": 1}))),
    });
    let lite = Sqlite.compile_select(&qs.compile().unwrap()).unwrap().sql;
    assert!(!lite.contains("substr(fullkey, 7)"), "{lite}");
    assert!(lite.contains("min(length(fullkey)) OVER ()"), "{lite}");
}

#[test]
fn negative_index_pg_and_sqlite() {
    let e = json_path_indexed(F("data"), [JsonPathStep::Index(-1)], JsonAs::Json);
    // PG accepts negative indices natively.
    let pg = pg(&e).unwrap();
    assert!(pg.contains(r#""data" -> -1"#), "PG negative index: {pg}");
    // SQLite uses the `$[#-1]` from-the-end anchor (#1027).
    let sq = sqlite(&e).unwrap();
    assert!(sq.contains("[#-1]"), "SQLite from-end anchor: {sq}");
    // MySQL's `$[N]` grammar has no negative form — still rejected.
    assert!(matches!(
        my(&e).unwrap_err(),
        SqlError::OpNotSupportedInDialect { .. }
    ));
}

// ---------- Safety guards ----------

#[test]
fn unsafe_key_chars_rejected_on_every_dialect() {
    // Every backend inlines keys, so only `[A-Za-z0-9_]` is accepted.
    let e = json_path(F("data"), &["bad'; DROP TABLE x;--"], JsonAs::Text);
    for err in [
        pg(&e).unwrap_err(),
        my(&e).unwrap_err(),
        sqlite(&e).unwrap_err(),
    ] {
        assert!(matches!(err, SqlError::OpNotSupportedInDialect { .. }));
    }
}

#[test]
fn empty_path_is_rejected() {
    let e = json_path(F("data"), &[], JsonAs::Json);
    for err in [
        pg(&e).unwrap_err(),
        my(&e).unwrap_err(),
        sqlite(&e).unwrap_err(),
    ] {
        assert!(matches!(err, SqlError::OpNotSupportedInDialect { .. }));
    }
}

// ---------- as_text casts to text on SQLite ----------

/// #1898: json_extract returns numbers and 1/0 bools, so as_text casts.
#[test]
fn as_text_casts_to_text_on_sqlite() {
    let lite_text = sqlite(&json_path(F("data"), &["city"], JsonAs::Text)).unwrap();
    let lite_json = sqlite(&json_path(F("data"), &["city"], JsonAs::Json)).unwrap();
    assert!(lite_text.contains("AS TEXT"), "{lite_text}");
    assert!(!lite_json.contains("AS TEXT"), "{lite_json}");
}

// ---------- Typed paths (String / Number / Bool) ----------

fn typed(
    dialect: &dyn Dialect,
    as_: JsonAs,
    op: rustango::core::Op,
    v: rustango::core::SqlValue,
) -> Result<(String, usize), SqlError> {
    use rustango::core::WhereExpr;
    let qs = rustango::query::QuerySet::<NoModel>::default().where_raw(WhereExpr::ExprCompare {
        lhs: json_path(F("data"), &["a", "b"], as_),
        op,
        rhs: Expr::Literal(v),
    });
    let c = dialect.compile_select(&qs.compile().unwrap())?;
    let n = c.params().len();
    Ok((c.sql, n))
}

/// Keys are inlined: the path is written twice, the value bound once.
#[test]
fn typed_path_binds_only_the_value() {
    use rustango::core::{Op, SqlValue};
    for d in [&Postgres as &dyn Dialect, &MySql, &Sqlite] {
        let (sql, n) = typed(d, JsonAs::Number, Op::Gt, SqlValue::I64(5)).unwrap();
        assert_eq!(n, 1, "{sql}");
        assert_eq!(
            sql.matches('?').count() + sql.matches("$1").count(),
            1,
            "{sql}"
        );
    }
}

#[test]
fn typed_path_per_dialect_shape() {
    use rustango::core::{Op, SqlValue};
    let (pg_gt, _) = typed(&Postgres, JsonAs::Number, Op::Gt, SqlValue::I64(5)).unwrap();
    assert!(pg_gt.contains(r#"COALESCE(jsonb_typeof("data" -> 'a' -> 'b'), 'null') IN ('number') AND "data" -> 'a' -> 'b' > to_jsonb(CAST($1 AS numeric))"#), "{pg_gt}");
    let (pg_eq, _) = typed(&Postgres, JsonAs::Number, Op::Eq, SqlValue::I64(5)).unwrap();
    assert!(pg_eq.contains(r#""data" @> jsonb_build_object('a', jsonb_build_object('b', to_jsonb(CAST($1 AS numeric))))"#), "{pg_eq}");
    let (my_gt, _) = typed(&MySql, JsonAs::Number, Op::Gt, SqlValue::I64(5)).unwrap();
    assert!(
        my_gt.contains("/*!80000 JSON_EXTRACT( */ /*M! CAST(JSON_VALUE( */"),
        "{my_gt}"
    );
    assert!(
        my_gt.contains("/*M! AS DECIMAL(65,30)) */ > CAST(? AS DECIMAL(65,30))"),
        "{my_gt}"
    );
    let (my_s, _) = typed(&MySql, JsonAs::String, Op::Eq, SqlValue::String("x".into())).unwrap();
    assert!(my_s.contains("= ? COLLATE utf8mb4_bin"), "{my_s}");
    let (lite, _) = typed(&Sqlite, JsonAs::Bool, Op::Eq, SqlValue::Bool(true)).unwrap();
    assert!(lite.contains(r#"CASE WHEN json_valid("data") THEN json_type("data", '$.a.b') END, 'null') IN ('true', 'false')"#), "{lite}");
}

#[test]
fn typed_path_refuses_projection_and_wrong_value() {
    use rustango::core::{Op, SqlValue};
    assert!(matches!(
        typed(
            &Postgres,
            JsonAs::Number,
            Op::Eq,
            SqlValue::String("5".into())
        )
        .unwrap_err(),
        SqlError::TypedJsonPath { .. }
    ));
    assert!(matches!(
        typed(&MySql, JsonAs::Bool, Op::Gt, SqlValue::Bool(true)).unwrap_err(),
        SqlError::TypedJsonPath { .. }
    ));
    let e = json_path(F("data"), &["a"], JsonAs::Number);
    let qs = rustango::query::QuerySet::<NoModel>::default().where_raw(
        rustango::core::WhereExpr::ExprCompare {
            lhs: rustango::core::funcs::json_array_length(e),
            op: Op::Gt,
            rhs: Expr::Literal(SqlValue::I64(0)),
        },
    );
    assert!(matches!(
        Sqlite.compile_select(&qs.compile().unwrap()).unwrap_err(),
        SqlError::TypedJsonPath { .. }
    ));
}

/// `filter("data__a__b__gt", 5)` lowers to a typed path; a suffix-named
/// middle key and an unsupported op are refused.
#[test]
fn key_path_lookup_parses_to_typed_path() {
    use rustango::core::QueryError;
    let lite = |key: &str, v: rustango::core::SqlValue| {
        rustango::query::QuerySet::<NoModel>::default()
            .filter(key, v)
            .compile()
    };
    let q = lite("data__a__b__gt", 5_i64.into()).unwrap();
    let sql = Sqlite.compile_select(&q).unwrap().sql;
    assert!(
        sql.contains("IN ('integer', 'real') AND CASE WHEN json_valid(\"data\") THEN json_extract(\"data\", '$.a.b') END > ?"),
        "{sql}"
    );
    let q = lite("data__0__b", "x".into()).unwrap();
    assert!(Sqlite.compile_select(&q).unwrap().sql.contains("'$.0.b'"));
    assert!(matches!(
        lite("data__gt__b", 1_i64.into()),
        Err(QueryError::UnknownLookup { .. })
    ));
    assert!(matches!(
        lite("data__a__regex", "x".into()),
        Err(QueryError::UnknownLookup { .. })
    ));
    assert!(matches!(
        lite("data__a__gt", true.into()),
        Err(QueryError::InvalidLookupValue { .. })
    ));
}
