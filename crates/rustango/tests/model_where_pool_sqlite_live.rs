#![cfg(feature = "sqlite")]
//! Live SQLite tests for the macro-emitted
//! `Model::objects().filter(col, val).fetch(pool)` shortcut — every row matching a
//! single column equality.

use rustango::prelude::*;
use rustango::sql::{sqlx, Auto, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "mwp_post")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    #[rustango(max_length = 80)]
    pub status: String,
}

async fn make_pool() -> Pool {
    let p = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    sqlx::query(
        "CREATE TABLE mwp_post (
            id     INTEGER PRIMARY KEY AUTOINCREMENT,
            title  TEXT NOT NULL,
            status TEXT NOT NULL
        )",
    )
    .execute(&p)
    .await
    .unwrap();
    Pool::Sqlite(p)
}

async fn seed(pool: &Pool) {
    for (title, status) in [
        ("draft a", "draft"),
        ("draft b", "draft"),
        ("published a", "published"),
    ] {
        let mut p = Post {
            id: Auto::default(),
            title: title.into(),
            status: status.into(),
        };
        p.save(pool).await.unwrap();
    }
}

#[tokio::test]
async fn where_pool_returns_matching_rows() {
    let pool = make_pool().await;
    seed(&pool).await;
    let rows = Post::objects()
        .filter("status", "draft")
        .fetch(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    for r in &rows {
        assert_eq!(r.status, "draft");
    }
}

#[tokio::test]
async fn where_pool_returns_empty_for_no_match() {
    let pool = make_pool().await;
    seed(&pool).await;
    let rows = Post::objects()
        .filter("status", "archived")
        .fetch(&pool)
        .await
        .unwrap();
    assert!(rows.is_empty());
}
