#![cfg(feature = "postgres")]
//! Live PostgreSQL round-trip for `Array<T>` columns.
//! Proves the typed field wrapper writes a native
//! PG array (`text[]` / `integer[]`) on INSERT and decodes it back into
//! `Array<T>` on SELECT, and that the `@>` containment operator filters
//! on it.
//!
//! Skips silently when `DATABASE_URL` is unset (runs in CI's
//! `postgres_test` job).

use std::sync::OnceLock;

use rustango::core::case::case;
use rustango::core::{Column as _, SqlValue, TypedFilter, F};
use rustango::sql::{sqlx, Array, Auto, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::{sql, Model};
use tokio::sync::Mutex;

fn live_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "arr_post")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub tags: Array<String>,
    pub scores: Array<i32>,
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
    sqlx::query(r#"DROP TABLE IF EXISTS "arr_post" CASCADE"#)
        .execute(pg)
        .await
        .unwrap();
    sqlx::query(
        r#"CREATE TABLE "arr_post" (
            "id"     BIGSERIAL PRIMARY KEY,
            "title"  VARCHAR(200) NOT NULL,
            "tags"   text[] NOT NULL DEFAULT '{}',
            "scores" integer[] NOT NULL DEFAULT '{}'
        )"#,
    )
    .execute(pg)
    .await
    .unwrap();
}

async fn insert(pool: &Pool, title: &str, tags: &[&str], scores: &[i32]) -> i64 {
    let mut p = Post {
        id: Auto::default(),
        title: title.to_owned(),
        tags: Array(tags.iter().map(|s| (*s).to_owned()).collect()),
        scores: Array(scores.to_vec()),
    };
    p.save(pool).await.unwrap();
    *p.id.get().unwrap()
}

#[tokio::test]
async fn array_columns_round_trip() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;

    let id = insert(&pool, "hello", &["rust", "orm", "pg"], &[10, 20, 30]).await;

    let row = Post::objects()
        .filter("id", id)
        .first(&pool)
        .await
        .unwrap()
        .expect("row present");
    assert_eq!(row.title, "hello");
    assert_eq!(&*row.tags, &["rust", "orm", "pg"]);
    assert_eq!(&*row.scores, &[10, 20, 30]);
}

#[tokio::test]
async fn empty_array_round_trips() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;

    let id = insert(&pool, "empty", &[], &[]).await;
    let row = Post::objects()
        .filter("id", id)
        .first(&pool)
        .await
        .unwrap()
        .unwrap();
    assert!(row.tags.is_empty());
    assert!(row.scores.is_empty());
}

/// A mixed array is refused before the bind, which kept only the first
/// element's type; NULL elements are bound, not dropped.
#[tokio::test]
async fn a_mixed_array_is_refused_and_nulls_are_kept() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;
    let id = insert(&pool, "mixed", &[], &[5]).await;
    let set = r#"UPDATE "arr_post" SET "scores" = $1 WHERE "id" = $2"#;
    let mixed = SqlValue::Array(vec![SqlValue::I32(1), SqlValue::String("2".into())]);
    let err = sql::raw_execute_pool(set, vec![mixed, SqlValue::I64(id)], &pool)
        .await
        .expect_err("a mixed array bound");
    assert!(err.to_string().contains("mixed array"), "{err}");
    // No element names the type; PG would get an int4[] for any column.
    let all_null = SqlValue::Array(vec![SqlValue::Null, SqlValue::Null]);
    let err = sql::raw_execute_pool(set, vec![all_null, SqlValue::I64(id)], &pool)
        .await
        .expect_err("an all-NULL array bound");
    assert!(err.to_string().contains("all-NULL array"), "{err}");
    let with_null = SqlValue::Array(vec![SqlValue::I32(1), SqlValue::Null, SqlValue::I32(2)]);
    sql::raw_execute_pool(set, vec![with_null, SqlValue::I64(id)], &pool)
        .await
        .expect("an array with a NULL");
    let (scores,): (String,) =
        sqlx::query_as(r#"SELECT "scores"::text FROM "arr_post" WHERE "id" = $1"#)
            .bind(id)
            .fetch_one(pool.as_postgres().unwrap())
            .await
            .unwrap();
    assert_eq!(scores, "{1,NULL,2}");
}

#[tokio::test]
async fn array_contains_operator_filters() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;

    insert(&pool, "rusty", &["rust", "orm"], &[1]).await;
    insert(&pool, "pythonic", &["python", "orm"], &[2]).await;

    // `tags @> ARRAY['rust']` — only the first post.
    let mut titles: Vec<String> = Post::objects()
        .where_(Post::tags.array_contains(["rust".to_owned()]))
        .fetch(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.title)
        .collect();
    titles.sort();
    assert_eq!(titles, vec!["rusty"]);

    // `tags @> ARRAY['orm']` — both posts.
    let n = Post::objects()
        .where_(Post::tags.array_contains(["orm".to_owned()]))
        .fetch(&pool)
        .await
        .unwrap()
        .len();
    assert_eq!(n, 2);
}

/// An empty array says no element type: PG took it as `int4[]`, and a cached
/// statement kept the type of the first array.
#[tokio::test]
async fn an_empty_array_takes_the_type_of_its_column() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;
    // One statement text, so the second row meets the first one's plan.
    insert(&pool, "full", &["a"], &[1]).await;
    insert(&pool, "empty", &[], &[]).await;
    insert(&pool, "full again", &["b"], &[2]).await;

    let none = Vec::<String>::new;
    let title = |f: TypedFilter<Post>| {
        let q = Post::objects().where_(f).order_by(&[("id", false)]);
        q.pluck::<String>("title", &pool)
    };
    let all = title(Post::tags.array_contains(none())).await;
    assert_eq!(all.expect("@>").len(), 3);
    let within = title(Post::tags.array_contained_by(none())).await;
    assert_eq!(within.expect("<@"), ["empty"]);
    let shared = title(Post::tags.array_overlap(none())).await;
    assert!(shared.expect("&&").is_empty());

    let clear = case()
        .when(Post::title.eq("full"), SqlValue::Array(Vec::new()))
        .default(F("tags"));
    let n = Post::objects().update().set_expr("tags", clear);
    assert_eq!(n.execute(&pool).await.expect("CASE in an UPDATE"), 3);
    let within = title(Post::tags.array_contained_by(none())).await;
    assert_eq!(within.expect("<@"), ["full", "empty"]);
}

/// `values()` read an array with a NULL in it as NULL.
#[tokio::test]
async fn values_keep_the_nulls_of_an_array() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    fresh(&pool).await;
    let mixed = |items: Vec<SqlValue>| SqlValue::Array(items);
    let id = insert(&pool, "gaps", &[], &[]).await;
    let set = r#"UPDATE "arr_post" SET "tags" = $1, "scores" = $2 WHERE "id" = $3"#;
    let tags = mixed(vec!["a".into(), SqlValue::Null]);
    let scores = mixed(vec![SqlValue::Null, SqlValue::I32(2)]);
    sql::raw_execute_pool(set, vec![tags, scores, SqlValue::I64(id)], &pool)
        .await
        .expect("arrays with a NULL");
    let rows = Post::objects().values_list(&["tags", "scores"]);
    let rows = rows.fetch(&pool).await.expect("values_list");
    let json = |v| SqlValue::Json(v);
    assert_eq!(rows[0][0], json(serde_json::json!(["a", null])));
    assert_eq!(rows[0][1], json(serde_json::json!([null, 2])));
}

/// `array_agg` over a column no array field can have read as NULL.
#[tokio::test]
async fn values_read_an_array_of_any_common_type() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let id = "8c1f7a52-6f0e-4c1b-9d54-0a4b8a1f2c3d";
    let arrays = format!(
        "SELECT ARRAY[true, NULL], ARRAY['{id}'::uuid], ARRAY[1.5::float8], \
         ARRAY[0.5::float4], ARRAY[2::int2], ARRAY[1.10::numeric], \
         ARRAY['2024-01-06'::date], ARRAY['2024-01-06 02:00+00'::timestamptz], \
         NULL::bool[]"
    );
    let rows = sql::raw_query_rows(&arrays, Vec::new(), &pool).await;
    let rows = rows.expect("raw rows");
    let mut want = [
        serde_json::json!([true, null]),
        serde_json::json!([id]),
        serde_json::json!([1.5]),
        serde_json::json!([0.5]),
        serde_json::json!([2]),
        serde_json::json!(["1.10"]),
        serde_json::json!(["2024-01-06"]),
        serde_json::json!(["2024-01-06T02:00:00Z"]),
    ]
    .map(SqlValue::Json)
    .to_vec();
    want.push(SqlValue::Null);
    assert_eq!(rows.rows()[0].values(), want);
}
