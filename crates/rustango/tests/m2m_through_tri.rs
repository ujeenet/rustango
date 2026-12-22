//! `m2m(through = Model)` under engine v1 on every backend: the tables
//! `make` would write, the manager writing through the model, and `set`
//! refusing a link another unique key of the through model rejects.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::Model as _;
use rustango::migrate::{detect_changes, render_changes_split_with_dialect, SchemaSnapshot};
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "tr_tag", app = "tr")]
pub struct TrTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub name: String,
}

/// A `Uuid`-keyed target: SQLite binds no `Uuid` list as one value, so a
/// long list of them must be split.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tr_badge", app = "tr")]
pub struct TrBadge {
    #[rustango(primary_key)]
    pub id: uuid::Uuid,
}

/// `tags` through a plain through model, `picks` through a stricter one,
/// `badges` through an auto-created junction.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "tr_post",
    app = "tr",
    m2m(name = "tags", to = "tr_tag", through = TrPostTag, src = "post_id", dst = "tag_id"),
    m2m(name = "picks", to = "tr_tag", through = TrPick, src = "post_id", dst = "tag_id"),
    m2m(name = "badges", to = "tr_badge", through = "tr_post_badge", src = "post_id", dst = "badge_id"),
    m2m(name = "loose", to = "tr_tag", through = TrLoose, src = "post_id", dst = "tag_id")
)]
pub struct TrPost {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tr_post_tag", app = "tr", unique_together = "post_id, tag_id")]
pub struct TrPostTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "tr_post", on = "id", on_delete = "cascade")]
    pub post_id: i64,
    #[rustango(fk = "tr_tag", on = "id", on_delete = "cascade")]
    pub tag_id: i64,
    #[rustango(max_length = 20, default = "'member'")]
    pub role: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}

/// One `role` per post as well: a second link with the default role is refused.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "tr_pick",
    app = "tr",
    unique_together = "post_id, tag_id",
    unique_together = "post_id, role"
)]
pub struct TrPick {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "tr_post", on = "id", on_delete = "cascade")]
    pub post_id: i64,
    #[rustango(fk = "tr_tag", on = "id", on_delete = "cascade")]
    pub tag_id: i64,
    #[rustango(max_length = 20, default = "'member'")]
    pub role: String,
}

/// Its FK constraints are not created (as on a table made outside
/// migrations): on MySQL a concurrent `add` then takes no lock `set` waits on.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tr_loose", app = "tr", unique_together = "post_id, tag_id")]
pub struct TrLoose {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "tr_post", on = "id", on_delete = "cascade")]
    pub post_id: i64,
    #[rustango(fk = "tr_tag", on = "id", on_delete = "cascade")]
    pub tag_id: i64,
}

/// Engine v1's DDL for the four models, from an empty snapshot.
async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    for t in [
        "tr_loose",
        "tr_post_badge",
        "tr_pick",
        "tr_post_tag",
        "tr_post",
        "tr_tag",
        "tr_badge",
    ] {
        drop_table(pool, t).await;
    }
    let models = SchemaSnapshot::from_models(&[
        TrTag::SCHEMA,
        TrPost::SCHEMA,
        TrPostTag::SCHEMA,
        TrPick::SCHEMA,
        TrBadge::SCHEMA,
        TrLoose::SCHEMA,
    ]);
    let auto: Vec<&str> = models
        .m2m_tables
        .iter()
        .map(|m| m.through.as_str())
        .collect();
    assert_eq!(auto, ["tr_post_badge"], "through models own their tables");
    let changes = detect_changes(&SchemaSnapshot::default(), &models);
    let batch = render_changes_split_with_dialect(&changes, &models, pool.dialect()).unwrap();
    // `tr_loose`'s FK constraints come last, as ALTERs: leave them out.
    let enforced = batch
        .deferred_fks
        .iter()
        .filter(|s| !s.contains("tr_loose"));
    for sql in batch.immediate.iter().chain(enforced) {
        rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

async fn post_and_tags(pool: &Pool, n: usize) -> (TrPost, Vec<i64>) {
    let mut post = TrPost {
        id: Auto::default(),
        title: "p".into(),
    };
    post.insert(pool).await.unwrap();
    let mut tags = Vec::new();
    for i in 0..n {
        let mut tag = TrTag {
            id: Auto::default(),
            name: format!("t{i}"),
        };
        tag.insert(pool).await.unwrap();
        tags.push(*tag.id.get().unwrap());
    }
    (post, tags)
}

async fn links(pool: &Pool) -> Vec<TrPostTag> {
    let mut r = TrPostTag::objects().fetch(pool).await.unwrap();
    r.sort_by_key(|l| l.tag_id);
    r
}

/// The model and the manager both write the table; `add` fills defaults and
/// stamps, stores a link once; `set` keeps a kept link's row.
async fn through_model_round_trip(pool: &Pool) {
    let (post, tags) = post_and_tags(pool, 3).await;
    let pid = *post.id.get().unwrap();
    let mut link = TrPostTag {
        id: Auto::default(),
        post_id: pid,
        tag_id: tags[0],
        role: "owner".into(),
        created_at: Auto::default(),
    };
    link.insert(pool).await.unwrap();
    let kept = *link.id.get().unwrap();
    post.tags_m2m().add(tags[1], pool).await.unwrap();
    post.tags_m2m().add(tags[1], pool).await.unwrap();
    let got = links(pool).await;
    assert_eq!(got.len(), 2, "a second add stores nothing");
    assert_eq!(got[1].role, "member");
    assert!(got[1].created_at.get().is_some());
    post.tags_m2m()
        .set(&[tags[0], tags[2]], pool)
        .await
        .unwrap();
    let got = links(pool).await;
    assert_eq!(
        got.iter().map(|l| l.tag_id).collect::<Vec<_>>(),
        [tags[0], tags[2]]
    );
    assert_eq!(*got[0].id.get().unwrap(), kept, "a kept link keeps its row");
    assert_eq!(got[0].role, "owner");
}

/// A link the through model's other unique key refuses is an error from
/// `set`, as from `add`, never silently left out.
async fn set_refuses_what_another_key_rejects(pool: &Pool) {
    let (post, tags) = post_and_tags(pool, 2).await;
    let e = post.picks_m2m().set(&[tags[0], tags[1]], pool).await;
    assert!(e.is_err(), "the second default role clashes: {e:?}");
    let left: Vec<i64> = post.picks_m2m().all(pool).await.unwrap();
    assert!(left.is_empty(), "the failed set wrote nothing: {left:?}");
    post.picks_m2m().set(&[tags[0]], pool).await.unwrap();
    assert!(post.picks_m2m().add(tags[1], pool).await.is_err());
}

/// Removing more links than one statement can bind splits the DELETE; the
/// owner filter stays on every part.
async fn set_removes_past_the_bind_limit(pool: &Pool) {
    use rustango::core::{BulkInsertQuery, SqlValue};
    let (post, _) = post_and_tags(pool, 0).await;
    let (other, _) = post_and_tags(pool, 0).await;
    // Past SQLite's 32766 binds per statement.
    let ids: Vec<uuid::Uuid> = (0..33_000).map(|_| uuid::Uuid::now_v7()).collect();
    let rows = ids.iter().map(|u| vec![SqlValue::Uuid(*u)]).collect();
    rustango::sql::bulk_insert_pool(
        &BulkInsertQuery::new(TrBadge::SCHEMA, vec!["id"], rows),
        pool,
    )
    .await
    .unwrap();
    other.badges_m2m().set(&ids[..2], pool).await.unwrap();
    post.badges_m2m().set(&ids, pool).await.unwrap();
    post.badges_m2m().set(&ids[1..2], pool).await.unwrap();
    let kept: Vec<uuid::Uuid> = post.badges_m2m().all(pool).await.unwrap();
    assert_eq!(kept, ids[1..2]);
    let mut theirs: Vec<uuid::Uuid> = other.badges_m2m().all(pool).await.unwrap();
    theirs.sort_unstable();
    assert_eq!(theirs, ids[..2], "another post keeps its links");
}

/// A link a concurrent `add` commits while `set` inserts it is skipped, not
/// refused: on MySQL the re-check must read past the snapshot `set` took.
async fn set_skips_a_link_a_concurrent_add_commits(pool: &Pool) {
    let (post, tags) = post_and_tags(pool, 1).await;
    let tag = tags[0];
    let (held, is_held) = tokio::sync::oneshot::channel();
    let (go, wait_go) = tokio::sync::oneshot::channel::<()>();
    let adder = {
        let (pool, post) = (pool.clone(), post.clone());
        tokio::spawn(async move {
            rustango::sql::atomic(&pool.clone(), move |_| {
                Box::pin(async move {
                    post.loose_m2m().add(tag, &pool).await?;
                    held.send(()).unwrap();
                    wait_go.await.unwrap();
                    Ok::<_, rustango::sql::ExecError>(())
                })
            })
            .await
        })
    };
    is_held.await.unwrap();
    // `set` reads the links, then waits on the add's uncommitted row.
    let setter = {
        let (pool, post) = (pool.clone(), post.clone());
        tokio::spawn(async move { post.loose_m2m().set(&[tag], &pool).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    go.send(()).unwrap();
    adder.await.unwrap().unwrap();
    setter.await.unwrap().unwrap();
    let got: Vec<i64> = post.loose_m2m().all(pool).await.unwrap();
    assert_eq!(got, [tag]);
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        set_skips_a_link_a_concurrent_add_commits,
        through_model_round_trip,
        set_refuses_what_another_key_rejects,
        set_removes_past_the_bind_limit,
    ],
}
