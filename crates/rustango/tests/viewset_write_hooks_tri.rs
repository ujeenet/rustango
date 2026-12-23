//! App code inside a ViewSet's write: its order, its transaction, the checks
//! made again after it, and the async serializer check, on every backend.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "serializer"))]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, request::Parts, Request};
use rustango::api::serializer::ValidateCtx;
use rustango::api::viewset::{HookError, ViewSet, ViewSetFilter, WriteCtx, WriteHooks, WritePin};
use rustango::core::{Column as _, Filter, Model as _, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::http::api_errors::ApiError;
use rustango::sql::{
    Auto, CounterPool as _, DialectKind, FetcherPool as _, FetcherTx as _, ForeignKey, Pool,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model, Serializer};
use serde_json::{json, Value};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vwh_post", audit(track = "title"))]
#[rustango(app = "vs_write_hooks_tri")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub title: String,
    /// Never in the API: only a hook fills it.
    #[rustango(max_length = 20, default = "''")]
    pub slug: String,
    #[rustango(max_length = 8, default = "'eu'")]
    pub area: String,
    #[rustango(default = "7")]
    pub owner_id: i64,
    #[rustango(max_length = 20, default = "''")]
    pub api_token: String,
    pub topic: Option<ForeignKey<Topic>>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vwh_topic")]
#[rustango(app = "vs_write_hooks_tri")]
pub struct Topic {
    #[rustango(primary_key)]
    pub id: i64,
    pub open: bool,
}

/// What a hook writes next to the row.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vwh_log")]
#[rustango(app = "vs_write_hooks_tri")]
pub struct Log {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 60)]
    pub note: String,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, Post::SCHEMA.table).await;
    fresh_table::<Topic>(pool).await;
    fresh_table::<Post>(pool).await;
    fresh_table::<Log>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit");
    seed(pool, "").await;
}

async fn seed(pool: &Pool, tag: &str) {
    for (id, open) in [(1, true), (2, false)] {
        Topic { id, open }.insert(pool).await.expect("topic");
    }
    for title in ["one", "two"] {
        Post {
            id: Auto::Unset,
            title: format!("{tag}{title}"),
            slug: String::new(),
            area: "eu".into(),
            owner_id: 7,
            api_token: String::new(),
            topic: None,
            deleted_at: None,
        }
        .insert(pool)
        .await
        .expect("post");
    }
}

/// Hooks that log each call and do what the `x-do` header says.
#[derive(Clone, Default)]
struct Hooks {
    seen: Arc<Mutex<Vec<String>>>,
    /// Both sides of a deadlock hold their first lock before the second.
    meet: Option<Arc<tokio::sync::Barrier>>,
}

impl Hooks {
    fn say(&self, what: impl Into<String>) {
        self.seen.lock().unwrap().push(what.into());
    }

    fn taken(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }

    async fn at(&self, stage: &str, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        let old = ctx.old().map_or("-", |p| p.title.as_str());
        let key = ctx
            .key()
            .map_or("-".to_owned(), SqlValue::to_display_string);
        self.say(format!("{stage} old={old} key={key}"));
        Log {
            id: Auto::Unset,
            note: stage.to_owned(),
        }
        .insert_tx(ctx.tx())
        .await?;
        let told = ctx.parts().headers.get("x-do").map(|v| v.to_str().unwrap());
        let Some((when, what)) = told.and_then(|v| v.split_once(':')) else {
            return Ok(());
        };
        if when != stage {
            return Ok(());
        }
        let post = ctx.old().map(|p| p.id.clone());
        match what {
            "refuse" => {
                return Err(ApiError::conflict("not now")
                    .with_details(json!({"stage": stage}))
                    .into())
            }
            "query" => {
                let sql = "SELECT * FROM vwh_gone";
                rustango::sql::raw_execute_tx(sql, Vec::new(), ctx.tx()).await?;
            }
            "busy" => {
                let lost = rustango::sql::sqlx::Error::PoolTimedOut;
                return Err(rustango::sql::ExecError::Driver(lost).into());
            }
            "locked" => {
                let row = Post::objects().filter("id", 1_i64).nowait();
                row.silent_on_sqlite().fetch_tx(ctx.tx()).await?;
            }
            "late" => ctx.after_commit(async { Err::<(), _>("the mail server is down") }),
            "long" => ctx.set(Post::title, "x".repeat(21))?,
            "closed_topic" => ctx.set(Post::topic, Some(ForeignKey::new(2)))?,
            "owner" => ctx.set(Post::owner_id, 8)?,
            "token" => ctx.set(Post::api_token, "t")?,
            "deleted" => ctx.set(Post::deleted_at, Some(chrono::Utc::now()))?,
            "key" => ctx.set(Post::id, 99)?,
            "title" => ctx.set(Post::title, "hooked")?,
            "move" => {
                let moved = Post::objects().where_(Post::area.eq("eu"));
                let query = moved.update().set("area", "us").compile();
                let query = query.map_err(rustango::sql::ExecError::from)?;
                rustango::sql::update_tx(&query, ctx.tx()).await?;
            }
            "slow" => tokio::time::sleep(Duration::from_secs(30)).await,
            "nap" => tokio::time::sleep(Duration::from_millis(150)).await,
            "cross" => {
                let mine = post.and_then(|id| id.get().copied()).unwrap();
                let first = !self.seen.lock().unwrap().iter().any(|s| s == "crossed");
                for id in [mine, 3 - mine] {
                    let topic = Topic::objects().where_(Topic::id.eq(id));
                    topic
                        .update()
                        .set("open", true)
                        .execute_on(ctx.tx())
                        .await?;
                    if let Some(meet) = self.meet.as_ref().filter(|_| first && id == mine) {
                        meet.wait().await;
                    }
                }
                self.say("crossed");
            }
            other => panic!("x-do {other}"),
        }
        Ok(())
    }
}

impl WriteHooks for Hooks {
    type Model = Post;

    async fn before_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        if let Some(title) = ctx.get(Post::title)? {
            ctx.set(Post::slug, title.replace(' ', "-"))?;
        }
        let (seen, pool) = (self.clone(), ctx.parts().extensions.get::<Pool>().cloned());
        ctx.after_commit(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let rows = match pool {
                Some(pool) => Log::objects().count(&pool).await?,
                None => -1,
            };
            seen.say(format!("after_commit logs={rows}"));
            Ok::<_, rustango::sql::ExecError>(())
        });
        self.at("before_save", ctx).await
    }

    async fn after_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        self.at("after_save", ctx).await
    }

    async fn before_delete(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        self.at("before_delete", ctx).await
    }

    async fn after_delete(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        self.at("after_delete", ctx).await
    }
}

/// Only rows of the caller's area, and every row belongs to owner 7.
struct Area;

impl ViewSetFilter for Area {
    fn filter(&self, _: &HashMap<String, String>, _: &'static ModelSchema) -> Vec<WhereExpr> {
        vec![WhereExpr::Predicate(Filter::new(
            "area",
            Op::Eq,
            SqlValue::from("eu"),
        ))]
    }

    fn write_pins(&self, _: &Parts, _: &'static ModelSchema) -> Vec<WritePin> {
        vec![WritePin::field("owner_id", 7_i64)]
    }
}

fn open_topics(_: &HashMap<String, String>, _: &'static ModelSchema) -> Vec<WhereExpr> {
    vec![WhereExpr::Predicate(Filter::new(
        "open",
        Op::Eq,
        SqlValue::from(true),
    ))]
}

fn posts() -> ViewSet {
    ViewSet::for_model(Post::SCHEMA, &["id", "title", "topic"])
        .allow_anonymous()
        .filter_backend(Area)
        .related_filter("topic", open_topics)
}

fn app(hooks: &Hooks, pool: &Pool) -> axum::Router {
    posts()
        .write_hooks(hooks.clone())
        .hook_timeout(Duration::from_millis(1500))
        .router("/posts", pool.clone())
        .layer(axum::Extension(pool.clone()))
}

async fn send(app: &axum::Router, line: &str, told: &str, body: Value) -> (u16, Value) {
    send_to(app, None, line, told, body).await
}

async fn send_to(
    app: &axum::Router,
    org: Option<&str>,
    line: &str,
    told: &str,
    body: Value,
) -> (u16, Value) {
    let (method, uri) = line.split_once(' ').unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if !told.is_empty() {
        req = req.header("x-do", told);
    }
    if let Some(org) = org {
        req = req.header("x-org", org);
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Every title in key order, trashed rows marked, and the logged rows.
async fn stored(pool: &Pool) -> (Vec<String>, i64) {
    let rows = Post::objects()
        .with_trashed()
        .order_by(Post::id.asc())
        .fetch(pool)
        .await
        .unwrap();
    let titles = rows.iter().map(|p| {
        format!(
            "{}{}",
            p.title,
            if p.deleted_at.is_some() { "!" } else { "" }
        )
    });
    (titles.collect(), Log::objects().count(pool).await.unwrap())
}

async fn audited(pool: &Pool) -> i64 {
    rustango::orm::audit::AuditLog::objects()
        .where_(rustango::orm::audit::AuditLog::entity_table.eq("vwh_post"))
        .count(pool)
        .await
        .unwrap()
}

async fn hooks_run_in_order_around_every_write(pool: &Pool) {
    let hooks = Hooks::default();
    let app = app(&hooks, pool);
    let (status, v) = send(&app, "POST /posts", "", json!({"title": "a b"})).await;
    assert_eq!((status, &v["title"]), (201, &json!("a b")), "{v}");
    assert_eq!(
        hooks.taken(),
        [
            "before_save old=- key=-",
            "after_save old=- key=3",
            "after_commit logs=2"
        ],
        "the answer waited for the commit work, which sees the rows"
    );
    let made = Post::objects()
        .where_(Post::id.eq(3))
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(made[0].slug, "a-b", "a hook sets a column the API hides");

    for (line, body) in [
        ("PUT /posts/1", json!({"title": "uno"})),
        ("PATCH /posts/1", json!({"title": "un"})),
    ] {
        let (status, v) = send(&app, line, "", body.clone()).await;
        assert_eq!((status, &v["title"]), (200, &body["title"]), "{line}: {v}");
        let seen = hooks.taken();
        let old = if line.starts_with("PUT") {
            "one"
        } else {
            "uno"
        };
        assert_eq!(seen[0], format!("before_save old={old} key=1"));
        assert_eq!(seen[1], format!("after_save old={old} key=1"));
        assert!(seen[2].starts_with("after_commit"), "{seen:?}");
    }

    // Nothing to store: the hooks still run, and may store something.
    let (status, v) = send(&app, "PATCH /posts/1", "", json!({})).await;
    assert_eq!((status, &v["title"]), (200, &json!("un")), "{v}");
    assert_eq!(hooks.taken().len(), 3);
    let (status, v) = send(&app, "PATCH /posts/1", "before_save:title", json!({})).await;
    assert_eq!((status, &v["title"]), (200, &json!("hooked")), "{v}");
    hooks.taken();

    // Work that fails after the commit is logged; the row is saved.
    let (status, v) = send(&app, "PATCH /posts/1", "after_save:late", json!({})).await;
    assert_eq!((status, &v["title"]), (200, &json!("hooked")), "{v}");
    hooks.taken();

    let (status, _) = send(&app, "DELETE /posts/1", "", Value::Null).await;
    assert_eq!(status, 204);
    assert_eq!(
        hooks.taken(),
        [
            "before_delete old=hooked key=1",
            "after_delete old=hooked key=1"
        ]
    );

    // A bulk create: every `before_save`, the inserts, every `after_save`.
    let (status, v) = send(
        &app,
        "POST /posts",
        "",
        json!([{"title": "x"}, {"title": "y"}]),
    )
    .await;
    assert_eq!(status, 201, "{v}");
    let seen = hooks.taken();
    assert_eq!(
        seen[..4],
        [
            "before_save old=- key=-",
            "before_save old=- key=-",
            "after_save old=- key=4",
            "after_save old=- key=5"
        ]
    );
    assert_eq!(seen.len(), 6, "{seen:?}");
    assert_eq!(stored(pool).await.0, ["hooked!", "two", "a b", "x", "y"]);
}

/// Each way to fail, at each stage: its own answer, and nothing is kept.
async fn a_failed_hook_undoes_the_whole_write(pool: &Pool) {
    let hooks = Hooks::default();
    let app = app(&hooks, pool);
    let before = (stored(pool).await, audited(pool).await);
    let one = json!({"title": "new"});
    let two = json!([{"title": "n1"}, {"title": "n2"}]);
    for (line, body, stages) in [
        ("POST /posts", &one, ["before_save", "after_save"]),
        ("POST /posts", &two, ["before_save", "after_save"]),
        ("PUT /posts/1", &one, ["before_save", "after_save"]),
        ("PATCH /posts/1", &one, ["before_save", "after_save"]),
        (
            "DELETE /posts/1",
            &Value::Null,
            ["before_delete", "after_delete"],
        ),
    ] {
        for stage in stages {
            let (status, v) = send(&app, line, &format!("{stage}:refuse"), body.clone()).await;
            assert_eq!(status, 409, "{line} {stage}: {v}");
            assert_eq!(v["message"], "not now", "sent as it is");
            assert_eq!(v["details"]["stage"], stage);
            let (status, v) = send(&app, line, &format!("{stage}:query"), body.clone()).await;
            assert_eq!(status, 500, "{line} {stage}: {v}");
            assert!(!v.to_string().contains("vwh_"), "{v}");
            let (status, v) = send(&app, line, &format!("{stage}:busy"), body.clone()).await;
            assert_eq!(status, 503, "a lost conflict, {line} {stage}: {v}");
            let seen = hooks.taken();
            assert!(seen.iter().any(|s| s.starts_with(stage)), "{seen:?}");
            assert!(!seen.iter().any(|s| s.contains("commit")), "{seen:?}");
            let now = (stored(pool).await, audited(pool).await);
            assert_eq!(now, before, "{line} {stage}");
        }
    }
}

/// A hook's query that misses a lock is a lost conflict. SQLite has no row locks.
async fn a_lock_a_hook_misses_is_a_503(pool: &Pool) {
    if pool.dialect().kind() == DialectKind::Sqlite {
        return;
    }
    let app = app(&Hooks::default(), pool);
    let mut held = rustango::sql::transaction_pool(pool).await.unwrap();
    let row = Post::objects().filter("id", 1_i64).select_for_update();
    assert_eq!(row.fetch_tx(&mut held).await.unwrap().len(), 1);
    let new = json!({"title": "new"});
    let (status, v) = send(&app, "POST /posts", "before_save:locked", new).await;
    held.rollback().await.unwrap();
    assert_eq!(status, 503, "{v}");
}

/// What a hook stores passes the same rules as what a client sends.
async fn values_a_hook_sets_are_checked_again(pool: &Pool) {
    let hooks = Hooks::default();
    let app = app(&hooks, pool);
    let before = stored(pool).await;
    for (line, body) in [
        ("POST /posts", json!({"title": "n"})),
        ("POST /posts", json!([{"title": "n"}])),
        ("PATCH /posts/1", json!({"title": "n"})),
        ("PATCH /posts/1", json!({})),
    ] {
        let mut cases = vec![
            ("long", 422, Some("title")),
            ("closed_topic", 422, Some("topic")),
            ("owner", 500, None),
            ("token", 500, None),
            ("deleted", 500, None),
        ];
        if line.starts_with("PATCH") {
            cases.push(("key", 500, None));
        }
        for (what, want, field) in cases {
            let told = format!("before_save:{what}");
            let (status, v) = send(&app, line, &told, body.clone()).await;
            assert_eq!(status, want, "{line} {what}: {v}");
            if let Some(field) = field {
                assert!(v["details"][field].is_array(), "{line} {what}: {v}");
            }
            let (status, v) = send(&app, line, "after_save:title", body.clone()).await;
            assert_eq!(status, 500, "only before_save may set: {v}");
            assert_eq!(stored(pool).await, before, "{line} {what}");
        }
    }
    let (status, v) = send(&app, "PATCH /posts/1", "", json!({"topic": 1})).await;
    assert_eq!((status, &v["topic"]), (200, &json!(1)), "{v}");
    // A link the API does not show is checked as well.
    let hidden = ViewSet::for_model(Post::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .related_filter("topic", open_topics)
        .write_hooks(hooks)
        .router("/posts", pool.clone());
    for line in ["POST /posts", "PATCH /posts/1"] {
        let body = json!({"title": "one"});
        let (status, v) = send(&hidden, line, "before_save:closed_topic", body).await;
        assert_eq!(status, 422, "{line}: {v}");
    }
}

/// App code that moves the row out of the caller's reach is refused.
async fn a_row_moved_out_of_reach_is_refused(pool: &Pool) {
    let app = app(&Hooks::default(), pool);
    let before = stored(pool).await;
    for (line, body) in [
        ("POST /posts", json!({"title": "n"})),
        ("POST /posts", json!([{"title": "n"}])),
        ("PUT /posts/1", json!({"title": "n"})),
        ("PATCH /posts/1", json!({})),
    ] {
        let (status, v) = send(&app, line, "after_save:move", body).await;
        assert_eq!(status, 403, "{line}: {v}");
        assert_eq!(stored(pool).await, before, "{line}");
    }
    let (status, _) = send(&app, "DELETE /posts/1", "before_delete:move", Value::Null).await;
    assert_eq!(status, 404);
    assert_eq!(stored(pool).await, before);
}

/// Inside an open block the work waits for the block's commit, and goes
/// with its rollback.
async fn after_commit_waits_for_the_outer_commit(pool: &Pool) {
    let hooks = Hooks::default();
    let app = app(&hooks, pool);
    for keep in [false, true] {
        let (router, seen) = (app.clone(), hooks.clone());
        let done: Result<(), rustango::sql::ExecError> = rustango::atomic!(pool, |_tx| {
            let (status, v) = send(&router, "POST /posts", "", json!({"title": "in"})).await;
            assert_eq!(status, 201, "{v}");
            let so_far = seen.taken();
            assert!(!so_far.iter().any(|s| s.contains("commit")), "{so_far:?}");
            if keep {
                Ok(())
            } else {
                Err(rustango::sql::ExecError::Driver(
                    rustango::sql::sqlx::Error::RowNotFound,
                ))
            }
        })
        .await;
        assert_eq!(done.is_ok(), keep);
        let seen = hooks.taken();
        assert_eq!(seen.len(), usize::from(keep), "{seen:?}");
        assert_eq!(stored(pool).await.0.len(), 2 + usize::from(keep));
    }
}

/// A hook past its limit: the write is undone and the answer comes at once.
async fn a_slow_hook_is_cut_off(pool: &Pool) {
    let app = app(&Hooks::default(), pool);
    let before = stored(pool).await;
    for (line, told, body) in [
        ("POST /posts", "before_save:slow", json!({"title": "n"})),
        ("PATCH /posts/1", "after_save:slow", json!({"title": "n"})),
        ("DELETE /posts/1", "after_delete:slow", Value::Null),
    ] {
        let began = std::time::Instant::now();
        let (status, v) = send(&app, line, told, body).await;
        assert_eq!(status, 503, "{line}: {v}");
        assert!(began.elapsed() < Duration::from_secs(10), "{line}");
    }
    let (status, _) = send(&app, "PATCH /posts/1", "", json!({"title": "one"})).await;
    assert_eq!(status, 200, "its lock is gone");
    assert_eq!(stored(pool).await.0, before.0);
}

/// `pool`'s server through a pool of two connections.
async fn pool_of_two(pool: &Pool) -> Pool {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::PgPoolOptions::new()
                .max_connections(2)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::MySqlPoolOptions::new()
                .max_connections(2)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        _ => unreachable!("SQLite writes one at a time"),
    }
}

/// A hooked write takes no second connection while it holds one.
async fn four_slow_writes_finish_on_two_connections(pool: &Pool) {
    if pool.dialect().kind() == DialectKind::Sqlite {
        return;
    }
    let app = app(&Hooks::default(), &pool_of_two(pool).await);
    let line = [
        "POST /posts",
        "PATCH /posts/1",
        "POST /posts",
        "PATCH /posts/2",
    ];
    let sent = line.map(|line| {
        let body = json!({"title": line, "topic": 1});
        let app = app.clone();
        async move { send(&app, line, "after_save:nap", body).await }
    });
    let [a, b, c, d] = sent;
    let all = async { tokio::join!(a, b, c, d) };
    let (a, b, c, d) = tokio::time::timeout(Duration::from_secs(20), all)
        .await
        .expect("a write waited for a connection another one held");
    assert_eq!([a.0, b.0, c.0, d.0], [201, 200, 201, 200], "{a:?} {b:?}");
}

/// The database breaks a deadlock by undoing one write: it runs once more.
async fn a_deadlocked_write_runs_again(pool: &Pool) {
    if pool.dialect().kind() == DialectKind::Sqlite {
        return;
    }
    let hooks = Hooks {
        meet: Some(Arc::new(tokio::sync::Barrier::new(2))),
        ..Hooks::default()
    };
    let app = app(&hooks, pool);
    let (a, b) = tokio::join!(
        send(
            &app,
            "PATCH /posts/1",
            "before_save:cross",
            json!({"title": "n1"})
        ),
        send(
            &app,
            "PATCH /posts/2",
            "before_save:cross",
            json!({"title": "n2"})
        ),
    );
    assert_eq!((a.0, b.0), (200, 200), "{a:?} {b:?}");
    let seen = hooks.taken();
    let count = |what: &str| seen.iter().filter(|s| s.starts_with(what)).count();
    assert_eq!(count("before_save"), 3, "one ran twice: {seen:?}");
    assert_eq!(
        count("after_commit"),
        2,
        "the undone run's work is dropped: {seen:?}"
    );
    assert_eq!(stored(pool).await, (vec!["n1".into(), "n2".into()], 4));
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate_in = "title_is_free")]
struct PostIn {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    #[serializer(min_length = 2)]
    pub title: String,
    pub topic: Option<ForeignKey<Topic>>,
}

impl PostIn {
    async fn title_is_free(&self, ctx: &mut ValidateCtx<'_>) -> Result<(), ApiError> {
        assert!(ctx.user_id().is_none() && !ctx.is_superuser());
        if self.title == "broken" {
            let failed: Result<(), _> = Err(rustango::sql::ExecError::Driver(
                rustango::sql::sqlx::Error::RowNotFound,
            ));
            failed.map_err(|e| ApiError::internal(e.to_string()))?;
        }
        let mut same = Post::objects().where_(Post::title.eq(self.title.clone()));
        if let Some(SqlValue::I64(id)) = ctx.key() {
            same = same.where_(Post::id.ne(*id));
        }
        let taken = same
            .count_on(ctx.tx())
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if taken > 0 {
            return Err(ApiError::validation("invalid input").with_details(json!({
                "title": ["is taken"],
                "topic": self.topic,
            })));
        }
        Ok(())
    }
}

/// The async check runs in the write's transaction, on the whole row.
async fn validate_in_sees_the_transaction(pool: &Pool) {
    let app = posts()
        .serializer::<PostIn>()
        .router("/posts", pool.clone());
    let (status, v) = send(&app, "PATCH /posts/1", "", json!({"topic": 1})).await;
    assert_eq!(status, 200, "its own title is not taken: {v}");
    for (line, body, topic) in [
        ("POST /posts", json!({"title": "two"}), Value::Null),
        (
            "POST /posts",
            json!([{"title": "ok"}, {"title": "two"}]),
            Value::Null,
        ),
        (
            "PUT /posts/1",
            json!({"title": "two", "topic": null}),
            Value::Null,
        ),
        // `topic` is the stored one: a PATCH checks the row as it will be.
        ("PATCH /posts/1", json!({"title": "two"}), json!(1)),
    ] {
        let (status, v) = send(&app, line, "", body).await;
        assert_eq!(status, 422, "{line}: {v}");
        assert_eq!(v["details"]["title"], json!(["is taken"]), "{line}: {v}");
        assert_eq!(v["details"]["topic"], topic, "{line}: {v}");
    }
    let (status, v) = send(&app, "POST /posts", "", json!({"title": "broken"})).await;
    assert_eq!(status, 500, "{v}");
    let (status, v) = send(&app, "POST /posts", "", json!({"title": "t"})).await;
    assert_eq!(status, 422, "the plain checks come first: {v}");
    assert_eq!(
        v["details"]["title"].as_array().map(Vec::len),
        Some(1),
        "{v}"
    );
    assert_ne!(v["details"]["title"], json!(["is taken"]), "{v}");
    assert_eq!(stored(pool).await.0, ["one", "two"]);
    let (status, v) = send(&app, "POST /posts", "", json!({"title": "free"})).await;
    assert_eq!(status, 201, "{v}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        hooks_run_in_order_around_every_write,
        a_failed_hook_undoes_the_whole_write,
        a_lock_a_hook_misses_is_a_503,
        values_a_hook_sets_are_checked_again,
        a_row_moved_out_of_reach_is_refused,
        after_commit_waits_for_the_outer_commit,
        a_slow_hook_is_cut_off,
        four_slow_writes_finish_on_two_connections,
        a_deadlocked_write_runs_again,
        validate_in_sees_the_transaction,
    ],
}

/// A hook's own writes land in the routed tenant, in both tenant modes.
async fn a_hook_writes_to_its_own_tenant<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[
        Topic::SCHEMA,
        Post::SCHEMA,
        Log::SCHEMA,
        rustango::orm::audit::AuditLog::SCHEMA,
    ])
    .await
    .expect("tables");
    for side in [Side::A, Side::B] {
        let pool = tt.pool(side).await.expect("pool");
        seed(&pool, "").await;
    }
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let hooks = Hooks::default();
    let app = posts()
        .serializer::<PostIn>()
        .write_hooks(hooks.clone())
        .tenant_router("/posts")
        .layer(axum::Extension(ctx));
    let b = Some(tt.slug(Side::B));
    let (status, v) = send_to(
        &app,
        b,
        "POST /posts",
        "after_save:refuse",
        json!({"title": "no"}),
    )
    .await;
    assert_eq!(status, 409, "{v}");
    let (status, v) = send_to(&app, b, "POST /posts", "", json!({"title": "new"})).await;
    assert_eq!(status, 201, "{v}");
    let (status, v) = send_to(&app, b, "PATCH /posts/1", "", json!({"title": "uno"})).await;
    assert_eq!(status, 200, "{v}");
    let (status, _) = send_to(&app, b, "DELETE /posts/2", "", Value::Null).await;
    assert_eq!(status, 204);
    // Free in A: the check reads the routed tenant.
    let a = Some(tt.slug(Side::A));
    let (status, v) = send_to(&app, a, "PATCH /posts/1", "", json!({"title": "new"})).await;
    assert_eq!(status, 200, "{v}");
    let of = |side| async move { stored(&tt.pool(side).await.unwrap()).await };
    assert_eq!(
        of(Side::A).await,
        (vec!["new".to_owned(), "two".to_owned()], 2)
    );
    assert_eq!(
        of(Side::B).await,
        (
            vec!["uno".to_owned(), "two!".to_owned(), "new".to_owned()],
            6
        )
    );
}

rustango::two_tenants_test! {
    scenarios: [a_hook_writes_to_its_own_tenant],
}

#[cfg(feature = "sqlite")]
#[tokio::test]
#[should_panic(expected = "write_hooks are for `vwh_post`")]
async fn hooks_of_another_model_do_not_mount() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let _ = ViewSet::for_model(Topic::SCHEMA, &["id"])
        .allow_anonymous()
        .write_hooks(Hooks::default())
        .router("/topics", pool);
}

#[test]
#[should_panic(expected = "hook_timeout(0)")]
fn a_zero_hook_limit_is_refused() {
    let _ = posts().hook_timeout(Duration::ZERO);
}
