//! Media listings return a page and tagging costs a fixed number of
//! queries, on every backend (#1570).

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "media",
    feature = "testkit",
    feature = "admin"
))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::core::{BulkInsertQuery, Model as _, SqlValue};
use rustango::media::router::{media_router_with, MediaAction, MediaAuthorizer, MediaDecision};
use rustango::media::{
    Media, MediaCollection, MediaError, MediaManager, MediaTag, MediaTagLink, SaveOpts,
};
use rustango::sql::{bulk_insert_pool, raw_execute_pool, Auto, Pool};
use rustango::storage::{InMemoryStorage, StorageRegistry};
use rustango::test_assertions::QueryCounter;
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::{by_dialect, tri_dialect_test};
use tower::ServiceExt as _;

async fn setup(pool: &Pool) {
    drop_table(pool, "rustango_media_tag_links").await;
    fresh_table::<MediaTag>(pool).await;
    fresh_table::<MediaTagLink>(pool).await;
    fresh_table::<Media>(pool).await;
    fresh_table::<MediaCollection>(pool).await;
}

fn manager(pool: &Pool) -> MediaManager {
    let registry = StorageRegistry::new()
        .set("default", Arc::new(InMemoryStorage::new()))
        .with_default("default");
    MediaManager::new(pool.clone(), registry)
}

struct AllowAll;

#[async_trait::async_trait]
impl MediaAuthorizer for AllowAll {
    async fn authorize(&self, _: &axum::http::request::Parts, _: MediaAction) -> MediaDecision {
        MediaDecision::Allow
    }
}

/// `GET uri` through a permissive router: rows in the JSON array, queries run.
async fn get_rows(mgr: &MediaManager, uri: &str) -> (Vec<serde_json::Value>, usize) {
    let app = media_router_with(mgr.clone(), AllowAll);
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let (resp, queries) = QueryCounter::scope(async {
        let resp = app.oneshot(req).await.expect("router answers");
        (resp, QueryCounter::current())
    })
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    (rows, queries)
}

/// `n` rows of `(name, slug, parent_id, description)`, slugs `{prefix}{i:05}`.
async fn seed_collections(pool: &Pool, prefix: &str, n: usize, parent: Option<i64>) {
    let rows = (0..n)
        .map(|i| {
            let slug = format!("{prefix}{i:05}");
            vec![
                SqlValue::String(slug.clone()),
                SqlValue::String(slug),
                parent.map_or(SqlValue::Null, SqlValue::I64),
                SqlValue::String(String::new()),
            ]
        })
        .collect();
    let q = BulkInsertQuery::new(
        MediaCollection::SCHEMA,
        vec!["name", "slug", "parent_id", "description"],
        rows,
    );
    bulk_insert_pool(pool, &q).await.expect("seed collections");
}

async fn seed_media(mgr: &MediaManager, collection_id: Option<i64>) -> i64 {
    let m = mgr
        .save_bytes(SaveOpts {
            disk: "default".into(),
            key_prefix: "t/".into(),
            bytes: b"x".to_vec(),
            mime: "text/plain".into(),
            original_filename: "x.txt".into(),
            uploaded_by_id: None,
            collection_id,
            metadata: serde_json::json!({}),
        })
        .await
        .expect("seed media");
    let Auto::Set(id) = m.id else { panic!("no id") };
    id
}

fn ids(rows: &[Media]) -> Vec<i64> {
    rows.iter()
        .map(|m| match m.id {
            Auto::Set(v) => v,
            Auto::Unset => panic!("no id"),
        })
        .collect()
}

/// `list_collections` stays unbounded; the route and `_paged` return a page.
async fn collections_are_paged(pool: &Pool) {
    let mgr = manager(pool);
    seed_collections(pool, "c", 1001, None).await;

    #[allow(deprecated)]
    let all = mgr.list_collections().await.expect("list");
    assert_eq!(all.len(), 1001, "list_collections is unbounded in 0.60.x");
    let (page, queries) = QueryCounter::scope(async {
        let page = mgr.list_collections_paged(50, 1000).await.expect("page");
        (page, QueryCounter::current())
    })
    .await;
    assert_eq!((page.len(), queries), (1, 1), "rows, queries");
    let wide = mgr.list_collections_paged(5000, 0).await.expect("wide");
    assert_eq!(wide.len(), 1000, "clamped to 1000");

    let (rows, queries) = get_rows(&mgr, "/collections").await;
    assert_eq!((rows.len(), queries), (1000, 1), "default page, queries");
    let (rows, _) = get_rows(&mgr, "/collections?limit=2&offset=1").await;
    let slugs: Vec<&str> = rows.iter().map(|r| r["slug"].as_str().unwrap()).collect();
    assert_eq!(slugs, ["c00001", "c00002"]);
}

/// `GET /tags` reads one page of tags by slug, in one query.
async fn tags_are_paged(pool: &Pool) {
    let mgr = manager(pool);
    let rows = (0..1001)
        .map(|i| {
            let slug = format!("t{i:05}");
            vec![SqlValue::String(slug.clone()), SqlValue::String(slug)]
        })
        .collect();
    let q = BulkInsertQuery::new(MediaTag::SCHEMA, vec!["name", "slug"], rows);
    bulk_insert_pool(pool, &q).await.expect("seed tags");

    let (rows, queries) = get_rows(&mgr, "/tags").await;
    assert_eq!((rows.len(), queries), (1000, 1), "default page, queries");
    let (rows, _) = get_rows(&mgr, "/tags?limit=2&offset=1").await;
    let slugs: Vec<&str> = rows.iter().map(|r| r["slug"].as_str().unwrap()).collect();
    assert_eq!(slugs, ["t00001", "t00002"]);
}

/// `set_tags` / `tag` cost a fixed number of queries, not one per slug.
async fn tagging_is_batched(pool: &Pool) {
    let mgr = manager(pool);
    let media = seed_media(&mgr, None).await;
    let first: Vec<String> = (0..50).map(|i| format!("s{i:02}")).collect();
    let first: Vec<&str> = first.iter().map(String::as_str).collect();

    // Find, insert the missing, find again; then lock, delete + insert links.
    let queries = QueryCounter::scope(async {
        mgr.set_tags(media, &first).await.expect("set_tags");
        QueryCounter::current()
    })
    .await;
    assert_eq!(queries, 6, "set_tags with 50 new slugs");
    assert_eq!(mgr.tags_for(media).await.unwrap().len(), 50);

    // 25 known + 25 new; a repeat slug is one tag.
    let more: Vec<String> = (25..75).map(|i| format!("s{i:02}")).collect();
    let mut more: Vec<&str> = more.iter().map(String::as_str).collect();
    more.push("s30");
    let queries = QueryCounter::scope(async {
        mgr.tag(media, &more).await.expect("tag");
        QueryCounter::current()
    })
    .await;
    assert_eq!(queries, 4, "tag with 25 new slugs");
    assert_eq!(mgr.tags_for(media).await.unwrap().len(), 75);

    // Every tag known: one find, one link insert.
    let queries = QueryCounter::scope(async {
        mgr.tag(media, &more).await.expect("re-tag");
        QueryCounter::current()
    })
    .await;
    assert_eq!(queries, 2, "tag with no new slugs");
    assert_eq!(mgr.tags_for(media).await.unwrap().len(), 75);

    let too_many: Vec<String> = (0..1001).map(|i| format!("x{i}")).collect();
    let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
    let r = mgr.set_tags(media, &too_many).await;
    assert!(matches!(r, Err(MediaError::Other(_))), "{r:?}");
    assert_eq!(
        mgr.tags_for(media).await.unwrap().len(),
        75,
        "a refused set changes nothing"
    );
}

/// Two new slugs that MySQL's collation treats as one.
async fn case_variants_resolve(pool: &Pool) {
    let mgr = manager(pool);
    let media = seed_media(&mgr, None).await;
    mgr.set_tags(media, &["Mixed", "mixed"])
        .await
        .expect("set_tags");
    let expected = by_dialect! { pool,
        postgres => 2, because "slugs compare case-sensitively",
        mysql    => 1, because "the default collation is case-insensitive",
        sqlite   => 2, because "slugs compare case-sensitively",
    };
    assert_eq!(
        mgr.tags_for(media).await.unwrap().len(),
        expected.value,
        "{}",
        expected.why
    );
}

/// Concurrent `set_tags` creating overlapping new tags both succeed.
async fn parallel_set_tags_overlap(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return; // One writer at a time.
    }
    let mgr = manager(pool);
    for round in 0..20 {
        let (a, b) = (seed_media(&mgr, None).await, seed_media(&mgr, None).await);
        let left: Vec<String> = (0..40).map(|i| format!("p{round}-{i:02}")).collect();
        let right: Vec<String> = (20..60).map(|i| format!("p{round}-{i:02}")).collect();
        let left: Vec<&str> = left.iter().map(String::as_str).collect();
        let right: Vec<&str> = right.iter().map(String::as_str).collect();
        let (ra, rb) = tokio::join!(mgr.set_tags(a, &left), mgr.set_tags(b, &right));
        ra.expect("left set_tags");
        rb.expect("right set_tags");
        assert_eq!(mgr.tags_for(a).await.unwrap().len(), 40);
        assert_eq!(mgr.tags_for(b).await.unwrap().len(), 40);
    }
}

/// Two `set_tags` racing on one media row: the result is one of them.
async fn racing_set_tags_keep_one(pool: &Pool) {
    let mgr = manager(pool);
    let media = seed_media(&mgr, None).await;
    for round in 0..40 {
        mgr.set_tags(media, &["old"]).await.expect("reset");
        let barrier = tokio::sync::Barrier::new(2);
        let run = |slugs: &'static [&'static str]| {
            let (barrier, mgr) = (&barrier, &mgr);
            async move {
                barrier.wait().await;
                mgr.set_tags(media, slugs).await
            }
        };
        let (a, b) = tokio::join!(run(&["a1", "a2"]), run(&["b1", "b2"]));
        a.unwrap_or_else(|e| panic!("round {round}: first: {e}"));
        b.unwrap_or_else(|e| panic!("round {round}: second: {e}"));
        let got: Vec<String> = mgr
            .tags_for(media)
            .await
            .expect("tags")
            .into_iter()
            .map(|t| t.slug)
            .collect();
        assert!(
            got == ["a1", "a2"] || got == ["b1", "b2"],
            "round {round}: {got:?}"
        );
    }
}

/// `popular_tags` runs through the executor and counts live media only.
async fn popular_tags_are_counted(pool: &Pool) {
    let mgr = manager(pool);
    let (a, b, c) = (
        seed_media(&mgr, None).await,
        seed_media(&mgr, None).await,
        seed_media(&mgr, None).await,
    );
    mgr.tag(a, &["hot", "warm"]).await.expect("tag a");
    mgr.tag(b, &["hot", "warm"]).await.expect("tag b");
    mgr.tag(c, &["hot", "cold"]).await.expect("tag c");
    mgr.set_tags(a, &["hot", "warm", "unused"])
        .await
        .expect("set a");
    mgr.set_tags(a, &["hot", "warm"]).await.expect("reset a");
    let gone = mgr.get(c).await.expect("get").expect("row");
    mgr.delete(&gone).await.expect("soft delete c");

    let (top, queries) = QueryCounter::scope(async {
        let top = mgr.popular_tags(10).await.expect("popular_tags");
        (top, QueryCounter::current())
    })
    .await;
    let got: Vec<(String, i64)> = top.into_iter().map(|(t, n)| (t.slug, n)).collect();
    let want = [("hot", 2), ("warm", 2), ("cold", 0), ("unused", 0)];
    let want: Vec<(String, i64)> = want.iter().map(|(s, n)| ((*s).to_owned(), *n)).collect();
    assert_eq!((got, queries), (want, 2), "tags, queries");
    let first: Vec<String> = mgr
        .popular_tags(1)
        .await
        .expect("limit 1")
        .into_iter()
        .map(|(t, _)| t.slug)
        .collect();
    assert_eq!(first, ["hot"]);
}

/// A subtree wider than the bind cap still lists one correct page.
async fn recursive_listing_spans_bind_cap(pool: &Pool) {
    let mgr = manager(pool);
    let root = mgr
        .create_collection("root", "root", None, "")
        .await
        .expect("root");
    let Auto::Set(root) = root.id else {
        panic!("no id")
    };
    let n = pool.dialect().max_bind_params();
    seed_collections(pool, "w", n, Some(root)).await;
    if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        // Unanalyzed, PG walks the tree with a nested loop: ~40s, not ~40ms.
        raw_execute_pool(pool, "ANALYZE rustango_media_collections", vec![])
            .await
            .expect("analyze");
    }
    let last = mgr
        .get_collection_by_slug(&format!("w{:05}", n - 1))
        .await
        .unwrap()
        .expect("last child");
    let Auto::Set(last) = last.id else {
        panic!("no id")
    };

    let older = seed_media(&mgr, Some(root)).await;
    let newer = seed_media(&mgr, Some(last)).await;

    // n + 1 ids: the descendant walk, then two `IN` lists.
    let (first, queries) = QueryCounter::scope(async {
        let rows = mgr
            .list_in_collection_paged(root, true, 1, 0)
            .await
            .expect("page 1");
        (rows, QueryCounter::current())
    })
    .await;
    assert_eq!((ids(&first), queries), (vec![newer], 3), "rows, queries");
    let second = mgr
        .list_in_collection_paged(root, true, 1, 1)
        .await
        .expect("page 2");
    assert_eq!(ids(&second), vec![older]);
    let both = mgr.list_in_collection(root, true).await.expect("all");
    assert_eq!(ids(&both), vec![newer, older]);

    // Each chunk would load offset + limit rows, so a wide offset is refused.
    let edge = mgr.list_in_collection_paged(root, true, 1, 10_000).await;
    assert!(edge.expect("offset at the cap").is_empty());
    let r = mgr.list_in_collection_paged(root, true, 1, 10_001).await;
    assert!(matches!(r, Err(MediaError::Other(_))), "{r:?}");
    let uri = format!("/collections/{root}/contents?recursive=true&limit=1&offset=10001");
    let app = media_router_with(mgr.clone(), AllowAll);
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// A subtree past `with_max_subtree` is a 400; at the cap it lists.
async fn recursive_listing_past_the_subtree_cap(pool: &Pool) {
    let mgr = manager(pool);
    let root = mgr
        .create_collection("root", "root", None, "")
        .await
        .expect("root");
    let Auto::Set(root) = root.id else {
        panic!("no id")
    };
    seed_collections(pool, "s", 2, Some(root)).await;
    let at_cap = mgr.clone().with_max_subtree(3);
    assert!(at_cap.list_in_collection(root, true).await.is_ok());
    let over = mgr.with_max_subtree(2);
    let r = over.list_in_collection(root, true).await;
    assert!(matches!(r, Err(MediaError::Other(_))), "{r:?}");
    let uri = format!("/collections/{root}/contents?recursive=true");
    let app = media_router_with(over, AllowAll);
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// A table made before the `parent_id` index (never migrated) still
/// lists its subtree; MariaDB's walk hints that index by name.
async fn recursive_listing_without_the_parent_index(pool: &Pool) {
    let mgr = manager(pool);
    let root = mgr
        .create_collection("root", "root", None, "")
        .await
        .expect("root");
    let Auto::Set(root) = root.id else {
        panic!("no id")
    };
    let child = mgr
        .create_collection("child", "child", Some(root), "")
        .await
        .expect("child");
    let Auto::Set(child) = child.id else {
        panic!("no id")
    };
    let index = MediaCollection::SCHEMA
        .indexes
        .iter()
        .find(|i| i.columns == ["parent_id"])
        .expect("parent_id is indexed")
        .name;
    let d = pool.dialect();
    // MySQL names an index within its table; PG and SQLite name it alone.
    let mut drop = format!("DROP INDEX {}", d.quote_ident(index));
    if d.kind() == rustango::sql::DialectKind::Mysql {
        drop.push_str(&format!(
            " ON {}",
            d.quote_ident(MediaCollection::SCHEMA.table)
        ));
    }
    raw_execute_pool(pool, &drop, vec![])
        .await
        .expect("drop index");
    let media = seed_media(&mgr, Some(child)).await;
    let rows = mgr
        .list_in_collection(root, true)
        .await
        .expect("listing without the index");
    assert_eq!(ids(&rows), vec![media]);
}

/// A NUL byte in a media JSON body is a 400; nothing is created.
async fn a_nul_byte_in_a_media_body_is_400(pool: &Pool) {
    let mgr = manager(pool);
    for (uri, body) in [
        ("/collections", r#"{"name":"a\u0000b","slug":"ab"}"#),
        (
            "/collections",
            r#"{"name":"ab","slug":"ab","description":"a\u0000b"}"#,
        ),
        ("/tags", r#"{"slug":"a\u0000b"}"#),
        (
            "/uploads/begin",
            r#"{"disk":"default","mime":"text/plain","original_filename":"a\u0000b","size_bytes":1}"#,
        ),
    ] {
        let app = media_router_with(mgr.clone(), AllowAll);
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.expect("router answers");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri} {body}");
    }
    assert_eq!(
        get_rows(&mgr, "/collections").await.0.len(),
        0,
        "a collection was made"
    );
    assert_eq!(get_rows(&mgr, "/tags").await.0.len(), 0, "a tag was made");
}

/// A NUL byte in a media path segment is a 400, not a driver error.
async fn a_nul_byte_in_a_media_path_is_400(pool: &Pool) {
    let mgr = manager(pool);
    let mut wrong = Vec::new();
    for (method, uri) in [
        ("DELETE", "/media/1/tags/a%00b"),
        ("GET", "/tags/a%00b/media"),
    ] {
        let app = media_router_with(mgr.clone(), AllowAll);
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let status = app.oneshot(req).await.expect("router answers").status();
        if status != StatusCode::BAD_REQUEST {
            wrong.push(format!("{method} {uri}: {status}"));
        }
    }
    assert!(wrong.is_empty(), "not refused: {wrong:?}");
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        collections_are_paged,
        a_nul_byte_in_a_media_body_is_400,
        a_nul_byte_in_a_media_path_is_400,
        tags_are_paged,
        tagging_is_batched,
        case_variants_resolve,
        parallel_set_tags_overlap,
        racing_set_tags_keep_one,
        recursive_listing_spans_bind_cap,
        recursive_listing_without_the_parent_index,
        recursive_listing_past_the_subtree_cap,
        popular_tags_are_counted,
    ]
);
