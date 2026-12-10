//! A `#[rustango(soft_delete)]` model hides its trashed rows from every
//! queryset by default; `.with_trashed()` lifts that, and lookups keyed by a
//! loaded row (`fresh`, `increment`, a forward `ForeignKey`) still see them.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::{DateTime, Utc};
use rustango::core::GlobalScope;
use rustango::prelude::*;
use rustango::sql::{Auto, ForeignKey, Pool};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "sdscope_post",
    app = "sdscope",
    reverse_has(name = "comments", child = "Comment", child_fk_column = "post_id")
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    pub score: i64,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "sdscope_comment", app = "sdscope")]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(column = "post_id")]
    pub post: ForeignKey<Post>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Comment::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Post>(pool).await;
    rustango::testkit::matrix::fresh_table::<Comment>(pool).await;
}

/// Live posts "a" (3), "b" (5); trashed "t" (40). Returns them in that order.
async fn seed(pool: &Pool) -> Vec<Post> {
    let mut rows = Vec::new();
    for (title, score) in [("a", 3_i64), ("b", 5), ("t", 40)] {
        let mut p = Post {
            id: Auto::default(),
            title: title.into(),
            score,
            deleted_at: None,
        };
        p.insert(pool).await.expect("seed post");
        rows.push(p);
    }
    assert_eq!(rows[2].soft_delete(pool).await.unwrap(), 1);
    rows
}

fn pk(p: &Post) -> i64 {
    *p.id.get().expect("pk")
}

fn titles(mut rows: Vec<Post>) -> Vec<String> {
    rows.sort_by_key(pk);
    rows.into_iter().map(|p| p.title).collect()
}

async fn default_hides_trashed_rows(pool: &Pool) {
    let rows = seed(pool).await;
    let live = Post::objects().fetch(pool).await.unwrap();
    assert_eq!(titles(live), ["a", "b"]);
    assert!(Post::find(pk(&rows[2]), pool).await.unwrap().is_none());
    let none = Post::objects().filter("title", "t").fetch(pool).await;
    assert!(
        none.unwrap().is_empty(),
        "a filter does not reach a trashed row"
    );
}

async fn with_trashed_lifts_the_scope(pool: &Pool) {
    seed(pool).await;
    let all = Post::objects().with_trashed().fetch(pool).await.unwrap();
    assert_eq!(titles(all), ["a", "b", "t"]);
    let named = Post::objects()
        .without_global_scope(GlobalScope::SOFT_DELETE)
        .count(pool)
        .await
        .unwrap();
    assert_eq!(named, 3, "the scope has a name");
    let unscoped = Post::objects().without_global_scopes().count(pool).await;
    assert_eq!(unscoped.unwrap(), 3);
    let trashed = Post::objects().only_trashed().fetch(pool).await.unwrap();
    assert_eq!(titles(trashed), ["t"]);
    // The last of active / with_trashed / only_trashed wins.
    let live = Post::objects().with_trashed().active().count(pool).await;
    assert_eq!(live.unwrap(), 2);
    let trashed = Post::objects().active().only_trashed().count(pool).await;
    assert_eq!(trashed.unwrap(), 1);
    let kept = Post::objects()
        .without_global_scopes()
        .active()
        .count(pool)
        .await;
    assert_eq!(kept.unwrap(), 2, "active() is a filter, not a scope");
}

async fn count_exists_aggregate_follow_the_scope(pool: &Pool) {
    seed(pool).await;
    assert_eq!(Post::objects().count(pool).await.unwrap(), 2);
    assert_eq!(Post::count(pool).await.unwrap(), 2);
    assert!(!Post::objects()
        .filter("title", "t")
        .exists(pool)
        .await
        .unwrap());
    let found = Post::objects()
        .with_trashed()
        .filter("title", "t")
        .exists(pool);
    assert!(found.await.unwrap());
    let sum: Option<i64> = Post::objects().sum("score", pool).await.unwrap();
    assert_eq!(sum, Some(8));
    let max: Option<i64> = Post::objects().max("score", pool).await.unwrap();
    assert_eq!(max, Some(5));
    let all: Option<i64> = Post::objects()
        .with_trashed()
        .sum("score", pool)
        .await
        .unwrap();
    assert_eq!(all, Some(48));
}

async fn bulk_writes_skip_trashed_rows(pool: &Pool) {
    let rows = seed(pool).await;
    let n = Post::objects()
        .update()
        .set("score", 0_i64)
        .execute(pool)
        .await;
    assert_eq!(n.unwrap(), 2);
    let trashed = rows[2].fresh(pool).await.unwrap().expect("trashed row");
    assert_eq!(trashed.score, 40, "a bulk update reached a trashed row");

    let q = Post::objects().compile_delete().unwrap();
    assert_eq!(rustango::sql::delete_pool(&q, pool).await.unwrap(), 2);
    assert_eq!(Post::objects().with_trashed().count(pool).await.unwrap(), 1);
    let q = Post::objects().with_trashed().compile_delete().unwrap();
    assert_eq!(rustango::sql::delete_pool(&q, pool).await.unwrap(), 1);
}

async fn instance_methods_see_a_trashed_row(pool: &Pool) {
    let rows = seed(pool).await;
    let mut trashed = rows[2].clone();
    let fresh = trashed.fresh(pool).await.unwrap().expect("fresh");
    assert!(fresh.deleted_at.is_some());
    trashed.refresh_from_db(pool).await.unwrap();
    assert_eq!(trashed.increment("score", 2, pool).await.unwrap(), 1);
    assert_eq!(trashed.fresh(pool).await.unwrap().unwrap().score, 42);
}

async fn a_forward_fk_loads_a_trashed_parent(pool: &Pool) {
    let rows = seed(pool).await;
    let mut c = Comment {
        id: Auto::default(),
        post: ForeignKey::new(pk(&rows[2])),
        deleted_at: None,
    };
    c.insert(pool).await.unwrap();
    let parent = c.post.get(pool).await.expect("FK to a trashed parent");
    assert_eq!(parent.title, "t");
}

async fn relations_hide_trashed_children(pool: &Pool) {
    let rows = seed(pool).await;
    for (post, trash) in [(&rows[0], false), (&rows[1], true)] {
        let mut c = Comment {
            id: Auto::default(),
            post: ForeignKey::new(pk(post)),
            deleted_at: None,
        };
        c.insert(pool).await.unwrap();
        if trash {
            c.soft_delete(pool).await.unwrap();
        }
    }
    let with = Post::objects().where_has("comments").fetch(pool).await;
    assert_eq!(titles(with.unwrap()), ["a"], "a trashed child counts");
    let without = Post::objects().where_doesnt_have("comments").fetch(pool);
    assert_eq!(titles(without.await.unwrap()), ["b"]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        default_hides_trashed_rows,
        with_trashed_lifts_the_scope,
        count_exists_aggregate_follow_the_scope,
        bulk_writes_skip_trashed_rows,
        instance_methods_see_a_trashed_row,
        a_forward_fk_loads_a_trashed_parent,
        relations_hide_trashed_children,
    ],
}
