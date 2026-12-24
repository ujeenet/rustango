//! Item routes keyed by a lookup field, a PUT that creates, and a singleton
//! route, on every backend and in both tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy"))]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, request::Parts, Request};
use rustango::api::viewset::{
    HookError, ViewSet, ViewSetFilter, ViewSetPerms, ViewSetThrottle, WriteCtx, WriteHooks,
    WritePin,
};
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::{Column as _, Filter, Model as _, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::sql::{Auto, DialectKind, FetcherPool as _, Pool};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model};
use serde_json::{json, Value};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vik_page", app = "vs_item_key_tri")]
pub struct Page {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(unique, max_length = 40)]
    pub slug: String,
    #[rustango(max_length = 40)]
    pub title: String,
    #[rustango(default = "7")]
    pub owner_id: i64,
}

/// A key the client picks.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vik_code", app = "vs_item_key_tri")]
pub struct Code {
    #[rustango(primary_key, max_length = 16)]
    pub code: String,
    #[rustango(max_length = 40)]
    pub label: String,
}

/// A key the client picks and an exact amount.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vik_rate", app = "vs_item_key_tri")]
pub struct Rate {
    #[rustango(primary_key, max_length = 16)]
    pub code: String,
    pub amount: rust_decimal::Decimal,
}

/// JSON key `path`, model field `slug`.
#[cfg(feature = "serializer")]
#[derive(rustango::Serializer, serde::Deserialize, Default)]
#[serializer(model = Page)]
struct PageByPath {
    #[serializer(source = "slug")]
    pub path: String,
    pub title: String,
}

/// One row per owner.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vik_pref", app = "vs_item_key_tri")]
pub struct Pref {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(unique)]
    pub owner_id: i64,
    #[rustango(max_length = 20)]
    pub theme: String,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::fresh_table;
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    fresh_table::<Page>(pool).await;
    fresh_table::<Code>(pool).await;
    fresh_table::<Pref>(pool).await;
    fresh_table::<Rate>(pool).await;
    seed(pool).await;
}

async fn seed(pool: &Pool) {
    for (slug, title, owner_id) in [
        ("hello", "Hi", 7),
        ("world", "Earth", 7),
        ("secret", "S", 8),
    ] {
        Page {
            id: Auto::Unset,
            slug: slug.into(),
            title: title.into(),
            owner_id,
        }
        .insert(pool)
        .await
        .expect("page");
    }
}

/// Rows of the `x-user` header's owner; `x-user: all` sees every row.
#[derive(Clone)]
struct Owner;

fn owner(parts: &Parts) -> Option<i64> {
    let v = parts.headers.get("x-user")?.to_str().ok()?;
    v.parse().ok()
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
        if parts.headers.get("x-user").is_some_and(|v| v == "all") {
            return Vec::new();
        }
        let id = owner(parts).unwrap_or(7);
        vec![WhereExpr::Predicate(Filter::new(
            "owner_id",
            Op::Eq,
            SqlValue::from(id),
        ))]
    }

    fn write_pins(&self, parts: &Parts, _: &'static ModelSchema) -> Vec<WritePin> {
        vec![WritePin::field("owner_id", owner(parts).unwrap_or(7))]
    }
}

async fn send(
    app: &axum::Router,
    line: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (u16, Value, String) {
    let text = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    send_text(app, line, headers, text).await
}

/// [`send`] with the body's exact text.
async fn send_text(
    app: &axum::Router,
    line: &str,
    headers: &[(&str, &str)],
    body: String,
) -> (u16, Value, String) {
    let (method, uri) = line.split_once(' ').unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req.body(Body::from(body)).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v, location)
}

fn pages() -> ViewSet {
    ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
        .allow_anonymous()
        .filter_backend(Owner)
        .lookup_field("slug")
}

async fn titles(pool: &Pool) -> Vec<(String, String)> {
    let mut rows: Vec<_> = Page::objects()
        .fetch(pool)
        .await
        .expect("pages")
        .into_iter()
        .map(|p| (p.slug, p.title))
        .collect();
    rows.sort();
    rows
}

fn is_mysql(pool: &Pool) -> bool {
    pool.dialect().kind() == DialectKind::Mysql
}

/// The URL names the row by its slug, matched exactly; the primary key no longer works.
async fn a_lookup_field_finds_rows_by_exact_value(pool: &Pool) {
    let app = pages().router("/pages", pool.clone());
    let (status, v, _) = send(&app, "GET /pages/hello", &[], Value::Null).await;
    assert_eq!((status, &v["title"]), (200, &json!("Hi")), "{v}");
    let (status, _, _) = send(&app, "GET /pages/HELLO", &[], Value::Null).await;
    assert_eq!(status, 404, "case must match");
    let (status, _, _) = send(&app, "GET /pages/1", &[], Value::Null).await;
    assert_eq!(status, 404, "the key is the slug now");
    // Found, but outside the caller's scope.
    let (status, _, _) = send(&app, "GET /pages/secret", &[], Value::Null).await;
    assert_eq!(status, 404);
    let (status, _, _) = send(&app, "PATCH /pages/secret", &[], json!({"title": "x"})).await;
    assert_eq!(status, 404);
    let (status, v, _) = send(&app, "PATCH /pages/hello", &[], json!({"title": "Hey"})).await;
    assert_eq!((status, &v["title"]), (200, &json!("Hey")), "{v}");
    let (status, _, _) = send(&app, "DELETE /pages/world", &[], Value::Null).await;
    assert_eq!(status, 204);
    let (status, v, location) = send(
        &app,
        "POST /pages",
        &[],
        json!({"slug": "new one", "title": "N"}),
    )
    .await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(location, "/pages/new%20one");
    // Only MySQL's default collation calls these equal: its unique index refuses.
    let (status, v, _) = send(
        &app,
        "POST /pages",
        &[],
        json!({"slug": "Hello", "title": "C"}),
    )
    .await;
    if is_mysql(pool) {
        assert_eq!(status, 409, "{v}");
    } else {
        assert_eq!(status, 201, "{v}");
        let (_, v, _) = send(&app, "GET /pages/Hello", &[], Value::Null).await;
        assert_eq!(v["title"], "C");
    }
    let (_, v, _) = send(&app, "GET /pages/hello", &[], Value::Null).await;
    assert_eq!(v["title"], "Hey");
    let (status, v, _) = send(&app, "GET /pages/new%20one", &[], Value::Null).await;
    assert_eq!((status, &v["title"]), (200, &json!("N")), "{v}");
}

/// A signed-in member granted `codes`.
async fn member(pool: &Pool, codes: &[&str]) -> AuthenticatedUser {
    let mut u = rustango::testkit::user();
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    u.username = format!("vik{n}");
    u.insert(pool).await.expect("user");
    let id = *u.id.get().expect("pk");
    for cn in codes {
        rustango::auth::permissions::set_user_perm(
            rustango::auth::permissions::Grantor::System,
            rustango::auth::permissions::UserId::new(id),
            &format!("vik_code.{cn}"),
            true,
            pool,
        )
        .await
        .expect("grant");
    }
    AuthenticatedUser::new(UserId::new(id), "member")
}

fn codes(pool: &Pool, who: AuthenticatedUser) -> axum::Router {
    let cn = |c: &str| vec![format!("vik_code.{c}")];
    ViewSet::for_model(Code::SCHEMA, &["code", "label"])
        .permissions(
            ViewSetPerms::default()
                .with_list(cn("view"))
                .with_retrieve(cn("view"))
                .with_create(cn("add"))
                .with_update(cn("change"))
                .with_destroy(cn("delete")),
        )
        .upsert_on_put()
        .router("/codes", pool.clone())
        .layer(axum::Extension(who))
}

async fn labels(pool: &Pool) -> Vec<(String, String)> {
    let mut rows: Vec<_> = Code::objects()
        .fetch(pool)
        .await
        .expect("codes")
        .into_iter()
        .map(|c| (c.code, c.label))
        .collect();
    rows.sort();
    rows
}

/// PUT creates with the create codename, replaces with the update one.
async fn put_creates_a_missing_row(pool: &Pool) {
    let both = codes(pool, member(pool, &["add", "change"]).await);
    let (status, v, location) = send(&both, "PUT /codes/x", &[], json!({"label": "one"})).await;
    assert_eq!((status, location.as_str()), (201, "/codes/x"), "{v}");
    let (status, v, _) = send(&both, "PUT /codes/x", &[], json!({"label": "two"})).await;
    assert_eq!(status, 200, "{v}");
    let (status, v, _) = send(
        &both,
        "PUT /codes/k",
        &[],
        json!({"code": "j", "label": "l"}),
    )
    .await;
    assert_eq!(status, 400, "the body names another key: {v}");
    let (status, _, _) = send(&both, "PUT /codes/k", &[], json!([{"label": "l"}])).await;
    assert_eq!(status, 400, "one object only");
    let (status, _, _) = send(&both, "PATCH /codes/k", &[], json!({"label": "l"})).await;
    assert_eq!(status, 404, "PATCH never creates");

    let change = codes(pool, member(pool, &["change"]).await);
    let (status, _, _) = send(&change, "PUT /codes/y", &[], json!({"label": "y"})).await;
    assert_eq!(status, 404, "no create codename");
    let (status, _, _) = send(&change, "PUT /codes/x", &[], json!({"label": "three"})).await;
    assert_eq!(status, 200);

    let add = codes(pool, member(pool, &["add"]).await);
    let (status, _, _) = send(&add, "PUT /codes/z", &[], json!({"label": "z"})).await;
    assert_eq!(status, 201);
    let (status, _, _) = send(&add, "PUT /codes/x", &[], json!({"label": "four"})).await;
    assert_eq!(status, 403, "no update codename");

    let none = codes(pool, member(pool, &[]).await);
    let (status, _, _) = send(&none, "PUT /codes/q", &[], json!({"label": "q"})).await;
    assert_eq!(status, 403);
    assert_eq!(
        labels(pool).await,
        [
            ("x".to_owned(), "three".to_owned()),
            ("z".to_owned(), "z".to_owned())
        ]
    );
}

/// A key taken from the URL changes no other value: a decimal sent as a
/// number is stored as its text says, with the key in the body or not.
async fn put_keeps_a_decimals_digits(pool: &Pool) {
    let exact = rustango::by_dialect! { pool,
        postgres => true, because "NUMERIC keeps every digit",
        mysql => true, because "DECIMAL(65, 28) keeps these digits",
        sqlite => false, because "NUMERIC affinity keeps 15 digits, no more than an f64",
    };
    let app = ViewSet::for_model(Rate::SCHEMA, &["code", "amount"])
        .allow_anonymous()
        .upsert_on_put()
        .router("/rates", pool.clone());
    let want: rust_decimal::Decimal = "12345678901234567.89".parse().unwrap();
    for (line, body, expected) in [
        ("PUT /rates/a", r#"{"amount":12345678901234567.89}"#, 201),
        ("PUT /rates/a", r#"{"amount":12345678901234567.89}"#, 200),
        (
            "PUT /rates/b",
            r#"{"code":"b","amount":12345678901234567.89}"#,
            201,
        ),
    ] {
        let (status, v, _) = send_text(&app, line, &[], body.to_owned()).await;
        assert_eq!(status, expected, "{line} {body}: {v}");
        if exact.value {
            for r in Rate::objects().fetch(pool).await.expect("rates") {
                assert_eq!(r.amount, want, "{line} {body}: {}", r.code);
            }
        }
    }
}

/// A PUT whose body names another key than its URL is a 400 and renames
/// nothing; a PATCH may still change a lookup field.
async fn a_put_never_renames_its_row(pool: &Pool) {
    let plain = pages().router("/pages", pool.clone());
    let upsert = pages().upsert_on_put().router("/pages", pool.clone());
    for app in [&plain, &upsert] {
        let body = json!({"slug": "other", "title": "T"});
        let (status, v, _) = send(app, "PUT /pages/hello", &[], body).await;
        assert_eq!(status, 400, "{v}");
        assert!(v.to_string().contains("`slug` must match the URL"), "{v}");
        let body = json!({"slug": "hello", "title": "Same"});
        let (status, v, _) = send(app, "PUT /pages/hello", &[], body).await;
        assert_eq!((status, &v["title"]), (200, &json!("Same")), "{v}");
    }
    let body = json!({"slug": "renamed"});
    let (status, v, _) = send(&plain, "PATCH /pages/hello", &[], body).await;
    assert_eq!((status, &v["slug"]), (200, &json!("renamed")), "{v}");

    let codes = ViewSet::for_model(Code::SCHEMA, &["code", "label"])
        .allow_anonymous()
        .upsert_on_put()
        .router("/codes", pool.clone());
    send(&codes, "PUT /codes/a", &[], json!({"label": "l"})).await;
    let body = json!({"code": "b", "label": "l"});
    let (status, v, _) = send(&codes, "PUT /codes/a", &[], body).await;
    assert_eq!(status, 400, "a primary key too: {v}");
}

/// `strict_bodies` refuses no key the server itself read from the URL.
async fn a_strict_put_creates_and_replaces(pool: &Pool) {
    let app = ViewSet::for_model(Code::SCHEMA, &["code", "label"])
        .allow_anonymous()
        .strict_bodies(true)
        .upsert_on_put()
        .router("/codes", pool.clone());
    for body in [json!({"label": "l"}), json!({"code": "s", "label": "l"})] {
        for expected in [201, 200] {
            let (status, v, _) = send(&app, "PUT /codes/s", &[], body.clone()).await;
            assert_eq!(status, expected, "{body}: {v}");
        }
        let (status, _, _) = send(&app, "DELETE /codes/s", &[], Value::Null).await;
        assert_eq!(status, 204);
    }
    send(&app, "PUT /codes/s", &[], json!({"label": "l"})).await;
    for body in [
        json!({"code": "t", "label": "l"}),
        json!({"label": "l", "typo": 1}),
    ] {
        let (status, v, _) = send(&app, "PUT /codes/s", &[], body.clone()).await;
        assert_eq!(status, 400, "{body}: {v}");
    }
    let (status, _, _) = send(&app, "PATCH /codes/s", &[], json!({"code": "s"})).await;
    assert_eq!(status, 400, "a PATCH never takes the key");
}

/// The key goes in under the name the serializer reads it by.
#[cfg(not(feature = "serializer"))]
async fn a_renamed_key_comes_from_the_url(_pool: &Pool) {}

/// The key goes in under the name the serializer reads it by.
#[cfg(feature = "serializer")]
async fn a_renamed_key_comes_from_the_url(pool: &Pool) {
    for strict in [false, true] {
        let app = pages()
            .serializer::<PageByPath>()
            .strict_bodies(strict)
            .upsert_on_put()
            .router("/pages", pool.clone());
        for (body, expected) in [
            (json!({"title": "one"}), 201),
            (json!({"title": "two"}), 200),
            (json!({"path": "r", "title": "three"}), 200),
        ] {
            let (status, v, _) = send(&app, "PUT /pages/r", &[], body.clone()).await;
            assert_eq!(status, expected, "strict {strict}, {body}: {v}");
            assert_eq!(v["path"], "r", "{v}");
            assert_eq!(v["title"], body["title"], "{v}");
        }
        let (status, _, _) = send(&app, "DELETE /pages/r", &[], Value::Null).await;
        assert_eq!(status, 204);
    }
}

/// The create runs under the create's throttle, and a hidden key is a 404.
async fn put_keeps_the_create_rules(pool: &Pool) {
    let app = pages()
        .upsert_on_put()
        .throttle(
            ViewSetThrottle::default()
                .with_create(Some(rustango::api::viewset::ThrottleRule::new(1, 60))),
        )
        .router("/pages", pool.clone());
    let (status, _, _) = send(&app, "PUT /pages/secret", &[], json!({"title": "mine"})).await;
    assert_eq!(status, 404, "taken by a row the caller cannot see");
    let (status, v, location) = send(&app, "PUT /pages/fresh", &[], json!({"title": "F"})).await;
    assert_eq!((status, location.as_str()), (201, "/pages/fresh"), "{v}");
    let (status, _, _) = send(&app, "PUT /pages/fresh", &[], json!({"title": "G"})).await;
    assert_eq!(status, 200, "an update spends no create budget");
    let (status, _, _) = send(&app, "PUT /pages/later", &[], json!({"title": "L"})).await;
    assert_eq!(status, 429);
    let stored: Vec<_> = titles(pool).await;
    assert!(
        stored.contains(&("fresh".to_owned(), "G".to_owned())),
        "{stored:?}"
    );
    assert!(
        stored.contains(&("secret".to_owned(), "S".to_owned())),
        "{stored:?}"
    );
    let owner = Page::objects()
        .where_(Page::slug.eq("fresh".to_owned()))
        .fetch(pool)
        .await
        .unwrap()[0]
        .owner_id;
    assert_eq!(owner, 7, "the pin applies");
}

/// Both creates reach the INSERT at once.
#[derive(Clone)]
struct Meet(Arc<tokio::sync::Barrier>);

impl WriteHooks for Meet {
    type Model = Code;

    async fn before_save(&self, ctx: &mut WriteCtx<'_, Code>) -> Result<(), HookError> {
        if ctx.old().is_none() {
            // SQLite runs one writer: the other waits for the lock instead.
            let _ = tokio::time::timeout(Duration::from_secs(1), self.0.wait()).await;
        }
        Ok(())
    }
}

/// Two PUTs creating one key: one creates it, the other replaces it.
async fn two_puts_on_one_key_both_succeed(pool: &Pool) {
    let meet = Meet(Arc::new(tokio::sync::Barrier::new(2)));
    let app = ViewSet::for_model(Code::SCHEMA, &["code", "label"])
        .allow_anonymous()
        .upsert_on_put()
        .write_hooks(meet)
        .router("/codes", pool.clone());
    let put = |label: &'static str| {
        let app = app.clone();
        async move { send(&app, "PUT /codes/race", &[], json!({"label": label})).await }
    };
    let (a, b) = tokio::join!(put("a"), put("b"));
    let mut statuses = [a.0, b.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 201], "{} {}", a.1, b.1);
    assert_eq!(labels(pool).await.len(), 1);
}

fn prefs(pool: &Pool) -> axum::Router {
    ViewSet::for_model(Pref::SCHEMA, &["id", "theme"])
        .allow_anonymous()
        .filter_backend(Owner)
        .singleton()
        .upsert_on_put()
        .router("/me/prefs", pool.clone())
}

/// One row per caller at the prefix: no list, POST or DELETE.
async fn a_singleton_serves_the_callers_row(pool: &Pool) {
    let app = prefs(pool);
    let me = [("x-user", "7")];
    let (status, _, _) = send(&app, "GET /me/prefs", &me, Value::Null).await;
    assert_eq!(status, 404);
    let (status, v, location) = send(&app, "PUT /me/prefs", &me, json!({"theme": "dark"})).await;
    assert_eq!((status, location.as_str()), (201, "/me/prefs"), "{v}");
    let (status, v, _) = send(&app, "PATCH /me/prefs", &me, json!({"theme": "light"})).await;
    assert_eq!((status, &v["theme"]), (200, &json!("light")), "{v}");
    let (status, v, _) = send(&app, "GET /me/prefs", &me, Value::Null).await;
    assert_eq!((status, &v["theme"]), (200, &json!("light")), "{v}");
    let other = [("x-user", "8")];
    let (status, _, _) = send(&app, "GET /me/prefs", &other, Value::Null).await;
    assert_eq!(status, 404, "another caller's row");
    let (status, _, _) = send(&app, "PUT /me/prefs", &other, json!({"theme": "red"})).await;
    assert_eq!(status, 201);
    for line in ["POST /me/prefs", "DELETE /me/prefs"] {
        let (status, _, _) = send(&app, line, &me, json!({"theme": "x"})).await;
        assert_eq!(status, 405, "{line}");
    }
    let (status, _, _) = send(&app, "GET /me/prefs/1", &me, Value::Null).await;
    assert_eq!(status, 404, "no item route");
    let all = [("x-user", "all")];
    let (status, _, _) = send(&app, "GET /me/prefs", &all, Value::Null).await;
    assert_eq!(status, 500, "two rows in the scope");

    // Two first PUTs: the unique pin keeps one row.
    let put = |theme: &'static str| {
        let app = app.clone();
        async move {
            send(
                &app,
                "PUT /me/prefs",
                &[("x-user", "9")],
                json!({"theme": theme}),
            )
            .await
        }
    };
    let (a, b) = tokio::join!(put("a"), put("b"));
    let mut statuses = [a.0, b.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 201], "{} {}", a.1, b.1);
    let nines = Pref::objects()
        .where_(Pref::owner_id.eq(9))
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(nines.len(), 1);
}

/// Pins nothing unique, so two first PUTs could make two rows.
struct Theme;

impl ViewSetFilter for Theme {
    fn filter(&self, _: &HashMap<String, String>, _: &'static ModelSchema) -> Vec<WhereExpr> {
        vec![WhereExpr::Predicate(Filter::new(
            "theme",
            Op::Eq,
            SqlValue::from("blue"),
        ))]
    }

    fn write_pins(&self, _: &Parts, _: &'static ModelSchema) -> Vec<WritePin> {
        vec![WritePin::field("theme", "blue")]
    }
}

async fn a_singleton_creates_only_on_a_unique_pin(pool: &Pool) {
    let app = ViewSet::for_model(Pref::SCHEMA, &["id", "owner_id", "theme"])
        .allow_anonymous()
        .filter_backend(Theme)
        .singleton()
        .upsert_on_put()
        .router("/blue", pool.clone());
    let (status, _, _) = send(&app, "PUT /blue", &[], json!({"owner_id": 30})).await;
    assert_eq!(status, 500);
    assert!(Pref::objects().fetch(pool).await.unwrap().is_empty());
}

/// A failed read in a plain ViewSet's write stays the 500 it was; with app
/// code in the write, a busy pool is worth a retry.
async fn a_plain_write_keeps_its_500(pool: &Pool) {
    #[derive(Clone)]
    struct Quiet;
    impl WriteHooks for Quiet {
        type Model = Code;
    }
    let (one, held, _dir) = single_connection(pool).await;
    let plain = ViewSet::for_model(Code::SCHEMA, &["code", "label"])
        .allow_anonymous()
        .router("/codes", one.clone());
    let (status, v, _) = send(&plain, "DELETE /codes/a", &[], Value::Null).await;
    assert_eq!(status, 500, "{v}");
    let hooked = ViewSet::for_model(Code::SCHEMA, &["code", "label"])
        .allow_anonymous()
        .write_hooks(Quiet)
        .router("/codes", one);
    let (status, v, _) = send(&hooked, "DELETE /codes/a", &[], Value::Null).await;
    assert_eq!(status, 503, "{v}");
    drop(held);
}

/// A one-connection pool on `pool`'s database, its connection taken.
async fn single_connection(
    pool: &Pool,
) -> (
    Pool,
    Box<dyn std::any::Any + Send>,
    Option<tempfile::TempDir>,
) {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    use rustango::testkit::matrix::Backend;
    // The first connect waits as long, so a busy server needs room.
    let wait = Duration::from_secs(2);
    match pool.dialect().kind() {
        #[cfg(feature = "postgres")]
        DialectKind::Postgres => {
            let url = Backend::Postgres.url().unwrap();
            let pg = rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(wait)
                .connect(&url)
                .await
                .unwrap();
            let held = pg.acquire().await.unwrap();
            (Pool::Postgres(pg), Box::new(held), None)
        }
        #[cfg(feature = "mysql")]
        DialectKind::Mysql => {
            let url = Backend::MySql.url().unwrap();
            let my = rustango::sql::MySqlPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(wait)
                .connect(&url)
                .await
                .unwrap();
            let held = my.acquire().await.unwrap();
            (Pool::Mysql(my), Box::new(held), None)
        }
        #[cfg(feature = "sqlite")]
        DialectKind::Sqlite => {
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite://{}?mode=rwc", dir.path().join("one.db").display());
            let sq = rustango::sql::SqlitePoolOptions::new()
                .max_connections(1)
                .acquire_timeout(wait)
                .connect(&url)
                .await
                .unwrap();
            rustango::testkit::matrix::fresh_table::<Code>(&Pool::Sqlite(sq.clone())).await;
            let held = sq.acquire().await.unwrap();
            (Pool::Sqlite(sq), Box::new(held), Some(dir))
        }
        #[allow(unreachable_patterns)]
        _ => unreachable!("a backend this build has"),
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_lookup_field_finds_rows_by_exact_value,
        put_creates_a_missing_row,
        a_put_never_renames_its_row,
        put_keeps_a_decimals_digits,
        a_strict_put_creates_and_replaces,
        a_renamed_key_comes_from_the_url,
        put_keeps_the_create_rules,
        two_puts_on_one_key_both_succeed,
        a_singleton_serves_the_callers_row,
        a_singleton_creates_only_on_a_unique_pin,
        a_plain_write_keeps_its_500,
    ],
}

/// The lookup and the PUT create read and write the routed tenant only.
async fn keys_stay_in_their_tenant<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[Page::SCHEMA, Pref::SCHEMA])
        .await
        .expect("tables");
    seed(&tt.pool(Side::A).await.expect("pool")).await;
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let app = pages()
        .upsert_on_put()
        .tenant_router("/pages")
        .layer(axum::Extension(Arc::clone(&ctx)));
    let (a, b) = ([("x-org", tt.slug(Side::A))], [("x-org", tt.slug(Side::B))]);
    let (status, _, _) = send(&app, "GET /pages/hello", &b, Value::Null).await;
    assert_eq!(status, 404, "A's row");
    let (status, v, _) = send(&app, "PUT /pages/hello", &b, json!({"title": "B's"})).await;
    assert_eq!(status, 201, "{v}");
    let (status, v, _) = send(&app, "GET /pages/hello", &a, Value::Null).await;
    assert_eq!((status, &v["title"]), (200, &json!("Hi")), "{v}");
    let me = ViewSet::for_model(Pref::SCHEMA, &["id", "theme"])
        .allow_anonymous()
        .filter_backend(Owner)
        .singleton()
        .upsert_on_put()
        .tenant_router("/me")
        .layer(axum::Extension(ctx));
    let (status, _, _) = send(&me, "PUT /me", &b, json!({"theme": "b"})).await;
    assert_eq!(status, 201);
    let (status, _, _) = send(&me, "GET /me", &a, Value::Null).await;
    assert_eq!(status, 404, "B's row");
    let (status, v, _) = send(&me, "GET /me", &b, Value::Null).await;
    assert_eq!((status, &v["theme"]), (200, &json!("b")), "{v}");
    let b_pool = tt.pool(Side::B).await.unwrap();
    assert_eq!(
        titles(&b_pool).await,
        [("hello".to_owned(), "B's".to_owned())]
    );
}

rustango::two_tenants_test! {
    scenarios: [keys_stay_in_their_tenant],
}

#[cfg(feature = "sqlite")]
async fn mounts(vs: ViewSet) -> String {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vs.router("/x", pool))) {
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
    let page = || ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"]).allow_anonymous();
    let cases = [
        (page().lookup_field("title"), "must be unique"),
        (
            ViewSet::for_model(Page::SCHEMA, &["id", "title"])
                .allow_anonymous()
                .lookup_field("slug"),
            "must be in the fields",
        ),
        (page().upsert_on_put(), "not one the database numbers"),
        (page().singleton(), "needs a filter backend"),
        (
            page()
                .filter_backend(Owner)
                .singleton()
                .lookup_field("slug"),
            "has no key in its URL",
        ),
        (
            page().lookup_field("slug").upsert_on_put().read_only(),
            "mount both",
        ),
    ];
    for (vs, expected) in cases {
        let msg = mounts(vs).await;
        assert!(msg.contains(expected), "{expected}: {msg}");
    }
    assert_eq!(
        mounts(page().lookup_field("slug").upsert_on_put()).await,
        ""
    );
}

/// The document names the lookup field, a PUT that may create, and a
/// singleton's one keyless path.
#[cfg(feature = "openapi")]
#[test]
fn the_openapi_document_follows_the_key() {
    let paths = pages().upsert_on_put().openapi_paths("/pages", "Page");
    let (path, item) = paths.iter().find(|(p, _)| p.contains('{')).expect("item");
    assert_eq!(path, "/pages/{pk}");
    let item = serde_json::to_value(item).unwrap();
    let param = &item["parameters"][0];
    assert_eq!(param["schema"]["type"], "string", "{param}");
    assert_eq!(param["description"], "Lookup field (slug)", "{param}");
    assert!(item["put"]["responses"]["201"].is_object(), "{item}");
    assert!(item["patch"]["responses"]["201"].is_null(), "{item}");

    let one = ViewSet::for_model(Pref::SCHEMA, &["id", "theme"])
        .allow_anonymous()
        .filter_backend(Owner)
        .singleton()
        .openapi_paths("/me/prefs", "Pref");
    assert_eq!(one.len(), 1);
    let (path, item) = &one[0];
    assert_eq!(path, "/me/prefs");
    let item = serde_json::to_value(item).unwrap();
    assert!(item["parameters"].is_null(), "{item}");
    for (method, there) in [
        ("get", true),
        ("put", true),
        ("patch", true),
        ("post", false),
        ("delete", false),
    ] {
        assert_eq!(item[method].is_object(), there, "{method}: {item}");
    }
    assert!(
        item["put"]["responses"]["201"].is_null(),
        "creates only with upsert_on_put"
    );
}
