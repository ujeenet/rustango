//! A ViewSet loads a serializer's `nested` and `many` fields with
//! `select_related` / `prefetch_related` in a fixed number of queries, keeps
//! related rows inside their scopes, and renders for the caller. A
//! `requires_perm` field is also refused on write without the codename.
//! Under tenant dispatch (Postgres schema mode, MySQL database mode) each
//! host loads only its own tenant's rows and grants.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "serializer"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::{body, Extension, Router};
use chrono::{DateTime, Utc};
use rustango::api::serializer::SerializerContext;
use rustango::api::viewset::ViewSet;
use rustango::auth::permissions::Grantor;
use rustango::auth::{permissions, AuthenticatedUser, UserId};
use rustango::core::tenant::Org;
use rustango::core::{Filter, Model as _, Op, SqlValue};
use rustango::query::QuerySet;
use rustango::sql::{Auto, FetcherPool as _, ForeignKey, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::assertions::QueryCounter;
use rustango::{testkit, tri_dialect_test};
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt as _;

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vrel_country")]
pub struct Country {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 64)]
    pub name: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(
    table = "vrel_author",
    reverse_has(name = "posts", child = "Post", child_fk_column = "author_id")
)]
pub struct Author {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 64)]
    pub name: String,
    pub country: ForeignKey<Country>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vrel_tag")]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub name: String,
    pub secret: bool,
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(
    table = "vrel_post",
    m2m(
        name = "tags",
        to = "vrel_tag",
        through = PostTag,
        src = "post_id",
        dst = "tag_id"
    ),
    reverse_has(name = "comments", child = "Comment", child_fk_column = "post_id")
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 64)]
    pub title: String,
    pub author: ForeignKey<Author>,
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vrel_post_tag", unique_together = "post_id, tag_id")]
pub struct PostTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "vrel_post", on = "id", on_delete = "cascade")]
    pub post_id: i64,
    #[rustango(fk = "vrel_tag", on = "id", on_delete = "cascade")]
    pub tag_id: i64,
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vrel_comment")]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(fk = "vrel_post", on = "id")]
    pub post_id: i64,
    #[rustango(max_length = 64)]
    pub body: String,
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vrel_memo")]
pub struct Memo {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub body: String,
    #[rustango(default = "false")]
    pub pinned: bool,
}

/// Secret tags show only to a request carrying `x-see-secret`.
fn tag_scope(parts: &axum::http::request::Parts) -> Vec<Filter> {
    if parts.headers.contains_key("x-see-secret") {
        Vec::new()
    } else {
        vec![Filter::new("secret", Op::Eq, SqlValue::Bool(false))]
    }
}
rustango::register_queryset_scope!("vrel_tag", tag_scope);

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Country)]
pub struct CountryOut {
    pub name: String,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Author)]
pub struct AuthorOut {
    pub id: i64,
    pub name: String,
    #[serializer(nested)]
    pub country: CountryOut,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Tag)]
pub struct TagOut {
    pub id: i64,
    pub name: String,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Comment)]
pub struct CommentOut {
    pub id: i64,
    pub body: String,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Post)]
pub struct PostOut {
    pub id: i64,
    pub title: String,
    #[serializer(nested)]
    pub author: AuthorOut,
    #[serializer(many = TagOut)]
    pub tags: Vec<TagOut>,
    #[serializer(many = CommentOut)]
    pub comments: Vec<CommentOut>,
    #[serializer(method = "viewer", context)]
    pub viewer: i64,
    #[serializer(source = "title", requires_perm = "vrel_post.audit")]
    pub audit_title: String,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Author)]
pub struct AuthorStrict {
    pub name: String,
    #[serializer(nested(strict))]
    pub country: CountryOut,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Post)]
pub struct PostStrict {
    #[serializer(read_only)]
    pub id: i64,
    pub title: String,
    #[serializer(nested(strict))]
    pub author: AuthorStrict,
}

/// An author with their posts, whose strict `author` a prefetch never loads.
#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Author)]
pub struct AuthorPosts {
    pub id: i64,
    #[serializer(many = PostStrict)]
    pub posts: Vec<PostStrict>,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Memo)]
pub struct MemoIn {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub body: String,
    #[serializer(requires_perm = "vrel_memo.pin")]
    pub pinned: bool,
}

/// Its FK is named like its own table.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "vrel_node")]
pub struct Node {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 64)]
    pub name: String,
    pub vrel_node: Option<ForeignKey<Node>>,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Node)]
pub struct NodeBrief {
    pub name: String,
    #[serializer(nested)]
    pub vrel_node: Option<NodeTop>,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Node)]
pub struct NodeTop {
    pub name: String,
}

#[derive(rustango::Serializer, serde::Deserialize, Default, Debug)]
#[serializer(model = Node)]
pub struct NodeOut {
    pub id: i64,
    #[serializer(nested)]
    pub vrel_node: Option<NodeBrief>,
}

impl PostOut {
    fn viewer(_: &Post, ctx: &SerializerContext) -> i64 {
        ctx.user_id().map_or(0, rustango::core::UserId::get)
    }
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    drop_table(pool, Comment::SCHEMA.table).await;
    drop_table(pool, PostTag::SCHEMA.table).await;
    drop_table(pool, Post::SCHEMA.table).await;
    drop_table(pool, Author::SCHEMA.table).await;
    fresh_table::<Country>(pool).await;
    fresh_table::<Author>(pool).await;
    fresh_table::<Tag>(pool).await;
    fresh_table::<Post>(pool).await;
    fresh_table::<PostTag>(pool).await;
    fresh_table::<Comment>(pool).await;
    fresh_table::<Memo>(pool).await;
}

/// `posts` posts by authors 1, 3 and 2 in turn: 1 is live in live country
/// 1, 3 is live in deleted country 2, 2 is deleted. Each post has tags 1 and
/// 2 (2 is secret) and two comments.
async fn seed(pool: &Pool, posts: i64) {
    for (id, deleted) in [(1, false), (2, true)] {
        Country {
            id,
            name: format!("c{id}"),
            deleted_at: deleted.then(Utc::now),
        }
        .insert(pool)
        .await
        .expect("country");
    }
    for (id, deleted, country) in [(1, false, 1), (2, true, 1), (3, false, 2)] {
        Author {
            id,
            name: format!("a{id}"),
            country: ForeignKey::new(country),
            deleted_at: deleted.then(Utc::now),
        }
        .insert(pool)
        .await
        .expect("author");
    }
    for (id, secret) in [(1, false), (2, true)] {
        Tag {
            id,
            name: format!("t{id}"),
            secret,
        }
        .insert(pool)
        .await
        .expect("tag");
    }
    for id in 1..=posts {
        let author = [2, 1, 3][usize::try_from(id % 3).expect("small")];
        Post {
            id,
            title: format!("p{id}"),
            author: ForeignKey::new(author),
        }
        .insert(pool)
        .await
        .expect("post");
        for tag_id in [1, 2] {
            PostTag {
                id: Auto::default(),
                post_id: id,
                tag_id,
            }
            .insert(pool)
            .await
            .expect("link");
        }
        for n in 0..2 {
            Comment {
                id: id * 10 + n,
                post_id: id,
                body: format!("c{id}-{n}"),
            }
            .insert(pool)
            .await
            .expect("comment");
        }
    }
}

fn app(pool: &Pool) -> Router {
    ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
        .read_only()
        .ordering(&[("id", false)])
        .serializer::<PostOut>()
        .select_related(&["author__country"])
        .prefetch_related(&["tags", "comments"])
        .router("/posts", pool.clone())
}

async fn get(app: Router, uri: &str, header: Option<(&str, &str)>) -> (StatusCode, Value) {
    let mut req = Request::builder().uri(uri);
    if let Some((k, v)) = header {
        req = req.header(k, v);
    }
    let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn names(v: &Value) -> Vec<&str> {
    v.as_array()
        .map(|a| a.iter().filter_map(|t| t["name"].as_str()).collect())
        .unwrap_or_default()
}

/// The page's posts carry their author, tags and comments.
async fn nested_and_many_fields_fill(pool: &Pool) {
    seed(pool, 2).await;
    let (status, body) = get(app(pool), "/posts", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = &body["results"][0];
    assert_eq!(first["author"]["name"], "a1", "{body}");
    assert_eq!(first["author"]["country"]["name"], "c1", "{body}");
    assert_eq!(names(&first["tags"]), ["t1"], "{body}");
    let bodies: Vec<_> = first["comments"]
        .as_array()
        .expect("comments")
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect();
    assert_eq!(bodies, ["c1-0", "c1-1"], "{body}");
    let (status, one) = get(app(pool), "/posts/2", None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["author"]["name"], "a3");
    assert_eq!(names(&one["tags"]), ["t1"]);
}

/// A list takes the same queries for 3 rows as for 6: the page, its
/// count, and one per prefetched relation.
async fn a_list_takes_a_fixed_number_of_queries(pool: &Pool) {
    seed(pool, 6).await;
    let mut counts = Vec::new();
    for size in [3, 6] {
        let app = app(pool);
        let uri = format!("/posts?page_size={size}");
        let (n, (status, body)) = QueryCounter::scope(async {
            let res = get(app, &uri, None).await;
            (QueryCounter::current(), res)
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["results"].as_array().map(Vec::len), Some(size));
        counts.push(n);
    }
    assert_eq!(counts, [4, 4]);
}

/// A soft-deleted author or country is not nested, and a tag its queryset
/// scope hides is left out unless this request may see it.
async fn related_rows_stay_inside_their_scopes(pool: &Pool) {
    seed(pool, 3).await;
    let (status, body) = get(app(pool), "/posts", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = &body["results"][1];
    assert_eq!(second["author"]["name"], "a3", "{body}");
    assert_eq!(
        second["author"]["country"]["name"], "",
        "deleted country leaked: {body}"
    );
    let third = &body["results"][2];
    assert_eq!(third["id"], 3, "{body}");
    assert_eq!(third["author"]["name"], "", "deleted author leaked: {body}");
    assert_eq!(names(&third["tags"]), ["t1"], "{body}");
    let (_, one) = get(app(pool), "/posts/3", None).await;
    assert_eq!(one["author"]["name"], "", "{one}");
    let (_, body) = get(app(pool), "/posts", Some(("x-see-secret", "1"))).await;
    assert_eq!(names(&body["results"][0]["tags"]), ["t1", "t2"], "{body}");
}

/// The serializer sees the signed-in caller: a `context` method reads it,
/// and a `requires_perm` field shows only with the codename.
async fn the_serializer_renders_for_the_caller(pool: &Pool) {
    use rustango::auth::permissions::set_user_perm;
    seed(pool, 1).await;
    // The users table is shared with other suites on a live server.
    let name = format!("vrel-{}", Utc::now().timestamp_nanos_opt().unwrap_or(0));
    let mut u = testkit::user();
    u.username = name.clone();
    u.insert(pool).await.expect("user");
    let uid = *u.id.get().expect("pk");
    let as_user = || {
        app(pool).layer(Extension(AuthenticatedUser::new(
            UserId::new(uid),
            name.clone(),
        )))
    };
    let (_, anon) = get(app(pool), "/posts/1", None).await;
    assert_eq!(anon["viewer"], 0, "{anon}");
    assert!(anon.get("audit_title").is_none(), "{anon}");
    let (_, member) = get(as_user(), "/posts/1", None).await;
    assert_eq!(member["viewer"], uid, "{member}");
    assert!(member.get("audit_title").is_none(), "{member}");
    set_user_perm(
        Grantor::System,
        rustango::auth::permissions::UserId::new(uid),
        "vrel_post.audit",
        true,
        pool,
    )
    .await
    .expect("grant");
    let (_, granted) = get(as_user(), "/posts", None).await;
    assert_eq!(granted["results"][0]["audit_title"], "p1", "{granted}");
}

/// A filtered child queryset narrows and orders the prefetched rows.
async fn a_filtered_prefetch_narrows_the_children(pool: &Pool) {
    seed(pool, 1).await;
    let app = ViewSet::for_model(Post::SCHEMA, &["id", "title"])
        .read_only()
        .serializer::<PostOut>()
        .prefetch_related_filtered(
            "comments",
            QuerySet::<Comment>::new().order_by(&[("id", true)]),
        )
        .router("/posts", pool.clone());
    let (_, one) = get(app, "/posts/1", None).await;
    let bodies: Vec<_> = one["comments"]
        .as_array()
        .expect("comments")
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect();
    assert_eq!(bodies, ["c1-1", "c1-0"], "{one}");
    assert_eq!(one["tags"], serde_json::json!([]), "not prefetched: {one}");
}

/// A strict nested row its scope hides renders `null`, not a panic; PATCH
/// over the stored row (FKs not loaded) does not panic either.
async fn a_hidden_strict_relation_renders_null(pool: &Pool) {
    seed(pool, 3).await;
    let app = || {
        ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
            .allow_anonymous()
            .ordering(&[("id", false)])
            .serializer::<PostStrict>()
            .select_related(&["author__country"])
            .router("/posts", pool.clone())
    };
    let (status, body) = get(app(), "/posts", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = &body["results"];
    assert_eq!(rows[0]["author"]["country"]["name"], "c1", "{body}");
    assert_eq!(rows[1]["author"]["name"], "a3", "{body}");
    assert_eq!(rows[1]["author"]["country"], Value::Null, "{body}");
    assert_eq!(rows[2]["author"], Value::Null, "{body}");
    let (status, one) = get(app(), "/posts/3", None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["author"], Value::Null, "{one}");
    let (status, patched) =
        send(app(), Method::PATCH, "/posts/1", r#"{"title":"new"}"#, None).await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["title"], "new", "{patched}");
}

/// A signed-in user named uniquely: the users table is shared on a live server.
async fn signed_in(pool: &Pool, codename: Option<&str>) -> AuthenticatedUser {
    let name = format!("vrel-{}", Utc::now().timestamp_nanos_opt().unwrap_or(0));
    let mut u = testkit::user();
    u.username = name.clone();
    u.insert(pool).await.expect("user");
    let uid = *u.id.get().expect("pk");
    if let Some(codename) = codename {
        permissions::set_user_perm(
            Grantor::System,
            rustango::auth::permissions::UserId::new(uid),
            codename,
            true,
            pool,
        )
        .await
        .expect("grant");
    }
    AuthenticatedUser::new(UserId::new(uid), name)
}

async fn send(
    app: Router,
    method: Method,
    uri: &str,
    body: &str,
    user: Option<&AuthenticatedUser>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    if let Some(user) = user {
        req.extensions_mut().insert(user.clone());
    }
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn memos(pool: &Pool) -> Vec<(String, bool)> {
    let mut rows: Vec<Memo> = Memo::objects().fetch(pool).await.expect("memos");
    rows.sort_by_key(|m| *m.id.get().expect("pk"));
    rows.into_iter().map(|m| (m.body, m.pinned)).collect()
}

/// A `requires_perm` field is refused on create, bulk create and PATCH for a
/// caller without the codename; the other fields still write.
async fn a_perm_field_is_refused_on_write_without_the_codename(pool: &Pool) {
    let app = || {
        ViewSet::for_model(Memo::SCHEMA, &["id", "body", "pinned"])
            .allow_anonymous()
            .serializer::<MemoIn>()
            .router("/memos", pool.clone())
    };
    let member = signed_in(pool, None).await;
    let pinner = signed_in(pool, Some("vrel_memo.pin")).await;
    let m = Some(&member);
    let pinned = r#"{"body":"m","pinned":true}"#;
    let (status, v) = send(app(), Method::POST, "/memos", pinned, m).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    let bulk = r#"[{"body":"b"},{"body":"b","pinned":true}]"#;
    let (status, v) = send(app(), Method::POST, "/memos", bulk, m).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    let (status, v) = send(app(), Method::POST, "/memos", pinned, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "anonymous: {v}");
    assert!(memos(pool).await.is_empty());
    let (status, v) = send(app(), Method::POST, "/memos", r#"{"body":"m"}"#, m).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    let id = v["id"].as_i64().expect("id");
    let uri = format!("/memos/{id}");
    let (status, v) = send(app(), Method::PATCH, &uri, r#"{"pinned":true}"#, m).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    let (status, v) = send(app(), Method::PUT, &uri, pinned, m).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    let (status, v) = send(app(), Method::PATCH, &uri, r#"{"body":"m2"}"#, m).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(memos(pool).await, [("m2".to_owned(), false)]);
    let p = Some(&pinner);
    let (status, v) = send(app(), Method::PATCH, &uri, r#"{"pinned":true}"#, p).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["pinned"], true, "{v}");
    let (status, v) = send(app(), Method::POST, "/memos", pinned, p).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(
        memos(pool).await,
        [("m2".to_owned(), true), ("m".to_owned(), true)]
    );
}

/// A relation named like its own table loads two hops deep, and the list
/// filters and orders by it.
async fn a_relation_named_like_its_own_table(pool: &Pool) {
    testkit::matrix::fresh_table::<Node>(pool).await;
    for (id, name, up) in [(1, "root", None), (2, "mid", Some(1)), (3, "tip", Some(2))] {
        let (name, vrel_node) = (name.into(), up.map(ForeignKey::new));
        let node = Node {
            id,
            name,
            vrel_node,
        };
        node.insert(pool).await.expect("node");
    }
    let app = ViewSet::for_model(Node::SCHEMA, &["id", "vrel_node"])
        .read_only()
        .filter_fields(&["vrel_node"])
        .ordering_fields(&["vrel_node"])
        .serializer::<NodeOut>()
        .select_related(&["vrel_node__vrel_node"])
        .router("/nodes", pool.clone());
    let (status, body) = get(app.clone(), "/nodes/3", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vrel_node"]["name"], "mid", "{body}");
    assert_eq!(body["vrel_node"]["vrel_node"]["name"], "root", "{body}");
    for (query, want) in [
        ("vrel_node=1", vec![2]),
        ("vrel_node__isnull=false&ordering=vrel_node", vec![2, 3]),
        ("vrel_node__isnull=false&ordering=-vrel_node", vec![3, 2]),
    ] {
        let (status, body) = get(app.clone(), &format!("/nodes?{query}"), None).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        let rows = body["results"].as_array().expect("results");
        let ids: Vec<_> = rows.iter().filter_map(|r| r["id"].as_i64()).collect();
        assert_eq!(ids, want, "{query}: {body}");
        assert!(
            rows.iter().all(|r| r["vrel_node"]["name"].is_string()),
            "{body}"
        );
    }
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        a_relation_named_like_its_own_table,
        nested_and_many_fields_fill,
        a_list_takes_a_fixed_number_of_queries,
        related_rows_stay_inside_their_scopes,
        the_serializer_renders_for_the_caller,
        a_filtered_prefetch_narrows_the_children,
        a_hidden_strict_relation_renders_null,
        a_perm_field_is_refused_on_write_without_the_codename,
    ],
);

// ------------------------------------------------- under tenant dispatch

/// Tenant `t`'s rows: post 1 with its own author, country, tag and two
/// comments, all named after `t`; and user 1.
async fn seed_tenant(pool: &Pool, t: &str) {
    Country {
        id: 1,
        name: format!("{t}-country"),
        deleted_at: None,
    }
    .insert(pool)
    .await
    .expect("country");
    Author {
        id: 1,
        name: format!("{t}-author"),
        country: ForeignKey::new(1),
        deleted_at: None,
    }
    .insert(pool)
    .await
    .expect("author");
    Tag {
        id: 1,
        name: format!("{t}-tag"),
        secret: false,
    }
    .insert(pool)
    .await
    .expect("tag");
    Post {
        id: 1,
        title: format!("{t}-post"),
        author: ForeignKey::new(1),
    }
    .insert(pool)
    .await
    .expect("post");
    PostTag {
        id: Auto::default(),
        post_id: 1,
        tag_id: 1,
    }
    .insert(pool)
    .await
    .expect("link");
    for n in 0..2 {
        Comment {
            id: 10 + n,
            post_id: 1,
            body: format!("{t}-comment{n}"),
        }
        .insert(pool)
        .await
        .expect("comment");
    }
    let mut u = testkit::user();
    u.username = format!("vrel-{t}");
    u.insert(pool).await.expect("user");
    assert_eq!(u.id.get().copied(), Some(1), "user 1 on every tenant");
}

/// `GET /posts/1` on `org`'s host as its user 1.
async fn tenant_get(app: &Router, org: &Org) -> Value {
    let mut req = Request::builder()
        .uri("/posts/1")
        .header("x-org", &org.slug)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(AuthenticatedUser::new(
        UserId::new(1),
        format!("vrel-{}", org.slug),
    ));
    req.extensions_mut()
        .insert(rustango::core::tenant::TenantSlug::of(org).expect("saved org"));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "{}: {body}", org.slug);
    body
}

/// Tenants `a` and `b` both have post 1 and user 1; only `a`'s user 1 holds
/// the codename. Each host shows its own tenant's post, author, tags and
/// comments, and the `requires_perm` field follows that tenant's grants.
async fn each_host_loads_its_own_relations<DB: TenantDb>(
    pools: Arc<rustango::tenancy::TenantPools<DB>>,
    a: &Org,
    b: &Org,
) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    for (o, t) in [(a, "a"), (b, "b")] {
        seed_tenant(&pools.scoped_pool(o).await.expect("tenant pool"), t).await;
    }
    permissions::set_user_perm(
        Grantor::System,
        rustango::auth::permissions::UserId::new(1),
        "vrel_post.audit",
        true,
        &pools.scoped_pool(a).await.unwrap(),
    )
    .await
    .expect("grant on a");
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        pools,
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let app = ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
        .read_only()
        .serializer::<PostOut>()
        .select_related(&["author__country"])
        .prefetch_related(&["tags", "comments"])
        .tenant_router("/posts")
        .layer(Extension(ctx));
    // `b` first: a cache keyed on the user alone would hand `a` its answer.
    for (o, t, other, audit) in [
        (b, "b", "a", false),
        (a, "a", "b", true),
        (b, "b", "a", false),
    ] {
        let body = tenant_get(&app, o).await;
        assert_eq!(body["title"], format!("{t}-post"), "{body}");
        assert_eq!(body["author"]["name"], format!("{t}-author"), "{body}");
        assert_eq!(
            body["author"]["country"]["name"],
            format!("{t}-country"),
            "{body}"
        );
        assert_eq!(names(&body["tags"]), [format!("{t}-tag")], "{body}");
        let comments: Vec<_> = body["comments"]
            .as_array()
            .expect("comments")
            .iter()
            .filter_map(|c| c["body"].as_str())
            .collect();
        assert_eq!(
            comments,
            [format!("{t}-comment0"), format!("{t}-comment1")],
            "{body}"
        );
        assert_eq!(body["viewer"], 1, "{body}");
        assert!(
            !body.to_string().contains(&format!("\"{other}-")),
            "{t}'s host shows {other}'s rows: {body}"
        );
        if audit {
            assert_eq!(body["audit_title"], format!("{t}-post"), "{body}");
        } else {
            assert!(
                body.get("audit_title").is_none(),
                "{t} used a's grant: {body}"
            );
        }
    }
}

/// Two tenants behind one router, in every mode and on every backend.
async fn tenants_load_only_their_own_relations<DB: TenantDb>(
    tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
) {
    use rustango::testkit::two_tenants::Side;
    tt.create_tables(&[
        Country::SCHEMA,
        Author::SCHEMA,
        Tag::SCHEMA,
        Post::SCHEMA,
        PostTag::SCHEMA,
        Comment::SCHEMA,
        Memo::SCHEMA,
    ])
    .await
    .expect("tenant tables");
    each_host_loads_its_own_relations(Arc::clone(tt.pools()), tt.org(Side::A), tt.org(Side::B))
        .await;
}

rustango::two_tenants_test! {
    scenarios: [tenants_load_only_their_own_relations],
}

/// The mount message of `build`, which must panic.
#[cfg(feature = "sqlite")]
fn mount_panic(build: impl FnOnce() -> Router) -> String {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)) {
        Ok(_) => panic!("mounted"),
        Err(e) => e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default(),
    }
}

/// Relations that cannot load are refused at mount, not per request.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn relations_that_cannot_load_are_refused_at_mount() {
    let pool = Pool::connect("sqlite::memory:").await.expect("pool");
    let base = || ViewSet::for_model(Post::SCHEMA, &["id", "title"]).read_only();
    let msg = mount_panic(|| {
        base()
            .select_related(&["author"])
            .router("/p", pool.clone())
    });
    assert!(msg.contains(".serializer::<S>()"), "{msg}");
    let msg = mount_panic(|| {
        base()
            .serializer::<PostOut>()
            .prefetch_related(&["readers"])
            .router("/p", pool.clone())
    });
    assert!(msg.contains("prefetch_related(\"readers\")"), "{msg}");
    let msg = mount_panic(|| {
        base()
            .serializer::<PostOut>()
            .prefetch_related_filtered("tags", QuerySet::<Comment>::new())
            .router("/p", pool.clone())
    });
    assert!(msg.contains("not over `Tag`"), "{msg}");
    let msg = mount_panic(|| base().select_related(&["title"]).router("/p", pool.clone()));
    assert!(msg.contains("not a `ForeignKey<T>` field"), "{msg}");
    let msg = mount_panic(|| {
        ViewSet::for_model(Author::SCHEMA, &["id"])
            .read_only()
            .serializer::<AuthorPosts>()
            .prefetch_related(&["posts"])
            .router("/a", pool.clone())
    });
    assert!(msg.contains("nested(strict)"), "{msg}");
}

/// The derived schema documents nested and many fields, and a
/// `requires_perm` field is not required: some callers never see it.
#[cfg(feature = "openapi")]
#[test]
fn the_schema_documents_nested_fields() {
    use rustango::api::openapi::OpenApiSchema as _;
    let schema = serde_json::to_value(PostOut::openapi_schema()).expect("schema");
    let props = &schema["properties"];
    assert_eq!(
        props["author"]["properties"]["name"]["type"], "string",
        "{schema}"
    );
    assert_eq!(props["tags"]["type"], "array", "{schema}");
    assert!(props.get("audit_title").is_some(), "{schema}");
    let required: Vec<_> = schema["required"]
        .as_array()
        .expect("required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(required.contains(&"author"), "{schema}");
    assert!(!required.contains(&"audit_title"), "{schema}");
}
