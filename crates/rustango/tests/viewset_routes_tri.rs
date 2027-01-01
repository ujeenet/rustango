//! Extra routes on a ViewSet: actions on a row or the list, a ViewSet nested
//! under a parent row, and a bulk delete, on every backend and in both
//! tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy"))]

use rustango::testkit::matrix::fresh_table;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, request::Parts, Method, Request};
use axum::{Extension, Json, Router};
#[cfg(feature = "openapi")]
use rustango::api::viewset::OwnedBy;
use rustango::api::viewset::{
    DetailCtx, HookError, ListCtx, Nested, OnMissing, RouteAction, ThrottleRule, ViewSet,
    ViewSetFilter, ViewSetPerms, ViewSetThrottle, WriteCtx, WriteHooks,
};
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::{Column as _, Filter, Model as _, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::http::api_errors::ApiError;
use rustango::orm::audit::AuditLog;
use rustango::sql::{Auto, CounterPool as _, FetcherPool as _, ForeignKey, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{testkit, tri_dialect_test, Model};
use serde_json::{json, Value};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vrt_board", app = "vs_routes_tri")]
pub struct Board {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
    #[rustango(default = "7")]
    pub owner_id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vrt_card", app = "vs_routes_tri")]
pub struct Card {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub board: ForeignKey<Board>,
    #[rustango(unique, max_length = 40)]
    pub slug: String,
    #[rustango(max_length = 40)]
    pub title: String,
    #[rustango(default = "false")]
    pub published: bool,
    #[rustango(default = "7")]
    pub owner_id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vrt_memo", app = "vs_routes_tri")]
pub struct Memo {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A tree: deleting a node deletes the nodes under it.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vrt_node", app = "vs_routes_tri", audit(track = "name"))]
pub struct Node {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub name: String,
    #[rustango(fk = "vrt_node", on = "id", on_delete = "cascade")]
    pub parent_id: Option<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vrt_label", app = "vs_routes_tri")]
pub struct Label {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(unique, citext, max_length = 40)]
    pub name: String,
}

fn title(row: Option<&Value>) -> &str {
    row.and_then(|r| r["title"].as_str()).unwrap_or_default()
}

fn card_view(_: &Parts, row: Option<&Value>) -> bool {
    title(row) != "hidden"
}
fn card_change(_: &Parts, row: Option<&Value>) -> bool {
    title(row) != "locked"
}
fn card_delete(_: &Parts, row: Option<&Value>) -> bool {
    title(row) != "keep"
}
fn card_publish(_: &Parts, row: Option<&Value>) -> bool {
    title(row) != "draft-only"
}
fn board_view(_: &Parts, row: Option<&Value>) -> bool {
    row.is_none_or(|r| r["name"] != "secret")
}
rustango::register_object_permission!("vrt_card", "view", card_view);
rustango::register_object_permission!("vrt_card", "change", card_change);
rustango::register_object_permission!("vrt_card", "delete", card_delete);
rustango::register_object_permission!("vrt_card", "publish", card_publish);
rustango::register_object_permission!("vrt_board", "view", board_view);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    drop_table(pool, Card::SCHEMA.table).await;
    fresh_table::<Board>(pool).await;
    fresh_table::<Card>(pool).await;
    fresh_table::<Memo>(pool).await;
    seed(pool).await;
}

/// Boards 1 (`x-user` 7), 2 (8), 3 (hidden), 4 (empty); cards 1–7, card 5 on board 2.
async fn seed(pool: &Pool) {
    for (name, owner_id) in [("one", 7), ("two", 8), ("secret", 7), ("empty", 7)] {
        Board {
            id: Auto::Unset,
            name: name.into(),
            owner_id,
        }
        .insert(pool)
        .await
        .expect("board");
    }
    for (board, slug, title, owner_id) in [
        (1, "a", "A", 7),
        (1, "b", "hidden", 7),
        (1, "c", "locked", 7),
        (1, "d", "keep", 7),
        (2, "e", "E", 8),
        (1, "f", "F", 7),
        (1, "g", "draft-only", 7),
    ] {
        Card {
            id: Auto::Unset,
            board: ForeignKey::new(board),
            slug: slug.into(),
            title: title.into(),
            published: false,
            owner_id,
        }
        .insert(pool)
        .await
        .expect("card");
    }
    for t in ["m1", "m2"] {
        Memo {
            id: Auto::Unset,
            title: t.into(),
            deleted_at: None,
        }
        .insert(pool)
        .await
        .expect("memo");
    }
}

/// Rows of the `x-user` header's owner, 7 when absent.
#[derive(Clone)]
struct Owner;

fn owner(parts: &Parts) -> i64 {
    parts
        .headers
        .get("x-user")
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .unwrap_or(7)
}

impl ViewSetFilter for Owner {
    fn filter(&self, _: &HashMap<String, String>, _: &'static ModelSchema) -> Vec<WhereExpr> {
        Vec::new()
    }

    fn filter_with(
        &self,
        parts: &Parts,
        _: &HashMap<String, String>,
        _: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        let id = SqlValue::from(owner(parts));
        vec![WhereExpr::Predicate(Filter::new("owner_id", Op::Eq, id))]
    }
}

async fn send(app: &Router, line: &str, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
    let (method, uri) = line.split_once(' ').unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, v)
}

/// The status and the queries one request ran.
async fn counted(app: &Router, line: &str) -> (u16, usize) {
    let app = app.clone();
    let line = line.to_owned();
    QueryCounter::scope(async move {
        let (status, _) = send(&app, &line, &[], Value::Null).await;
        (status, QueryCounter::current())
    })
    .await
}

fn cards() -> ViewSet {
    ViewSet::for_model(Card::SCHEMA, &["id", "board", "slug", "title", "published"])
        .allow_anonymous()
        .filter_backend(Owner)
}

async fn card(pool: &Pool, id: i64) -> Option<Card> {
    Card::objects()
        .where_(Card::id.eq(id))
        .fetch(pool)
        .await
        .expect("card")
        .pop()
}

async fn card_ids(pool: &Pool) -> Vec<i64> {
    let mut ids: Vec<i64> = Card::objects()
        .fetch(pool)
        .await
        .expect("cards")
        .into_iter()
        .map(|c| *c.id.get().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

static SHOUTED: AtomicUsize = AtomicUsize::new(0);

fn with_actions(vs: ViewSet) -> ViewSet {
    vs.detail_action(
        RouteAction::new("shout", Method::GET),
        |ctx: DetailCtx<Card>| async move {
            SHOUTED.fetch_add(1, Ordering::SeqCst);
            Ok::<_, HookError>(Json(json!({ "t": ctx.row().title.to_uppercase() })))
        },
    )
    .detail_action(
        RouteAction::new("publish", Method::POST),
        |mut ctx: DetailCtx<Card>| async move {
            ctx.in_tx(|row, tx| {
                Box::pin(async move {
                    row.published = true;
                    row.save_on(&mut *tx).await?;
                    Ok(())
                })
            })
            .await?;
            Ok::<_, HookError>(Json(json!({ "published": ctx.row().published })))
        },
    )
    .detail_action(
        RouteAction::new("stamp", Method::POST).object_action("publish"),
        |_: DetailCtx<Card>| async move { Ok::<_, HookError>("ok") },
    )
}

/// The handler gets the row only once the scope and the hooks let it through.
async fn a_detail_action_gets_the_checked_row(pool: &Pool) {
    let app = with_actions(cards()).router("/cards", pool.clone());
    let before = SHOUTED.load(Ordering::SeqCst);
    let (status, v) = send(&app, "GET /cards/1/shout", &[], Value::Null).await;
    assert_eq!((status, &v["t"]), (200, &json!("A")), "{v}");
    for hidden in ["2", "5", "99"] {
        let (status, _) = send(
            &app,
            &format!("GET /cards/{hidden}/shout"),
            &[],
            Value::Null,
        )
        .await;
        assert_eq!(status, 404, "card {hidden}");
    }
    assert_eq!(
        SHOUTED.load(Ordering::SeqCst),
        before + 1,
        "ran for card 1 only"
    );

    // A POST also needs "change"; `object_action` picks another hook.
    let (status, _) = send(&app, "POST /cards/3/publish", &[], Value::Null).await;
    assert_eq!(status, 403);
    assert!(!card(pool, 3).await.unwrap().published);
    let (status, v) = send(&app, "POST /cards/1/publish", &[], Value::Null).await;
    assert_eq!((status, &v["published"]), (200, &json!(true)), "{v}");
    assert!(card(pool, 1).await.unwrap().published);
    let (status, _) = send(&app, "POST /cards/3/stamp", &[], Value::Null).await;
    assert_eq!(status, 200, "locked is only refused by change");
    let (status, _) = send(&app, "POST /cards/7/stamp", &[], Value::Null).await;
    assert_eq!(status, 403);
}

/// `in_tx` reads the row again, locked, and commits only on `Ok`.
async fn in_tx_checks_again_and_commits_only_on_ok(pool: &Pool) {
    let app = cards()
        .detail_action(
            RouteAction::new("fail", Method::POST),
            |mut ctx: DetailCtx<Card>| async move {
                ctx.in_tx(|row, tx| {
                    Box::pin(async move {
                        row.published = true;
                        row.save_on(&mut *tx).await?;
                        Err::<(), _>(ApiError::conflict("no").into())
                    })
                })
                .await?;
                Ok::<_, HookError>("unreachable")
            },
        )
        .detail_action(
            RouteAction::new("hide-then-write", Method::POST),
            |mut ctx: DetailCtx<Card>| async move {
                let mut row = ctx.row().clone();
                row.title = "hidden".into();
                row.save_on(ctx.unscoped_pool()).await?;
                ctx.in_tx(|_, _| Box::pin(async { Ok(()) })).await?;
                Ok::<_, HookError>("unreachable")
            },
        )
        .router("/cards", pool.clone());
    let (status, _) = send(&app, "POST /cards/1/fail", &[], Value::Null).await;
    assert_eq!(status, 409);
    assert!(!card(pool, 1).await.unwrap().published, "rolled back");
    let (status, _) = send(&app, "POST /cards/6/hide-then-write", &[], Value::Null).await;
    assert_eq!(status, 404, "the re-check sees the row hidden now");
}

/// A list action's queryset holds the scope, the filter backends and the "view" hook.
async fn a_list_action_reaches_only_listed_rows(pool: &Pool) {
    let app = cards()
        .list_action(
            RouteAction::new("count", Method::GET),
            |ctx: ListCtx<Card>| async move {
                let rows = ctx.queryset().fetch(ctx.unscoped_pool()).await?;
                let mut ids: Vec<i64> = rows.iter().map(|c| *c.id.get().unwrap()).collect();
                ids.sort_unstable();
                Ok::<_, HookError>(Json(json!(ids)))
            },
        )
        .router("/cards", pool.clone());
    let (status, v) = send(&app, "GET /cards/count", &[], Value::Null).await;
    assert_eq!((status, v), (200, json!([1, 3, 4, 6, 7])));
    let (status, v) = send(&app, "GET /cards/count", &[("x-user", "8")], Value::Null).await;
    assert_eq!((status, v), (200, json!([5])));
    // The item route still answers beside it.
    let (status, _) = send(&app, "GET /cards/1", &[], Value::Null).await;
    assert_eq!(status, 200);

    // Documented: an action hides the row whose lookup value is its name.
    let app = cards()
        .lookup_field("slug")
        .list_action(
            RouteAction::new("a", Method::GET),
            |_: ListCtx<Card>| async move { Ok::<_, HookError>("action") },
        )
        .router("/cards", pool.clone());
    let (status, v) = send(&app, "GET /cards/a", &[], Value::Null).await;
    assert_eq!((status, v), (200, json!("action")));
    assert_eq!(send(&app, "DELETE /cards/a", &[], Value::Null).await.0, 405);
}

/// A signed-in member granted `codes` (full codenames).
async fn member(pool: &Pool, codes: &[&str]) -> AuthenticatedUser {
    let mut u = testkit::user();
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    u.username = format!("vrt{n}");
    u.insert(pool).await.expect("user");
    let id = *u.id.get().expect("pk");
    for cn in codes {
        rustango::auth::permissions::set_user_perm(
            rustango::auth::permissions::Grantor::System,
            rustango::auth::permissions::UserId::new(id),
            cn,
            true,
            pool,
        )
        .await
        .expect("grant");
    }
    AuthenticatedUser::new(UserId::new(id), "member")
}

/// `card_ids` for any other table.
async fn ids_of(pool: &Pool, table: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = match table {
        "node" => {
            let rows = Node::objects().fetch(pool).await.expect("nodes");
            rows.iter().map(|n| n.id).collect()
        }
        _ => {
            let rows = Label::objects().fetch(pool).await.expect("labels");
            rows.iter().map(|l| l.id).collect()
        }
    };
    ids.sort_unstable();
    ids
}

fn gated(pool: &Pool, who: Option<AuthenticatedUser>) -> Router {
    let cn = |c: &str| vec![format!("vrt_card.{c}")];
    let vs = ViewSet::for_model(Card::SCHEMA, &["id", "slug", "title"])
        .permissions(
            ViewSetPerms::default()
                .with_list(cn("view"))
                .with_retrieve(cn("view"))
                .with_create(cn("add"))
                .with_update(cn("change"))
                .with_destroy(cn("delete")),
        )
        .detail_action(
            RouteAction::new("publish", Method::POST).perms(["vrt_card.publish"]),
            |_: DetailCtx<Card>| async move { Ok::<_, HookError>("published") },
        )
        .detail_action(
            RouteAction::new("peek", Method::GET),
            |_: DetailCtx<Card>| async move { Ok::<_, HookError>("peek") },
        )
        .detail_action(
            RouteAction::new("ping", Method::GET).public(),
            |_: DetailCtx<Card>| async move { Ok::<_, HookError>("pong") },
        )
        .detail_action(
            RouteAction::new("report", Method::GET).perms(["vrt_card.report"]),
            |_: DetailCtx<Card>| async move { Ok::<_, HookError>("report") },
        )
        .list_action(
            RouteAction::new("export", Method::POST).perms(["vrt_card.export"]),
            |_: ListCtx<Card>| async move { Ok::<_, HookError>("export") },
        )
        .list_action(
            RouteAction::new("archive", Method::POST).perms_any(["vrt_card.a", "vrt_card.b"]),
            |_: ListCtx<Card>| async move { Ok::<_, HookError>("archive") },
        )
        .list_action(
            RouteAction::new("totals", Method::GET).perms(["vrt_card.report"]),
            |_: ListCtx<Card>| async move { Ok::<_, HookError>("totals") },
        )
        .bulk_destroy(5)
        .router("/cards", pool.clone());
    match who {
        Some(who) => vs.layer(Extension(who)),
        None => vs,
    }
}

/// An action's own codenames; a `GET` one also needs retrieve unless public.
async fn actions_check_their_codenames(pool: &Pool) {
    let anon = gated(pool, None);
    let (status, _) = send(&anon, "POST /cards/1/publish", &[], Value::Null).await;
    assert_eq!(status, 401);
    let (status, v) = send(&anon, "GET /cards/1/ping", &[], Value::Null).await;
    assert_eq!((status, v), (200, json!("pong")));
    let (status, _) = send(&anon, "GET /cards/1/peek", &[], Value::Null).await;
    assert_eq!(status, 401);

    let viewer = gated(pool, Some(member(pool, &["vrt_card.view"]).await));
    let (status, _) = send(&viewer, "POST /cards/1/publish", &[], Value::Null).await;
    assert_eq!(status, 403, "wrong codename");
    let (status, _) = send(&viewer, "GET /cards/1/peek", &[], Value::Null).await;
    assert_eq!(status, 200, "a GET inherits retrieve");

    let publisher = gated(pool, Some(member(pool, &["vrt_card.publish"]).await));
    let (status, v) = send(&publisher, "POST /cards/1/publish", &[], Value::Null).await;
    assert_eq!((status, v), (200, json!("published")));
    let (status, _) = send(&publisher, "GET /cards/1/peek", &[], Value::Null).await;
    assert_eq!(status, 403, "retrieve is not held");
}

/// A `GET` action with codenames of its own needs the read codename as well;
/// `perms_any` takes one of its list.
async fn list_and_read_actions_check_their_codenames(pool: &Pool) {
    for (codes, line, expected) in [
        (&[][..], "GET /cards/1/report", 403),
        (&["vrt_card.report"][..], "GET /cards/1/report", 403),
        (&["vrt_card.view"][..], "GET /cards/1/report", 403),
        (
            &["vrt_card.report", "vrt_card.view"][..],
            "GET /cards/1/report",
            200,
        ),
        (&["vrt_card.report"][..], "GET /cards/totals", 403),
        (
            &["vrt_card.report", "vrt_card.view"][..],
            "GET /cards/totals",
            200,
        ),
        (&["vrt_card.view"][..], "POST /cards/export", 403),
        (&["vrt_card.export"][..], "POST /cards/export", 200),
        (&["vrt_card.view"][..], "POST /cards/archive", 403),
        (&["vrt_card.b"][..], "POST /cards/archive", 200),
    ] {
        let app = gated(pool, Some(member(pool, codes).await));
        let (status, v) = send(&app, line, &[], Value::Null).await;
        assert_eq!(status, expected, "{codes:?} {line}: {v}");
    }
    let anon = gated(pool, None);
    for line in [
        "POST /cards/export",
        "POST /cards/archive",
        "GET /cards/totals",
    ] {
        assert_eq!(send(&anon, line, &[], Value::Null).await.0, 401, "{line}");
    }
}

/// A bulk delete needs the delete codename.
async fn bulk_delete_checks_the_delete_codename(pool: &Pool) {
    let line = "DELETE /cards?id__in=1,3";
    let all = card_ids(pool).await;
    let anon = gated(pool, None);
    assert_eq!(send(&anon, line, &[], Value::Null).await.0, 401);
    let viewer = member(pool, &["vrt_card.view", "vrt_card.change"]).await;
    let viewer = gated(pool, Some(viewer));
    assert_eq!(send(&viewer, line, &[], Value::Null).await.0, 403);
    assert_eq!(card_ids(pool).await, all);
    let deleter = gated(pool, Some(member(pool, &["vrt_card.delete"]).await));
    assert_eq!(send(&deleter, line, &[], Value::Null).await.0, 204);
    assert_eq!(card_ids(pool).await, [2, 4, 5, 6, 7]);
}

/// `throttle_all` covers actions; an action's own rule beats it.
async fn actions_fall_under_the_throttle(pool: &Pool) {
    let app = cards()
        .throttle_all(2, 60)
        .detail_action(
            RouteAction::new("one", Method::GET).throttle(ThrottleRule::new(1, 60)),
            |_: DetailCtx<Card>| async move { Ok::<_, HookError>("1") },
        )
        .detail_action(
            RouteAction::new("two", Method::GET),
            |_: DetailCtx<Card>| async move { Ok::<_, HookError>("2") },
        )
        .router("/cards", pool.clone());
    let hits = |path: &'static str, n: usize| {
        let app = app.clone();
        async move {
            let mut out = Vec::new();
            for _ in 0..n {
                out.push(send(&app, path, &[], Value::Null).await.0);
            }
            out
        }
    };
    assert_eq!(hits("GET /cards/1/one", 2).await, [200, 429]);
    assert_eq!(hits("GET /cards/1/two", 3).await, [200, 200, 429]);
}

/// One name on two methods: each method has its own rule and its own count.
async fn each_method_of_an_action_has_its_own_throttle(pool: &Pool) {
    let ok = |_: DetailCtx<Card>| async move { Ok::<_, HookError>("ok") };
    let app = cards()
        .detail_action(RouteAction::new("report", Method::GET), ok)
        .detail_action(
            RouteAction::new("report", Method::POST).throttle(ThrottleRule::new(1, 60)),
            ok,
        )
        .detail_action(
            RouteAction::new("report", Method::PUT).throttle(ThrottleRule::new(2, 60)),
            ok,
        )
        .router("/cards", pool.clone());
    for (method, expected) in [
        ("POST", [200, 429, 429]),
        ("PUT", [200, 200, 429]),
        ("GET", [200, 200, 200]),
    ] {
        let mut got = Vec::new();
        for _ in 0..3 {
            got.push(
                send(&app, &format!("{method} /cards/1/report"), &[], Value::Null)
                    .await
                    .0,
            );
        }
        assert_eq!(got, expected, "{method}");
    }
}

/// Each row spends one unit; more rows than the window holds is a `413`.
async fn bulk_delete_spends_the_destroy_throttle_per_row(pool: &Pool) {
    let app = || {
        let rule = ThrottleRule::new(3, 60);
        cards()
            .throttle(ViewSetThrottle::default().with_destroy(Some(rule)))
            .bulk_destroy(5)
            .router("/cards", pool.clone())
    };
    let (status, v) = send(&app(), "DELETE /cards?id__in=1,3,6,7", &[], Value::Null).await;
    assert_eq!(status, 413, "{v}");
    let app = app();
    let (status, _) = send(&app, "DELETE /cards?id__in=1,3", &[], Value::Null).await;
    assert_eq!(status, 204);
    let (status, _) = send(&app, "DELETE /cards?id__in=6,7", &[], Value::Null).await;
    assert_eq!(status, 429, "two spent, one left");
    assert_eq!(card_ids(pool).await, [2, 4, 5, 6, 7]);
}

fn under_boards(vs: ViewSet) -> ViewSet {
    vs.nested_under(Nested::new(Board::SCHEMA, "board").parent_filter(Owner))
}

/// The parent is checked first, by one query; its children stay under it.
async fn nested_routes_check_the_parent_first(pool: &Pool) {
    let vs = ViewSet::for_model(Card::SCHEMA, &["id", "board", "slug", "title"]).allow_anonymous();
    let app = with_actions(under_boards(vs))
        .bulk_destroy(10)
        .router("/boards/{board_id}/cards", pool.clone());
    let (status, v) = send(&app, "GET /boards/1/cards", &[], Value::Null).await;
    assert_eq!((status, &v["count"]), (200, &json!(5)), "{v}");
    for (board, why) in [("2", "another owner's"), ("3", "hidden"), ("99", "missing")] {
        let (status, queries) = counted(&app, &format!("GET /boards/{board}/cards")).await;
        assert_eq!((status, queries), (404, 1), "board {why}: no child query");
    }
    let (status, _) = send(&app, "GET /boards/1/cards/5", &[], Value::Null).await;
    assert_eq!(status, 404, "card 5 is on board 2");
    let (status, _) = send(&app, "GET /boards/1/cards/1/shout", &[], Value::Null).await;
    assert_eq!(status, 200);
    let (status, _) = send(
        &app,
        "GET /boards/2/cards/5/shout",
        &[("x-user", "8")],
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "board 2 is user 8's");
    let (status, _) = send(&app, "GET /boards/2/cards/5/shout", &[], Value::Null).await;
    assert_eq!(status, 404);

    // The foreign key is pinned to the URL's parent.
    let body = json!({"slug": "n", "title": "N", "board": 2});
    let (status, v) = send(&app, "POST /boards/1/cards", &[], body).await;
    assert_eq!(status, 201, "{v}");
    let id = v["id"].as_i64().unwrap();
    assert_eq!(*card(pool, id).await.unwrap().board.key(), 1);
    let body = json!({"board": 2, "title": "A2"});
    let (status, _) = send(&app, "PATCH /boards/1/cards/1", &[], body).await;
    assert_eq!(status, 200);
    assert_eq!(*card(pool, 1).await.unwrap().board.key(), 1);

    let (status, _) = send(&app, "DELETE /boards/2/cards?id__in=5", &[], Value::Null).await;
    assert_eq!(status, 404);
    assert!(card(pool, 5).await.is_some());
    let (status, _) = send(
        &app,
        &format!("DELETE /boards/1/cards?id__in={id}"),
        &[],
        Value::Null,
    )
    .await;
    assert_eq!(status, 204);

    // A parent deleted since is a 404.
    let (status, _) = send(&app, "GET /boards/4/cards", &[], Value::Null).await;
    assert_eq!(status, 200);
    Board::objects()
        .where_(Board::id.eq(4))
        .delete_on(pool)
        .await
        .expect("delete board");
    let (status, _) = send(&app, "GET /boards/4/cards", &[], Value::Null).await;
    assert_eq!(status, 404);
}

/// A client that sends just what the document asks for is served, also by
/// `strict_bodies`: the parent's key comes from the URL.
async fn a_documented_nested_body_is_accepted(pool: &Pool) {
    let vs = under_boards(
        ViewSet::for_model(Card::SCHEMA, &["id", "board", "slug", "title"])
            .allow_anonymous()
            .strict_bodies(true),
    );
    #[cfg(feature = "openapi")]
    let paths = vs.openapi_paths("/boards/{board_id}/cards", "Card");
    let app = vs.router("/boards/{board_id}/cards", pool.clone());
    for (at, method, line, expected) in [
        (0, "post", "POST /boards/1/cards", 201),
        (1, "put", "PUT /boards/1/cards/1", 200),
        (1, "patch", "PATCH /boards/1/cards/1", 200),
    ] {
        #[cfg(feature = "openapi")]
        let keys: Vec<String> = {
            let item = serde_json::to_value(&paths[at].1).unwrap();
            let schema = &item[method]["requestBody"]["content"]["application/json"]["schema"];
            let props = schema["properties"].as_object().unwrap();
            props.keys().cloned().collect()
        };
        #[cfg(not(feature = "openapi"))]
        let keys = {
            let _ = at;
            ["slug", "title"].map(str::to_owned)
        };
        let mut body = serde_json::Map::new();
        for k in keys {
            let value = match k.as_str() {
                "slug" | "title" => json!(format!("{method}-{k}")),
                _ => json!(1),
            };
            body.insert(k, value);
        }
        let (status, v) = send(&app, line, &[], Value::Object(body)).await;
        assert_eq!(status, expected, "{line}: {v}");
        assert_eq!(v["board"], 1, "{line}: {v}");
    }
}

/// A child with codenames needs the parent's `view` codename too.
async fn nested_checks_the_parents_codename(pool: &Pool) {
    let cn = |c: &str| vec![format!("vrt_card.{c}")];
    let app = |who: AuthenticatedUser| {
        let vs = ViewSet::for_model(Card::SCHEMA, &["id", "slug"])
            .permissions(
                ViewSetPerms::default()
                    .with_list(cn("view"))
                    .with_retrieve(cn("view")),
            )
            .read_only();
        under_boards(vs)
            .router("/boards/{board_id}/cards", pool.clone())
            .layer(Extension(who))
    };
    let child_only = app(member(pool, &["vrt_card.view"]).await);
    let (status, _) = send(&child_only, "GET /boards/1/cards", &[], Value::Null).await;
    assert_eq!(status, 403);
    let both = app(member(pool, &["vrt_card.view", "vrt_board.view"]).await);
    let (status, _) = send(&both, "GET /boards/1/cards", &[], Value::Null).await;
    assert_eq!(status, 200);
}

/// All or nothing: a missing, hidden or protected row deletes nothing.
async fn bulk_delete_is_all_or_nothing(pool: &Pool) {
    let app = cards().bulk_destroy(5).router("/cards", pool.clone());
    let all = card_ids(pool).await;
    for (line, status) in [
        ("DELETE /cards?id__in=3,99", 404),
        ("DELETE /cards?id__in=3,2", 404),
        ("DELETE /cards?id__in=3,5", 404),
        ("DELETE /cards?id__in=3,4", 403),
        ("DELETE /cards?id__in=1,2,3,4,5,6", 400),
        ("DELETE /cards", 400),
        ("DELETE /cards?id__in=", 400),
        ("DELETE /cards?id__in=3&title=x", 400),
        ("DELETE /cards?id__in=x", 400),
    ] {
        let (got, v) = send(&app, line, &[], Value::Null).await;
        assert_eq!(got, status, "{line}: {v}");
    }
    let (status, _) = send(&app, "DELETE /cards?id__in=3", &[], json!([6])).await;
    assert_eq!(status, 400, "keys in both places");
    assert_eq!(card_ids(pool).await, all, "nothing deleted");

    let (status, _) = send(&app, "DELETE /cards?id__in=1,6,1", &[], Value::Null).await;
    assert_eq!(status, 204);
    let (status, _) = send(&app, "DELETE /cards", &[], json!([3, "3"])).await;
    assert_eq!(status, 204, "a body; duplicates count once");
    assert_eq!(card_ids(pool).await, [2, 4, 5, 7]);
}

/// What the app's hook says about missing keys.
struct SkipMissing(Arc<Mutex<Vec<String>>>);

impl WriteHooks for SkipMissing {
    type Model = Card;

    async fn before_delete(&self, ctx: &mut WriteCtx<'_, Card>) -> Result<(), HookError> {
        let key = ctx.key().map(|k| k.to_display_string()).unwrap_or_default();
        self.0.lock().unwrap().push(format!("before {key}"));
        Ok(())
    }

    async fn after_delete(&self, ctx: &mut WriteCtx<'_, Card>) -> Result<(), HookError> {
        let key = ctx.key().map(|k| k.to_display_string()).unwrap_or_default();
        self.0.lock().unwrap().push(format!("after {key}"));
        Ok(())
    }

    async fn missing_on_bulk_delete(
        &self,
        _: &mut WriteCtx<'_, Card>,
        keys: &[SqlValue],
    ) -> Result<OnMissing, HookError> {
        let keys: Vec<String> = keys.iter().map(SqlValue::to_display_string).collect();
        self.0
            .lock()
            .unwrap()
            .push(format!("missing {}", keys.join(",")));
        Ok(OnMissing::Skip)
    }
}

/// The hook skips missing keys; the answer names both sets.
async fn bulk_delete_skips_when_the_hook_says_so(pool: &Pool) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = cards()
        .write_hooks(SkipMissing(Arc::clone(&seen)))
        .bulk_destroy(5)
        .router("/cards", pool.clone());
    let (status, v) = send(&app, "DELETE /cards?id__in=6,99,2", &[], Value::Null).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v, json!({"deleted": [6], "missing": [99, 2]}));
    assert_eq!(
        *seen.lock().unwrap(),
        ["missing 99,2", "before 6", "after 6"]
    );
    assert!(card(pool, 6).await.is_none());
    let (status, _) = send(&app, "DELETE /cards?id__in=3,4", &[], Value::Null).await;
    assert_eq!(status, 403, "a refused row is never skipped");
    let (status, _) = send(&app, "DELETE /cards?id__in=1", &[], Value::Null).await;
    assert_eq!(status, 204);
}

/// A long body is refused as soon as it names more than `max` keys.
async fn bulk_delete_refuses_a_long_list_fast(pool: &Pool) {
    let app = cards().bulk_destroy(5).router("/cards", pool.clone());
    let keys: Vec<i64> = (1..=150_000).collect();
    let start = std::time::Instant::now();
    let (status, v) = send(&app, "DELETE /cards", &[], json!(keys)).await;
    assert_eq!(status, 400, "{v}");
    let took = start.elapsed();
    assert!(
        took.as_secs() < 5,
        "grows with the square of the list: {took:?}"
    );
}

/// 1 <- 2 <- 3, and 4 alone.
async fn nodes(pool: &Pool) -> ViewSet {
    fresh_table::<Node>(pool).await;
    for (id, parent_id) in [(1, None), (2, Some(1)), (3, Some(2)), (4, None)] {
        let name = format!("n{id}");
        Node {
            id,
            name,
            parent_id,
        }
        .insert(pool)
        .await
        .expect("node");
    }
    AuditLog::objects()
        .filter("entity_table", "vrt_node")
        .delete_on(pool)
        .await
        .expect("clear audit rows");
    ViewSet::for_model(Node::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .bulk_destroy(5)
}

/// The nodes with a `delete` audit row, one entry per row.
async fn audited_deletes(pool: &Pool) -> Vec<String> {
    let rows = AuditLog::objects()
        .filter("entity_table", "vrt_node")
        .filter("operation", "delete")
        .fetch(pool)
        .await
        .expect("audit rows");
    let mut pks: Vec<String> = rows.into_iter().map(|r| r.entity_pk).collect();
    pks.sort_unstable();
    pks
}

/// A selected child the parent's cascade already took is deleted, not missing;
/// each row that went has one audit entry.
async fn bulk_delete_takes_a_parent_and_its_child(pool: &Pool) {
    let app = nodes(pool).await.router("/nodes", pool.clone());
    let (status, v) = send(&app, "DELETE /nodes?id__in=1,2", &[], Value::Null).await;
    assert_eq!(status, 204, "{v}");
    assert_eq!(ids_of(pool, "node").await, [4]);
    assert_eq!(audited_deletes(pool).await, ["1", "2", "3"]);
}

/// Refuses the last row after it is deleted.
struct RefuseAfter;

impl WriteHooks for RefuseAfter {
    type Model = Node;

    async fn after_delete(&self, ctx: &mut WriteCtx<'_, Node>) -> Result<(), HookError> {
        match ctx.key() {
            Some(SqlValue::I64(4)) => Err(ApiError::conflict("keep it").into()),
            _ => Ok(()),
        }
    }
}

/// An `after_delete` error brings back every row and leaves no audit entry.
async fn an_after_delete_error_undoes_the_bulk_delete(pool: &Pool) {
    let app = nodes(pool)
        .await
        .write_hooks(RefuseAfter)
        .router("/nodes", pool.clone());
    let (status, v) = send(&app, "DELETE /nodes?id__in=3,4", &[], Value::Null).await;
    assert_eq!((status, &v["message"]), (409, &json!("keep it")), "{v}");
    assert_eq!(ids_of(pool, "node").await, [1, 2, 3, 4]);
    assert!(audited_deletes(pool).await.is_empty());
}

/// Gives card 3 to another owner just before its delete.
struct MoveAway;

impl WriteHooks for MoveAway {
    type Model = Card;

    async fn before_delete(&self, ctx: &mut WriteCtx<'_, Card>) -> Result<(), HookError> {
        if let Some(old) = ctx.old().filter(|c| c.slug == "c") {
            let mut row = old.clone();
            row.owner_id = 8;
            row.save_on(ctx.tx()).await?;
        }
        Ok(())
    }
}

/// A selected row the delete leaves behind stops the whole bulk delete.
async fn bulk_delete_stops_when_a_row_stays(pool: &Pool) {
    let app = cards()
        .write_hooks(MoveAway)
        .bulk_destroy(5)
        .router("/cards", pool.clone());
    let all = card_ids(pool).await;
    let (status, v) = send(&app, "DELETE /cards?id__in=1,3", &[], Value::Null).await;
    assert_eq!(status, 404, "{v}");
    assert_eq!(card_ids(pool).await, all);
    assert_eq!(card(pool, 3).await.unwrap().owner_id, 7, "rolled back");
}

/// A row others point at is a `409`, and the rows beside it stay.
async fn bulk_delete_of_a_referenced_row_is_a_conflict(pool: &Pool) {
    let app = ViewSet::for_model(Board::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .bulk_destroy(5)
        .router("/boards", pool.clone());
    let (status, v) = send(&app, "DELETE /boards?id__in=4,1", &[], Value::Null).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(Board::objects().count(pool).await.unwrap(), 4);
}

/// A case-insensitive lookup field matches in a bulk delete as in the URL.
async fn bulk_delete_keeps_a_case_insensitive_lookup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Label>(pool).await;
    for (id, name) in [(1, "Hello"), (2, "World"), (3, "Stay"), (4, "Last")] {
        let name = name.into();
        Label { id, name }.insert(pool).await.expect("label");
    }
    let app = ViewSet::for_model(Label::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .lookup_field("name")
        .bulk_destroy(5)
        .router("/labels", pool.clone());
    let (status, _) = send(&app, "GET /labels/HELLO", &[], Value::Null).await;
    assert_eq!(status, 200, "the item route");
    let (status, v) = send(
        &app,
        "DELETE /labels?name__in=HELLO,world",
        &[],
        Value::Null,
    )
    .await;
    assert_eq!(status, 204, "{v}");
    let (status, v) = send(&app, "DELETE /labels?name__in=last,LAST", &[], Value::Null).await;
    assert_eq!(status, 204, "one row, named twice: {v}");
    let (status, _) = send(&app, "DELETE /labels?name__in=stay,nope", &[], Value::Null).await;
    assert_eq!(status, 404);
    assert_eq!(ids_of(pool, "label").await, [3]);
}

/// The same queries for one key or several.
async fn bulk_delete_runs_a_fixed_number_of_queries(pool: &Pool) {
    let app = cards().bulk_destroy(5).router("/cards", pool.clone());
    let one = counted(&app, "DELETE /cards?id__in=1").await;
    let three = counted(&app, "DELETE /cards?id__in=3,6,7").await;
    assert_eq!(one.0, 204);
    assert_eq!(one, three);
}

/// Keys are the lookup field's values, compared exactly; soft delete stamps.
async fn bulk_delete_by_lookup_and_soft_delete(pool: &Pool) {
    let app = cards()
        .lookup_field("slug")
        .bulk_destroy(5)
        .router("/cards", pool.clone());
    let (status, _) = send(&app, "DELETE /cards?slug__in=a,F", &[], Value::Null).await;
    assert_eq!(status, 404, "`F` is not `f`");
    let (status, _) = send(&app, "DELETE /cards?id__in=1", &[], Value::Null).await;
    assert_eq!(status, 400, "the key is the slug");
    let (status, _) = send(&app, "DELETE /cards?slug__in=a,f", &[], Value::Null).await;
    assert_eq!(status, 204);
    assert_eq!(card_ids(pool).await, [2, 3, 4, 5, 7]);

    let memos = ViewSet::for_model(Memo::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .bulk_destroy(5)
        .router("/memos", pool.clone());
    let (status, _) = send(&memos, "DELETE /memos?id__in=1,2", &[], Value::Null).await;
    assert_eq!(status, 204);
    let (_, v) = send(&memos, "GET /memos", &[], Value::Null).await;
    assert_eq!(v["count"], 0);
    let kept = Memo::objects().with_trashed().count(pool).await.unwrap();
    assert_eq!(kept, 2, "stamped, not removed");
}

/// Two bulk deletes over shared keys: one wins whole, the other deletes nothing.
async fn two_bulk_deletes_share_keys(pool: &Pool) {
    let app = cards().bulk_destroy(5).router("/cards", pool.clone());
    let (a, b) = tokio::join!(
        send(&app, "DELETE /cards?id__in=1,3,6", &[], Value::Null),
        send(&app, "DELETE /cards?id__in=6,3", &[], Value::Null),
    );
    let mut got = [a.0, b.0];
    got.sort_unstable();
    assert_eq!(got, [204, 404], "{a:?} {b:?}");
    let left: &[i64] = if a.0 == 204 {
        &[2, 4, 5, 7]
    } else {
        &[1, 2, 4, 5, 7]
    };
    assert_eq!(card_ids(pool).await, left);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_detail_action_gets_the_checked_row,
        in_tx_checks_again_and_commits_only_on_ok,
        a_list_action_reaches_only_listed_rows,
        actions_check_their_codenames,
        actions_fall_under_the_throttle,
        nested_routes_check_the_parent_first,
        nested_checks_the_parents_codename,
        a_documented_nested_body_is_accepted,
        bulk_delete_is_all_or_nothing,
        bulk_delete_skips_when_the_hook_says_so,
        bulk_delete_runs_a_fixed_number_of_queries,
        bulk_delete_by_lookup_and_soft_delete,
        two_bulk_deletes_share_keys,
        list_and_read_actions_check_their_codenames,
        bulk_delete_checks_the_delete_codename,
        each_method_of_an_action_has_its_own_throttle,
        bulk_delete_spends_the_destroy_throttle_per_row,
        bulk_delete_refuses_a_long_list_fast,
        bulk_delete_takes_a_parent_and_its_child,
        an_after_delete_error_undoes_the_bulk_delete,
        bulk_delete_stops_when_a_row_stays,
        bulk_delete_of_a_referenced_row_is_a_conflict,
        bulk_delete_keeps_a_case_insensitive_lookup,
    ],
}

/// Actions, a nested list and a bulk delete read and write the routed tenant only.
async fn routes_stay_in_their_tenant<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[Board::SCHEMA, Card::SCHEMA, Memo::SCHEMA])
        .await
        .expect("tables");
    let a_pool = tt.pool(Side::A).await.expect("pool");
    seed(&a_pool).await;
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let (a, b) = ([("x-org", tt.slug(Side::A))], [("x-org", tt.slug(Side::B))]);
    let flat = with_actions(cards())
        .bulk_destroy(5)
        .tenant_router("/cards")
        .layer(Extension(Arc::clone(&ctx)));
    let (status, _) = send(&flat, "GET /cards/1/shout", &b, Value::Null).await;
    assert_eq!(status, 404, "A's row");
    let (status, _) = send(&flat, "POST /cards/1/publish", &b, Value::Null).await;
    assert_eq!(status, 404);
    let (status, _) = send(&flat, "DELETE /cards?id__in=1", &b, Value::Null).await;
    assert_eq!(status, 404);
    let (status, v) = send(&flat, "GET /cards/1/shout", &a, Value::Null).await;
    assert_eq!((status, &v["t"]), (200, &json!("A")), "{v}");
    let nested = under_boards(cards())
        .tenant_router("/boards/{board_id}/cards")
        .layer(Extension(ctx));
    let (status, _) = send(&nested, "GET /boards/1/cards", &b, Value::Null).await;
    assert_eq!(status, 404, "A's board");
    let (status, v) = send(&nested, "GET /boards/1/cards", &a, Value::Null).await;
    assert_eq!((status, &v["count"]), (200, &json!(5)), "{v}");
    assert_eq!(card_ids(&a_pool).await, [1, 2, 3, 4, 5, 6, 7]);
}

rustango::two_tenants_test! {
    scenarios: [routes_stay_in_their_tenant],
}

#[cfg(feature = "sqlite")]
async fn mounts(vs: ViewSet, prefix: &str) -> String {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let prefix = prefix.to_owned();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vs.router(&prefix, pool))) {
        Ok(_) => String::new(),
        Err(p) => p
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default(),
    }
}

/// Each wrong setup stops the mount, with the fix in the message.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn wrong_setups_do_not_mount() {
    let plain = || ViewSet::for_model(Card::SCHEMA, &["id", "title"]);
    let noop = |_: DetailCtx<Card>| async move { Ok::<_, HookError>("") };
    let cases = [
        (
            plain()
                .read_only()
                .detail_action(RouteAction::new("go", Method::POST), noop),
            "/x",
            "would serve any caller",
        ),
        (
            plain()
                .allow_anonymous()
                .detail_action(RouteAction::new("list", Method::GET), noop),
            "/x",
            "built-in",
        ),
        (
            plain().allow_anonymous().detail_action(
                RouteAction::new("go", Method::GET),
                |_: DetailCtx<Board>| async move { Ok::<_, HookError>("") },
            ),
            "/x",
            "its handler takes",
        ),
        (
            plain()
                .allow_anonymous()
                .filter_backend(Owner)
                .singleton()
                .list_action(
                    RouteAction::new("go", Method::GET),
                    |_: ListCtx<Card>| async move { Ok::<_, HookError>("") },
                ),
            "/x",
            "a singleton has no list",
        ),
        (
            plain()
                .allow_anonymous()
                .detail_action(RouteAction::new("go", Method::GET), noop)
                .detail_action(RouteAction::new("go", Method::GET), noop),
            "/x",
            "mounted twice",
        ),
        (
            plain().allow_anonymous().detail_action(
                RouteAction::new("go", Method::POST).object_action("publsh"),
                noop,
            ),
            "/x",
            "no object-permission hook",
        ),
        (
            plain().allow_anonymous().list_action(
                RouteAction::new("go", Method::POST).object_action("publish"),
                |_: ListCtx<Card>| async move { Ok::<_, HookError>("") },
            ),
            "/x",
            "a list action has no row",
        ),
        (
            plain()
                .allow_anonymous()
                .detail_action(RouteAction::new("go", Method::POST).public(), noop),
            "/x",
            "public() is for a GET action",
        ),
        (
            plain()
                .allow_anonymous()
                .nested_under(Nested::new(Board::SCHEMA, "board")),
            "/b/{b}/c",
            "say who sees a parent",
        ),
        (
            plain()
                .allow_anonymous()
                .nested_under(Nested::new(Board::SCHEMA, "board").parent_unfiltered()),
            "/c",
            "one capture",
        ),
        (
            plain()
                .allow_anonymous()
                .nested_under(Nested::new(Board::SCHEMA, "owner_id").parent_unfiltered()),
            "/b/{b}/c",
            "must be a foreign key",
        ),
        (
            plain().allow_anonymous().bulk_destroy(0),
            "/x",
            "takes 1 to 1000",
        ),
        (
            plain().allow_anonymous().bulk_destroy(1001),
            "/x",
            "takes 1 to 1000",
        ),
        (
            plain().read_only().bulk_destroy(5),
            "/x",
            "needs the delete route",
        ),
    ];
    for (vs, prefix, expected) in cases {
        let msg = mounts(vs, prefix).await;
        assert!(msg.contains(expected), "{expected}: {msg}");
    }
    let fine = under_boards(plain().allow_anonymous())
        .bulk_destroy(5)
        .detail_action(RouteAction::new("go", Method::POST), noop);
    assert_eq!(mounts(fine, "/b/{b}/c").await, "");
    // The four built-in hooks are optional, as on the CRUD routes.
    let optional = ViewSet::for_model(Memo::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .detail_action(
            RouteAction::new("go", Method::POST).object_action("delete"),
            |_: DetailCtx<Memo>| async move { Ok::<_, HookError>("") },
        );
    assert_eq!(mounts(optional, "/x").await, "");
}

/// The server sets the owner, so no body shows it, unless a superuser may.
#[cfg(feature = "openapi")]
#[test]
fn the_openapi_bodies_leave_out_an_owned_by_column() {
    let shown = |by: OwnedBy| {
        let paths = ViewSet::for_model(Card::SCHEMA, &["id", "title", "owner_id"])
            .filter_backend(by)
            .openapi_paths("/cards", "Card");
        let post = &serde_json::to_value(&paths[0].1).unwrap()["post"];
        let schema = &post["requestBody"]["content"]["application/json"]["schema"];
        assert!(schema["properties"]["title"].is_object(), "{schema}");
        schema["properties"]["owner_id"].is_object()
    };
    assert!(!shown(OwnedBy::column("owner_id")));
    assert!(shown(OwnedBy::column("owner_id").superuser_sees_all()));
}

/// The document lists each action, the parent parameter and the bulk delete.
#[cfg(feature = "openapi")]
#[test]
fn the_openapi_document_lists_the_new_routes() {
    let vs = with_actions(under_boards(
        ViewSet::for_model(Card::SCHEMA, &["id", "title"]).allow_anonymous(),
    ))
    .bulk_destroy(5)
    .list_action(
        RouteAction::new("stats", Method::GET)
            .request::<i64>()
            .response::<i64>(),
        |_: ListCtx<Card>| async move { Ok::<_, HookError>("") },
    );
    let paths: HashMap<String, Value> = vs
        .openapi_paths("/boards/{board_id}/cards", "Card")
        .into_iter()
        .map(|(p, item)| (p, serde_json::to_value(item).unwrap()))
        .collect();
    let mut names: Vec<&String> = paths.keys().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "/boards/{board_id}/cards",
            "/boards/{board_id}/cards/stats",
            "/boards/{board_id}/cards/{pk}",
            "/boards/{board_id}/cards/{pk}/publish",
            "/boards/{board_id}/cards/{pk}/shout",
            "/boards/{board_id}/cards/{pk}/stamp",
        ]
    );
    let params = |path: &str| -> Vec<String> {
        paths[path]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        params("/boards/{board_id}/cards/{pk}/shout"),
        ["pk", "board_id"]
    );
    assert_eq!(params("/boards/{board_id}/cards"), ["board_id"]);
    let collection = &paths["/boards/{board_id}/cards"];
    assert!(
        collection["delete"]["responses"]["204"].is_object(),
        "{collection}"
    );
    // The parent's check answers on every route, the list too.
    for code in ["400", "404"] {
        assert!(
            collection["get"]["responses"][code].is_object(),
            "{code}: {collection}"
        );
        assert!(
            collection["post"]["responses"][code].is_object(),
            "{code}: {collection}"
        );
    }
    assert!(
        collection["get"]["responses"]["403"].is_null(),
        "{collection}"
    );
    let stats = &paths["/boards/{board_id}/cards/stats"]["get"];
    assert_eq!(stats["operationId"], "stats_card");
    assert_eq!(
        stats["requestBody"]["content"]["application/json"]["schema"]["type"],
        "integer"
    );
    let publish = &paths["/boards/{board_id}/cards/{pk}/publish"];
    assert!(publish["post"]["responses"]["404"].is_object(), "{publish}");

    // One name on two methods still gives two operation ids.
    let ok = |_: DetailCtx<Card>| async move { Ok::<_, HookError>("") };
    let twice = ViewSet::for_model(Card::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .detail_action(RouteAction::new("report", Method::GET), ok)
        .detail_action(
            RouteAction::new("report", Method::POST).throttle(ThrottleRule::new(1, 60)),
            ok,
        )
        .openapi_paths("/cards", "Card");
    let report = serde_json::to_value(&twice[2].1).unwrap();
    assert_eq!(report["get"]["operationId"], "get_report_card");
    assert_eq!(report["post"]["operationId"], "post_report_card");
    assert!(report["get"]["responses"]["429"].is_null(), "{report}");
    // The throttle's answer has a known body; a 404 may be the handler's own.
    let answers = &report["post"]["responses"];
    assert!(answers["429"]["content"].is_object(), "{answers}");
    assert!(answers["404"].is_object(), "{answers}");
    assert!(answers["404"]["content"].is_null(), "{answers}");
    assert!(report["post"]["responses"]["429"].is_object(), "{report}");

    let gated = ViewSet::for_model(Card::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .nested_under(
            Nested::new(Board::SCHEMA, "board")
                .parent_unfiltered()
                .parent_perms(["board.see"]),
        )
        .openapi_paths("/boards/{board_id}/cards", "Card");
    let list = serde_json::to_value(gated[0].1.get.as_ref().unwrap()).unwrap();
    assert!(list["responses"]["403"].is_object(), "{list}");
}
