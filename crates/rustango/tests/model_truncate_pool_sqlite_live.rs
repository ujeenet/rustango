#![cfg(feature = "sqlite")]
//! Live SQLite tests for the macro-emitted
//! `Model::truncate(pool)` shortcut — empty the model's table.

use rustango::prelude::*;
use rustango::sql::{sqlx, Auto, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "mtr_post")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

async fn make_pool() -> Pool {
    let p = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    sqlx::query(
        "CREATE TABLE mtr_post (
            id    INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL
        )",
    )
    .execute(&p)
    .await
    .unwrap();
    Pool::Sqlite(p)
}

#[tokio::test]
async fn truncate_pool_clears_table() {
    let pool = make_pool().await;
    for t in ["a", "b", "c"] {
        let mut p = Post {
            id: Auto::default(),
            title: t.into(),
        };
        p.save(&pool).await.unwrap();
    }
    assert_eq!(Post::count(&pool).await.unwrap(), 3);

    Post::truncate(&pool).await.unwrap();
    assert_eq!(Post::count(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn truncate_pool_on_empty_table_is_noop() {
    let pool = make_pool().await;
    Post::truncate(&pool).await.unwrap();
    assert_eq!(Post::count(&pool).await.unwrap(), 0);
}

/// In the attached `mtr_far` database, beside a same-named decoy table here.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mtr_far_post", schema = "mtr_far", managed = false)]
#[allow(dead_code)]
pub struct FarPost {
    #[rustango(primary_key)]
    pub id: i64,
}

/// [`FarPost`], audited: its truncate takes the audit path.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "mtr_far_note",
    schema = "mtr_far",
    managed = false,
    audit(track = "label")
)]
#[allow(dead_code)]
pub struct FarNote {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub label: String,
}

/// One connection with `mtr_far` attached; both tables there and here, a row each.
async fn far_pool() -> Pool {
    let p = rustango::sql::sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("ATTACH DATABASE ':memory:' AS mtr_far")
                    .execute(conn)
                    .await
                    .map(drop)
            })
        })
        .connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    let pool = Pool::Sqlite(p);
    for at in ["", "mtr_far."] {
        for t in ["mtr_far_post", "mtr_far_note"] {
            for sql in [
                format!(
                    "CREATE TABLE {at}{t} (id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT '')"
                ),
                format!("INSERT INTO {at}{t} (id) VALUES (1)"),
            ] {
                rustango::sql::raw_execute_pool(&sql, Vec::new(), &pool)
                    .await
                    .unwrap();
            }
        }
    }
    rustango::orm::audit::ensure_table(&pool)
        .await
        .expect("audit table");
    pool
}

async fn count(pool: &Pool, at: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {at}");
    rustango::sql::raw_query_pool::<(i64,)>(&sql, Vec::new(), pool)
        .await
        .unwrap()[0]
        .0
}

/// A plain truncate empties the model's own table in the other database,
/// audited or not; the same-named table here keeps its row.
#[tokio::test]
async fn truncate_empties_the_table_in_its_schema() {
    let pool = far_pool().await;
    assert_eq!(FarPost::truncate(&pool).await.unwrap(), 1);
    assert_eq!(count(&pool, "mtr_far.mtr_far_post").await, 0);
    assert_eq!(count(&pool, "main.mtr_far_post").await, 1);
    assert_eq!(FarNote::truncate(&pool).await.unwrap(), 1);
    assert_eq!(count(&pool, "mtr_far.mtr_far_note").await, 0);
    assert_eq!(count(&pool, "main.mtr_far_note").await, 1);
}

/// A cascade cannot find the referencing tables there: refused before any
/// SQL, audited or not, and nothing is emptied.
#[tokio::test]
async fn truncate_cascade_refuses_a_table_in_another_database() {
    let pool = far_pool().await;
    for err in [
        FarPost::truncate_cascade(&pool).await.unwrap_err(),
        FarNote::truncate_cascade(&pool).await.unwrap_err(),
    ] {
        assert!(
            matches!(
                err,
                rustango::sql::ExecError::QualifiedTableUnsupported {
                    operation: "truncate_cascade",
                    ..
                }
            ),
            "{err:?}"
        );
    }
    for at in [
        "mtr_far.mtr_far_post",
        "main.mtr_far_post",
        "mtr_far.mtr_far_note",
        "main.mtr_far_note",
    ] {
        assert_eq!(count(&pool, at).await, 1, "{at}");
    }
}
