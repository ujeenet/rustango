#![cfg(feature = "postgres")]
//! Live PostgreSQL round-trip for `Range<T>` columns.
//! Proves the typed field wrapper writes a
//! native PG range on INSERT (via a range-literal bind) and decodes it
//! back into `Range<T>` on SELECT, and that the `@>` containment
//! operator filters on it.
//!
//! Skips silently when `DATABASE_URL` is unset (runs in CI's
//! `postgres_test` job).

use chrono::NaiveDate;
use std::ops::Bound;
use std::sync::OnceLock;

use rustango::core::case::case;
use rustango::core::{Column as _, Model as _, SelectQuery, SqlValue, F};
use rustango::sql::{sqlx, Auto, FetcherPool as _, Pool, Range, UpdaterPool as _};
use rustango::{sql, Model};
use tokio::sync::Mutex;

fn live_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rng_event")]
#[allow(dead_code)]
pub struct Event {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 80)]
    pub name: String,
    pub seats: Range<i32>,
    pub valid_on: Range<NaiveDate>,
}

async fn pool() -> Option<Pool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let pg = rustango::sql::PgPool::connect(&url)
        .await
        .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}"));
    Some(pg.into())
}

async fn fresh(pool: &Pool) {
    let pg = pool.as_postgres().expect("postgres pool");
    sqlx::query(r#"DROP TABLE IF EXISTS "rng_event" CASCADE"#)
        .execute(pg)
        .await
        .unwrap();
    sqlx::query(
        r#"CREATE TABLE "rng_event" (
            "id"       BIGSERIAL PRIMARY KEY,
            "name"     VARCHAR(80) NOT NULL,
            "seats"    int4range NOT NULL,
            "valid_on" daterange NOT NULL
        )"#,
    )
    .execute(pg)
    .await
    .unwrap();
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

async fn insert(pool: &Pool, name: &str, seats: Range<i32>, valid_on: Range<NaiveDate>) -> i64 {
    let mut e = Event {
        id: Auto::default(),
        name: name.to_owned(),
        seats,
        valid_on,
    };
    e.save(pool).await.unwrap();
    *e.id.get().unwrap()
}

#[tokio::test]
async fn range_columns_round_trip() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;

    let id = insert(
        &pool,
        "concert",
        Range::closed_open(1, 100),
        Range::closed_open(date(2025, 6, 1), date(2025, 6, 30)),
    )
    .await;

    let row = Event::objects()
        .filter("id", id)
        .first(&pool)
        .await
        .unwrap()
        .expect("row present");
    assert_eq!(row.name, "concert");
    // PG normalizes discrete ranges to the canonical `[lower, upper)` form.
    assert_eq!(row.seats.lower, Bound::Included(1));
    assert_eq!(row.seats.upper, Bound::Excluded(100));
    assert_eq!(row.valid_on.lower, Bound::Included(date(2025, 6, 1)));
    assert_eq!(row.valid_on.upper, Bound::Excluded(date(2025, 6, 30)));
}

#[tokio::test]
async fn unbounded_upper_round_trips() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;

    let id = insert(
        &pool,
        "open-ended",
        Range::at_least(5),
        Range::closed_open(date(2025, 1, 1), date(2026, 1, 1)),
    )
    .await;
    let row = Event::objects()
        .filter("id", id)
        .first(&pool)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.seats.lower, Bound::Included(5));
    assert_eq!(row.seats.upper, Bound::Unbounded);
}

#[tokio::test]
async fn range_contains_operator_filters() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;

    insert(
        &pool,
        "small",
        Range::closed_open(1, 10),
        Range::closed_open(date(2025, 1, 1), date(2025, 2, 1)),
    )
    .await;
    insert(
        &pool,
        "large",
        Range::closed_open(50, 200),
        Range::closed_open(date(2025, 1, 1), date(2025, 2, 1)),
    )
    .await;

    // `seats @> int4range(5,6)` — only "small" contains seat 5.
    let names: Vec<String> = Event::objects()
        .where_(Event::seats.range_contains("[5,6)"))
        .fetch(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec!["small"]);
}

/// A range binds as text, so PG needs its type in a CASE and a null-safe
/// compare too.
#[tokio::test]
async fn a_range_keeps_its_type_in_case_and_null_safe_compare() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;
    let days = || Range::closed_open(date(2025, 1, 1), date(2025, 2, 1));
    insert(&pool, "a", Range::closed_open(1, 10), days()).await;
    insert(&pool, "b", Range::closed_open(20, 30), days()).await;

    let wider = case()
        .when(
            Event::name.eq("a"),
            SqlValue::from(Range::closed_open(1, 99)),
        )
        .default(F("seats"));
    let n = Event::objects().update().set_expr("seats", wider);
    assert_eq!(n.execute(&pool).await.expect("CASE in an UPDATE"), 2);
    let same = Event::seats.is_not_distinct_from(Range::closed_open(1, 99));
    let names = Event::objects().where_(same).pluck::<String>("name", &pool);
    assert_eq!(names.await.expect("IS NOT DISTINCT FROM"), ["a"]);
    let same = Event::seats.eq_expr(SqlValue::from(Range::closed_open(1, 99)));
    let names = Event::objects().where_(same).pluck::<String>("name", &pool);
    assert_eq!(names.await.expect("eq_expr"), ["a"]);
}

/// An empty range has no bounds, so every read says so; it was read as one
/// open on both sides, which holds every value.
#[tokio::test]
async fn an_empty_range_is_a_read_error() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;
    let days = || Range::closed_open(date(2025, 1, 1), date(2025, 2, 1));
    let full = insert(&pool, "full", Range::closed_open(1, 10), days()).await;
    let empty = insert(&pool, "none", Range::closed_open(5, 5), days()).await;
    let says = |what: &str, e: String| assert!(e.contains("range is empty"), "{what}: {e}");
    let the_empty = || Event::objects().filter("id", empty);

    says(
        "typed",
        the_empty().fetch(&pool).await.unwrap_err().to_string(),
    );
    let one = the_empty().values_list_flat("seats");
    let one: Result<Vec<Range<i32>>, _> = one.fetch(&pool).await;
    says("flat", one.unwrap_err().to_string());
    let list = the_empty().values_list(&["seats"]).fetch(&pool).await;
    says("values_list", list.unwrap_err().to_string());
    let dict = the_empty().values(&["seats"]).fetch(&pool).await;
    says("values", dict.unwrap_err().to_string());
    let sql = "SELECT seats FROM rng_event ORDER BY id";
    let raw = sql::raw_query_rows(sql, Vec::new(), &pool).await;
    says("raw", raw.unwrap_err().to_string());
    let fields: Vec<_> = Event::SCHEMA.fields.iter().collect();
    let select = SelectQuery::by_pk(Event::SCHEMA, "id", SqlValue::I64(empty));
    let json = sql::select_one_row_as_json(&select, &fields, &pool).await;
    says("admin", json.unwrap_err().to_string());
    // The text protocol spells it `empty`.
    let pg = pool.as_postgres().unwrap();
    let row = sqlx::raw_sql("SELECT 'empty'::int4range AS r")
        .fetch_one(pg)
        .await
        .unwrap();
    let text = sqlx::Row::try_get::<Range<i32>, _>(&row, "r");
    says("text", text.unwrap_err().to_string());

    // The other rows still read, and the empty ones can be left out.
    let rest = Event::objects().filter("id", full).fetch(&pool).await;
    assert_eq!(rest.unwrap()[0].seats, Range::closed_open(1, 10));
    let sql = "SELECT seats FROM rng_event WHERE NOT isempty(seats)";
    let raw = sql::raw_query_rows(sql, Vec::new(), &pool).await.unwrap();
    assert_eq!(raw.rows().len(), 1);
}

/// `values()` read a range as NULL.
#[tokio::test]
async fn values_give_a_range_as_its_literal() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;
    let days = Range::closed_open(date(2025, 1, 1), date(2025, 2, 1));
    insert(&pool, "a", Range::at_least(5), days.clone()).await;
    let rows = Event::objects().values_list(&["seats", "valid_on"]);
    let rows = rows.fetch(&pool).await.expect("values_list");
    // As the typed read gives them.
    let want: [SqlValue; 2] = [Range::<i32>::at_least(5).into(), days.into()];
    assert_eq!(rows[0], want);

    let kinds = "SELECT '[1,5)'::int8range, '[1.5,2.5)'::numrange, NULL::int4range, \
                 '[2025-01-01 00:00+00,2025-01-02 00:00+00)'::tstzrange";
    let rows = sql::raw_query_rows(kinds, Vec::new(), &pool).await;
    let rows = rows.expect("raw rows");
    let text = |s: &str| SqlValue::RangeLiteral(s.to_owned());
    let want = [
        text("[1,5)"),
        text("[1.5,2.5)"),
        SqlValue::Null,
        text("[2025-01-01T00:00:00+00:00,2025-01-02T00:00:00+00:00)"),
    ];
    assert_eq!(rows.rows()[0].values(), want);
}
