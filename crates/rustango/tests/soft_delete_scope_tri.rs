//! A `#[rustango(soft_delete)]` model hides its trashed rows from every
//! queryset by default; `.with_trashed()` lifts that, and lookups keyed by a
//! loaded row (`fresh`, `increment`, a forward `ForeignKey`) still see them.
//! A find-or-create whose lookup only a trashed row matches is refused.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::{DateTime, Utc};
use rustango::core::{GlobalScope, Op};
use rustango::prelude::*;
use rustango::sql::{
    get_or_create_tx, transaction_pool, update_or_create_tx, Auto, ExecError, ForeignKey, Pool,
    PoolTx,
};
use rustango::testkit::matrix;
use rustango::{sql, tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "sdscope_post",
    app = "sdscope",
    reverse_has(name = "comments", child = "Comment", child_fk_column = "post_id"),
    reverse_has(name = "notes", child = "Comment", child_fk_column = "post"),
    m2m(
        name = "related",
        to = "sdscope_post",
        through = "sdscope_post_link",
        src = "from_id",
        dst = "to_id"
    )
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

#[derive(Model, Debug, Clone)]
#[rustango(table = "sdscope_post_link", app = "sdscope")]
pub struct PostLink {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub from_id: i64,
    pub to_id: i64,
}

async fn setup(pool: &Pool) {
    matrix::drop_table(pool, Comment::SCHEMA.table).await;
    matrix::fresh_table::<Post>(pool).await;
    matrix::fresh_table::<Comment>(pool).await;
    matrix::fresh_table::<PostLink>(pool).await;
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

type BoxedRow<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Post, ExecError>> + Send + 'a>>;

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
    assert_eq!(sql::delete_pool(&q, pool).await.unwrap(), 2);
    assert_eq!(Post::objects().with_trashed().count(pool).await.unwrap(), 1);
    let q = Post::objects().with_trashed().compile_delete().unwrap();
    assert_eq!(sql::delete_pool(&q, pool).await.unwrap(), 1);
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

fn is_soft_deleted(r: Result<(Post, bool), ExecError>) -> bool {
    matches!(r, Err(ExecError::SoftDeleted { .. }))
}

fn post(id: Auto<i64>, title: &str) -> Post {
    Post {
        id,
        title: title.into(),
        score: 0,
        deleted_at: None,
    }
}

/// A trashed key is refused, whatever key the fallback carries: no
/// duplicate row, no resurrected one.
async fn find_or_insert_refuses_a_trashed_key(pool: &Pool) {
    let rows = seed(pool).await;
    let t = pk(&rows[2]);
    let fresh = Post::find_or_insert(t, pool, || post(Auto::default(), "dup")).await;
    assert!(
        matches!(
            &fresh,
            Err(ExecError::SoftDeleted {
                op: "find_or_insert",
                ..
            })
        ),
        "a new row beside a trashed key, named by its own op: {fresh:?}"
    );
    let same = Post::find_or_insert(t, pool, || post(Auto::Set(t), "back")).await;
    assert!(is_soft_deleted(same), "a trashed row overwritten");
    let kept = rows[2].fresh(pool).await.unwrap().expect("trashed row");
    assert!(kept.trashed() && kept.title == "t");
    assert_eq!(Post::objects().with_trashed().count(pool).await.unwrap(), 3);
    let (live, found) = Post::find_or_insert(pk(&rows[0]), pool, || post(Auto::default(), "x"))
        .await
        .unwrap();
    assert!(found && live.title == "a");
    let (new, found) = Post::find_or_insert(t + 100, pool, || post(Auto::default(), "n"))
        .await
        .unwrap();
    assert!(!found && new.title == "n");
}

fn insert_tx<'a>(tx: &'a mut PoolTx<'_>) -> BoxedRow<'a> {
    Box::pin(async move {
        let mut p = post(Auto::default(), "t");
        p.insert_on(&mut *tx).await?;
        Ok(p)
    })
}

fn keep_tx<'a>(_: &'a mut PoolTx<'_>, p: Post) -> BoxedRow<'a> {
    Box::pin(async move { Ok(p) })
}

/// `get_or_create` and its siblings refuse a filter only a trashed row
/// matches; `.with_trashed()` returns that row.
async fn get_or_create_refuses_a_trashed_match(pool: &Pool) {
    seed(pool).await;
    let create = |pool: Pool| async move {
        let mut p = post(Auto::default(), "t");
        p.insert(&pool).await?;
        Ok(p)
    };
    let t = || Post::objects().filter("title", "t");
    assert!(is_soft_deleted(t().get_or_create(create, pool).await));
    assert!(is_soft_deleted(t().first_or_create(create, pool).await));
    let update = |_: Pool, p: Post| async move { Ok(p) };
    assert!(is_soft_deleted(
        t().update_or_create(update, create, pool).await
    ));
    let mut tx = transaction_pool(pool).await.unwrap();
    assert!(is_soft_deleted(
        get_or_create_tx(t(), insert_tx, &mut tx).await
    ));
    let r = update_or_create_tx(t(), keep_tx, insert_tx, &mut tx).await;
    assert!(is_soft_deleted(r));
    tx.rollback().await.unwrap();
    assert_eq!(Post::objects().with_trashed().count(pool).await.unwrap(), 3);

    let (row, created) = t()
        .with_trashed()
        .get_or_create(create, pool)
        .await
        .unwrap();
    assert!(!created && row.trashed());
    let (row, created) = Post::objects()
        .filter("title", "new")
        .get_or_create(
            |pool: Pool| async move {
                let mut p = post(Auto::default(), "new");
                p.insert(&pool).await?;
                Ok(p)
            },
            pool,
        )
        .await
        .unwrap();
    assert!(created && row.title == "new");
}

/// Gives a capturing closure the higher-ranked signature `_tx` wants.
fn tx_fn<F>(f: F) -> F
where
    F: for<'a, 't> FnOnce(&'a mut PoolTx<'t>) -> BoxedRow<'a>,
{
    f
}

/// Inserts `id` as a trashed row on its own connection, then `id` live:
/// a concurrent writer's trashed twin, landing after the miss was checked.
async fn insert_after_trashed_twin(pool: Pool, id: i64) -> Result<Post, ExecError> {
    let mut twin = post(Auto::Set(id), "twin");
    twin.insert(&pool).await.expect("twin");
    twin.soft_delete(&pool).await.expect("trash twin");
    let mut p = post(Auto::Set(id), "live");
    p.insert(&pool).await?;
    Ok(p)
}

/// A trashed twin that lands after the miss check is still `SoftDeleted`
/// when the create loses to it, not the raw unique violation.
async fn lost_race_to_a_trashed_twin_is_soft_deleted(pool: &Pool) {
    seed(pool).await;
    let q = |id: i64| Post::objects().filter("id", id);
    let r = q(100)
        .get_or_create(|p: Pool| insert_after_trashed_twin(p, 100), pool)
        .await;
    assert!(is_soft_deleted(r), "get_or_create");
    let keep = |_: Pool, p: Post| async move { Ok(p) };
    let r = q(101)
        .update_or_create(keep, |p: Pool| insert_after_trashed_twin(p, 101), pool)
        .await;
    assert!(is_soft_deleted(r), "update_or_create");

    // SQLite: the twin's own connection would wait on the open write lock.
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let mut tx = transaction_pool(pool).await.unwrap();
    let other = pool.clone();
    let r = get_or_create_tx(
        q(102),
        tx_fn(move |tx| {
            Box::pin(async move {
                let mut twin = post(Auto::Set(102), "twin");
                twin.insert(&other).await.expect("twin");
                twin.soft_delete(&other).await.expect("trash twin");
                let mut p = post(Auto::Set(102), "live");
                p.insert_on(&mut *tx).await?;
                Ok(p)
            })
        }),
        &mut tx,
    )
    .await;
    assert!(
        matches!(r, Err(ExecError::SoftDeleted { .. })),
        "get_or_create_tx: {r:?}"
    );
    tx.rollback().await.unwrap();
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

    // The child's key may be named by its column or by its field.
    for (relation, exists) in [
        ("comments", Post::comments_exists_expr()),
        ("notes", Post::notes_exists_expr()),
    ] {
        for with in [
            Post::objects().where_has(relation),
            Post::objects().where_has_count(relation, Op::Eq, 1),
            Post::objects().where_raw(exists.clone()),
        ] {
            let with = with.fetch(pool).await.expect(relation);
            assert_eq!(titles(with), ["a"], "{relation}");
        }
    }
    for (post, n) in [(&rows[0], 1), (&rows[1], 0)] {
        assert_eq!(post.comments_count(pool).await.expect("comments"), n);
        assert_eq!(post.notes_count(pool).await.expect("notes"), n);
    }
}

/// A many-to-many counted its links, so a trashed target counted too.
async fn a_link_to_a_trashed_row_does_not_count(pool: &Pool) {
    let rows = seed(pool).await;
    // "a" is linked to the trashed row alone, "b" to it and to "a".
    for (from, to) in [(0, 2), (1, 2), (1, 0)] {
        let mut link = PostLink {
            id: Auto::default(),
            from_id: pk(&rows[from]),
            to_id: pk(&rows[to]),
        };
        link.insert(pool).await.expect("link");
    }
    let with = Post::objects().where_has("related");
    assert_eq!(titles(with.clone().fetch(pool).await.unwrap()), ["b"]);
    let without = Post::objects().where_doesnt_have("related").fetch(pool);
    assert_eq!(titles(without.await.unwrap()), ["a"]);
    let one = Post::objects().where_has_count("related", Op::Eq, 1);
    assert_eq!(titles(one.fetch(pool).await.unwrap()), ["b"]);
    let counts = Post::objects().annotate_count("related").fetch(pool).await;
    let mut counts: Vec<_> = counts
        .unwrap()
        .iter()
        .map(|r| format!("{:?} {:?}", r["title"], r["related_count"]))
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, [r#"String("a") I64(0)"#, r#"String("b") I64(1)"#]);

    // MySQL reads no table it writes, unless wrapped.
    let n = with.update().set("score", 9_i64).execute(pool).await;
    assert_eq!(n.expect("update"), 1);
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
        a_link_to_a_trashed_row_does_not_count,
        find_or_insert_refuses_a_trashed_key,
        get_or_create_refuses_a_trashed_match,
        lost_race_to_a_trashed_twin_is_soft_deleted,
    ],
}
