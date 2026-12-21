//! Extra routes on a ViewSet: actions on a row or the list, a ViewSet nested
//! under a parent row, and a bulk delete, on every backend and in both
//! tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy"))]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, request::Parts, Method, Request};
use axum::Json;
use rustango::api::viewset::{
    DetailCtx, HookError, ListCtx, Nested, OnMissing, RouteAction, ThrottleRule, ViewSet,
    ViewSetFilter, ViewSetPerms, WriteCtx, WriteHooks,
};
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::{Column as _, Filter, Model as _, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::http::api_errors::ApiError;
use rustango::sql::{Auto, CounterPool as _, FetcherPool as _, ForeignKey, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model};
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
    use rustango::testkit::matrix::{drop_table, fresh_table};
    rustango::testkit::migrate_framework(pool)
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

async fn send(app: &axum::Router, line: &str, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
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
async fn counted(app: &axum::Router, line: &str) -> (u16, usize) {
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
        let (status, _) = send(&app, &format!("GET /cards/{hidden}/shout"), &[], Value::Null).await;
        assert_eq!(status, 404, "card {hidden}");
    }
    assert_eq!(SHOUTED.load(Ordering::SeqCst), before + 1, "ran for card 1 only");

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
}

/// A signed-in member granted `codes` (full codenames).
async fn member(pool: &Pool, codes: &[&str]) -> AuthenticatedUser {
    let mut u = rustango::testkit::user();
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

fn gated(pool: &Pool, who: Option<AuthenticatedUser>) -> axum::Router {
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
        .router("/cards", pool.clone());
    match who {
        Some(who) => vs.layer(axum::Extension(who)),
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
    let (status, _) = send(&app, "GET /boards/2/cards/5/shout", &[("x-user", "8")], Value::Null).await;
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
    let (status, _) = send(&app, &format!("DELETE /boards/1/cards?id__in={id}"), &[], Value::Null).await;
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

/// A child with codenames needs the parent's `view` codename too.
async fn nested_checks_the_parents_codename(pool: &Pool) {
    let cn = |c: &str| vec![format!("vrt_card.{c}")];
    let app = |who: AuthenticatedUser| {
        let vs = ViewSet::for_model(Card::SCHEMA, &["id", "slug"])
            .permissions(ViewSetPerms::default().with_list(cn("view")).with_retrieve(cn("view")))
            .read_only();
        under_boards(vs)
            .router("/boards/{board_id}/cards", pool.clone())
            .layer(axum::Extension(who))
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
        self.0.lock().unwrap().push(format!("missing {}", keys.join(",")));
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
    assert_eq!(card_ids(pool).await, [2, 4, 5, 7]);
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
        bulk_delete_is_all_or_nothing,
        bulk_delete_skips_when_the_hook_says_so,
        bulk_delete_runs_a_fixed_number_of_queries,
        bulk_delete_by_lookup_and_soft_delete,
        two_bulk_deletes_share_keys,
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
        .layer(axum::Extension(Arc::clone(&ctx)));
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
        .layer(axum::Extension(ctx));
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
                .list_action(RouteAction::new("go", Method::GET), |_: ListCtx<Card>| {
                    async move { Ok::<_, HookError>("") }
                }),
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
        (plain().allow_anonymous().bulk_destroy(0), "/x", "takes 1 to 1000"),
        (plain().allow_anonymous().bulk_destroy(1001), "/x", "takes 1 to 1000"),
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
        RouteAction::new("stats", Method::GET).request::<i64>().response::<i64>(),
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
    assert_eq!(params("/boards/{board_id}/cards/{pk}/shout"), ["pk", "board_id"]);
    assert_eq!(params("/boards/{board_id}/cards"), ["board_id"]);
    let collection = &paths["/boards/{board_id}/cards"];
    assert!(collection["delete"]["responses"]["204"].is_object(), "{collection}");
    // The parent's check answers on every route, the list too.
    for code in ["400", "404"] {
        assert!(collection["get"]["responses"][code].is_object(), "{code}: {collection}");
        assert!(collection["post"]["responses"][code].is_object(), "{code}: {collection}");
    }
    assert!(collection["get"]["responses"]["403"].is_null(), "{collection}");
    let stats = &paths["/boards/{board_id}/cards/stats"]["get"];
    assert_eq!(stats["operationId"], "stats_card");
    assert_eq!(stats["requestBody"]["content"]["application/json"]["schema"]["type"], "integer");
    let publish = &paths["/boards/{board_id}/cards/{pk}/publish"];
    assert!(publish["post"]["responses"]["404"].is_object(), "{publish}");

    let gated = ViewSet::for_model(Card::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .nested_under(
            Nested::new(Board::SCHEMA, "board").parent_unfiltered().parent_perms(["board.see"]),
        )
        .openapi_paths("/boards/{board_id}/cards", "Card");
    let list = serde_json::to_value(gated[0].1.get.as_ref().unwrap()).unwrap();
    assert!(list["responses"]["403"].is_object(), "{list}");
}
