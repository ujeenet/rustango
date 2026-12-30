#![allow(irrefutable_let_patterns, unreachable_patterns)]
// Pool enum is single-variant in sqlite-only builds; patterns become refutable / reachable on multi-backend builds.
//! Live test for `Fixture::load_into` +
//! `load_all` against SQLite. Proves fixture loading works on
//! any backend without Postgres.

#![cfg(feature = "sqlite")]

use rustango::orm::fixtures::{load_all, Fixture};
use rustango::sql::{sqlx, Pool};
use serde_json::json;

async fn sqlite_pool_with_table() -> Pool {
    let pool = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory pool");
    sqlx::query(
        r#"CREATE TABLE fixture_widgets (
            id    INTEGER PRIMARY KEY,
            name  TEXT NOT NULL,
            count INTEGER NOT NULL DEFAULT 0,
            active INTEGER NOT NULL DEFAULT 0
        )"#,
    )
    .execute(&pool)
    .await
    .expect("create widget table");
    Pool::Sqlite(pool)
}

#[tokio::test]
async fn fixture_load_into_pool_inserts_rows_on_sqlite() {
    let pool = sqlite_pool_with_table().await;

    let f = Fixture::new("widgets")
        .with_row(
            json!({
                "id": 1, "name": "alpha", "count": 10, "active": true,
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .with_row(
            json!({
                "id": 2, "name": "beta", "count": 20, "active": false,
            })
            .as_object()
            .unwrap()
            .clone(),
        );

    let inserted = f
        .load_into("fixture_widgets", &pool)
        .await
        .expect("load_into");
    assert_eq!(inserted, 2);

    // Verify the rows landed correctly.
    if let Pool::Sqlite(sq) = &pool {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fixture_widgets")
            .fetch_one(sq)
            .await
            .expect("count");
        assert_eq!(count, 2);

        let first_name: String =
            sqlx::query_scalar("SELECT name FROM fixture_widgets WHERE id = 1")
                .fetch_one(sq)
                .await
                .expect("name");
        assert_eq!(first_name, "alpha");
    }
}

#[tokio::test]
async fn load_all_pool_orders_fixtures_on_sqlite() {
    let pool = sqlite_pool_with_table().await;
    sqlx::query("DELETE FROM fixture_widgets")
        .execute(match &pool {
            Pool::Sqlite(p) => p,
            _ => unreachable!(),
        })
        .await
        .ok();

    let f1 = Fixture::new("widgets-a").with_row(
        json!({"id": 10, "name": "first", "count": 1, "active": true})
            .as_object()
            .unwrap()
            .clone(),
    );
    let f2 = Fixture::new("widgets-b").with_row(
        json!({"id": 20, "name": "second", "count": 2, "active": false})
            .as_object()
            .unwrap()
            .clone(),
    );

    let total = load_all(&[("fixture_widgets", &f1), ("fixture_widgets", &f2)], &pool)
        .await
        .expect("load_all");
    assert_eq!(total, 2);
}

#[derive(rustango::Model, Debug)]
#[rustango(table = "fixture_stamped")]
pub struct Stamped {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: rustango::sql::Auto<uuid::Uuid>,
    #[rustango(max_length = 20)]
    pub name: String,
    #[rustango(auto_now_add)]
    pub made: rustango::sql::Auto<chrono::DateTime<chrono::Utc>>,
}

/// A typed row gets what `insert` would fill; what the file gives stays.
#[tokio::test]
async fn a_typed_row_gets_its_server_made_columns() {
    let pool = Pool::connect("sqlite::memory:").await.expect("pool");
    rustango::testkit::matrix::fresh_table::<Stamped>(&pool).await;
    let row = |v: serde_json::Value| v.as_object().unwrap().clone();
    let f = Fixture::new("stamped")
        .with_row(row(json!({"name": "new"})))
        .with_row(row(json!({"name": "old", "made": "2020-01-02T03:04:05Z"})));
    let n = f.load_into("fixture_stamped", &pool).await.expect("load");
    assert_eq!(n, 2);
    let rows = Stamped::objects().order_by(&[("name", false)]);
    let rows = rustango::sql::FetcherPool::fetch(rows, &pool)
        .await
        .expect("fetch");
    let now = chrono::Utc::now();
    let made = |i: usize| *rows[i].made.get().unwrap();
    assert!((now - made(0)).num_minutes() < 5, "{}", made(0));
    assert_eq!(made(1).to_rfc3339(), "2020-01-02T03:04:05+00:00");
}
