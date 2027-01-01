//! `ModelAdmin.list_select_related`. Tests the
//! per-model opt-out of the auto-JOIN policy and the explicit
//! whitelist form.

#![cfg(all(feature = "sqlite", feature = "admin", feature = "tenancy"))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::core::{ListSelectRelated, Model as _};
use rustango::sql::{ForeignKey, Pool};
use rustango::testkit::matrix::fresh_table;
use rustango::{sql, Auto, Model};
use tower::ServiceExt;

// Plain target table the parent FK points at.
#[derive(Model, Debug, Clone)]
#[rustango(table = "lsr_author", display = "name")]
#[allow(dead_code)]
pub struct LsrAuthor {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 200)]
    name: String,
}

// Default — no `list_select_related` attr → ListSelectRelated::All.
#[derive(Model, Debug, Clone)]
#[rustango(table = "lsr_default_post", admin(list_display = "title,author_id"))]
#[allow(dead_code)]
pub struct LsrDefaultPost {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 200)]
    title: String,
    author_id: ForeignKey<LsrAuthor, i64>,
}

// Opt-out — `list_select_related = "none"` skips the auto-JOIN.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "lsr_off_post",
    admin(list_display = "title,author_id", list_select_related = "none")
)]
#[allow(dead_code)]
pub struct LsrOffPost {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 200)]
    title: String,
    author_id: ForeignKey<LsrAuthor, i64>,
}

// Whitelist — only join the named FK fields.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "lsr_only_post",
    admin(list_display = "title,author_id", list_select_related = "author_id")
)]
#[allow(dead_code)]
pub struct LsrOnlyPost {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 200)]
    title: String,
    author_id: ForeignKey<LsrAuthor, i64>,
}

// Its FK is named like its own table.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "lsr_node",
    display = "name",
    admin(list_display = "name,lsr_node")
)]
#[allow(dead_code)]
pub struct LsrNode {
    #[rustango(primary_key)]
    id: i64,
    #[rustango(max_length = 200)]
    name: String,
    lsr_node: Option<ForeignKey<LsrNode>>,
}

/// The list shows the target's label and sorts by it, not by the row's own
/// name or the stored key.
#[tokio::test]
async fn an_fk_named_like_its_own_table_shows_and_sorts_by_its_label() {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    fresh_table::<LsrNode>(&pool).await;
    for (id, name, up) in [
        (1, "zoe", None),
        (2, "amy", None),
        (3, "bob", Some(1)),
        (4, "cid", Some(2)),
    ] {
        let (name, lsr_node) = (name.into(), up.map(ForeignKey::new));
        let node = LsrNode { id, name, lsr_node };
        node.insert(&pool).await.expect("node");
    }
    // `bob` is under `zoe` (key 1), `cid` under `amy` (key 2).
    for (sort, want) in [("lsr_node", ["cid", "bob"]), ("-lsr_node", ["bob", "cid"])] {
        let body = body_of(pool.clone(), &format!("/lsr_node?sort={sort}")).await;
        let cells = cells(&body);
        let rows: Vec<_> = cells.chunks(2).collect();
        assert_eq!(rows.len(), 4, "{body}");
        let linked = rows
            .iter()
            .filter(|r| ["bob", "cid"].iter().any(|n| r[0].contains(n)));
        for (row, name) in linked.zip(want) {
            let up = if name == "bob" { "zoe" } else { "amy" };
            assert!(
                row[0].contains(name) && row[1].contains(up),
                "{sort}: {row:?}"
            );
        }
    }
}

#[test]
fn default_resolves_to_all() {
    let cfg = LsrDefaultPost::SCHEMA.admin.expect("admin attr set");
    assert_eq!(cfg.list_select_related, ListSelectRelated::All);
}

#[test]
fn none_string_resolves_to_none_variant() {
    let cfg = LsrOffPost::SCHEMA.admin.expect("admin attr set");
    assert_eq!(cfg.list_select_related, ListSelectRelated::None);
}

#[test]
fn csv_string_resolves_to_only_variant() {
    let cfg = LsrOnlyPost::SCHEMA.admin.expect("admin attr set");
    match cfg.list_select_related {
        ListSelectRelated::Only(names) => assert_eq!(names, &["author_id"]),
        other => panic!("expected Only(..), got {other:?}"),
    }
}

async fn build_pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    for ddl in [
        r#"CREATE TABLE IF NOT EXISTS "lsr_author" (
            "id"   INTEGER PRIMARY KEY AUTOINCREMENT,
            "name" TEXT NOT NULL
        )"#,
        r#"CREATE TABLE IF NOT EXISTS "lsr_default_post" (
            "id"        INTEGER PRIMARY KEY AUTOINCREMENT,
            "title"     TEXT NOT NULL,
            "author_id" INTEGER NOT NULL REFERENCES "lsr_author"("id")
        )"#,
        r#"CREATE TABLE IF NOT EXISTS "lsr_off_post" (
            "id"        INTEGER PRIMARY KEY AUTOINCREMENT,
            "title"     TEXT NOT NULL,
            "author_id" INTEGER NOT NULL REFERENCES "lsr_author"("id")
        )"#,
    ] {
        sql::raw_execute_pool(ddl, Vec::new(), &pool)
            .await
            .expect("create");
    }
    // Seed one author + one post in each table; author's name should
    // appear in the JOIN-on cells but NOT when joins are off.
    sql::raw_execute_pool(
        r#"INSERT INTO "lsr_author" ("id", "name") VALUES (7, 'Asimov')"#,
        Vec::new(),
        &pool,
    )
    .await
    .expect("seed author");
    for table in ["lsr_default_post", "lsr_off_post"] {
        let sql = format!(r#"INSERT INTO "{table}" ("title", "author_id") VALUES ('Hello', 7)"#);
        sql::raw_execute_pool(&sql, Vec::new(), &pool)
            .await
            .expect("seed");
    }
    pool
}

fn build_app(pool: Pool) -> axum::Router {
    rustango::admin::Builder::new(pool).admin_prefix("").build()
}

async fn body_of(pool: Pool, uri: &str) -> String {
    let app = build_app(pool);
    let resp = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The HTML of every data cell of the list, row by row.
fn cells(body: &str) -> Vec<&str> {
    body.split("<td data-label=")
        .skip(1)
        .filter_map(|td| td.split_once('>')?.1.split_once("</td>"))
        .map(|(cell, _)| cell)
        .collect()
}

#[tokio::test]
async fn default_renders_joined_display_value() {
    let pool = build_pool().await;
    let body = body_of(pool, "/lsr_default_post").await;
    // Default joins → cell shows "Asimov" (the target's display field).
    assert!(
        body.contains("Asimov"),
        "default mode should render joined display value: {body}"
    );
}

#[tokio::test]
async fn none_renders_raw_pk() {
    let pool = build_pool().await;
    let body = body_of(pool, "/lsr_off_post").await;
    // Opt-out → no JOIN, the cell shows the raw author_id, not "Asimov".
    assert_eq!(cells(&body), ["Hello", "7"], "{body}");
    assert!(
        !body.contains("Asimov"),
        "list_select_related=none should NOT render joined display value: {body}"
    );
}
