//! A serializer per action, the request a `context` method reads, enum
//! fields, and a list without pages, on every backend.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "serializer"))]

use axum::body::Body;
use axum::http::{header, Request};
use axum::Extension;
use rustango::api::serializer::SerializerContext;
use rustango::api::viewset::ViewSet;
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::Model as _;
use rustango::sql::{Auto, ForeignKey, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model, Serializer};
use serde_json::{json, Value};
#[cfg(feature = "sqlite")]
use std::panic;
use std::sync::Arc;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "vpa_shelf",
    reverse_has(name = "books", child = "Book", child_fk_column = "shelf_id")
)]
#[rustango(app = "vs_per_action_tri")]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
    #[rustango(default = "0")]
    pub cost: i64,
    pub room: ForeignKey<Room>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vpa_room")]
#[rustango(app = "vs_per_action_tri")]
pub struct Room {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
}

#[derive(rustango::TextEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum State {
    #[default]
    OnShelf,
    Lent,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vpa_book")]
#[rustango(app = "vs_per_action_tri")]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub title: String,
    #[rustango(max_length = 20, text_enum)]
    pub state: State,
    #[rustango(fk = "vpa_shelf", on = "id")]
    pub shelf_id: i64,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Room)]
struct RoomOut {
    pub name: String,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Book)]
struct BookOut {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub title: String,
    pub state: State,
    pub shelf_id: i64,
}

/// The short form: no join and no prefetch.
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Shelf)]
struct ShelfRow {
    pub id: i64,
    pub name: String,
}

/// A list row that shows `cost` only to holders of its codename.
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Shelf)]
struct ShelfPriced {
    pub id: i64,
    pub name: String,
    #[serializer(requires_perm = "shelf.cost")]
    pub cost: i64,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Shelf)]
struct ShelfFull {
    pub id: i64,
    #[serializer(source = "name")]
    pub label: String,
    #[serializer(requires_perm = "shelf.cost")]
    pub cost: i64,
    #[serializer(nested)]
    pub room: RoomOut,
    #[serializer(many = BookOut)]
    pub books: Vec<BookOut>,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Shelf)]
struct ShelfNew {
    pub id: i64,
    #[serializer(source = "name", min_length = 3)]
    pub called: String,
    #[serializer(requires_perm = "shelf.cost")]
    pub cost: i64,
    pub room: ForeignKey<Room>,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Shelf)]
struct ShelfEdit {
    #[serializer(source = "name", min_length = 5)]
    pub title: String,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    // Children first: a live backend refuses to drop a table rows point at.
    for child in [Book::SCHEMA, Shelf::SCHEMA] {
        drop_table(pool, child.table).await;
    }
    fresh_table::<Room>(pool).await;
    fresh_table::<Shelf>(pool).await;
    fresh_table::<Book>(pool).await;
    seed(pool, "").await;
}

async fn seed(pool: &Pool, tag: &str) {
    Room {
        id: 1,
        name: format!("{tag}attic"),
    }
    .insert(pool)
    .await
    .expect("room");
    for id in 1..=3 {
        Shelf {
            id,
            name: format!("{tag}shelf{id}"),
            cost: 10 * id,
            room: ForeignKey::new(1),
        }
        .insert(pool)
        .await
        .expect("shelf");
        Book {
            id: Auto::Unset,
            title: format!("{tag}book{id}"),
            state: State::OnShelf,
            shelf_id: id,
        }
        .insert(pool)
        .await
        .expect("book");
    }
}

fn shelves() -> ViewSet {
    ViewSet::for_model(Shelf::SCHEMA, &["id", "name", "cost", "room"])
        .allow_anonymous()
        .list_serializer::<ShelfRow>()
        .retrieve_serializer::<ShelfFull>()
        .create_serializer::<ShelfNew>()
        .update_serializer::<ShelfEdit>()
        .select_related(&["room"])
        .prefetch_related(&["books"])
}

fn books() -> ViewSet {
    ViewSet::for_model(Book::SCHEMA, &["id", "title", "state", "shelf_id"])
        .allow_anonymous()
        .serializer::<BookOut>()
}

struct Call<'a> {
    line: &'a str,
    body: Value,
    headers: Vec<(&'static str, &'a str)>,
    superuser: bool,
}

fn call(line: &str) -> Call<'_> {
    Call {
        line,
        body: Value::Null,
        headers: Vec::new(),
        superuser: false,
    }
}

impl Call<'_> {
    fn body(mut self, body: Value) -> Self {
        self.body = body;
        self
    }

    async fn send(self, app: &axum::Router) -> (u16, Value, usize) {
        let (method, uri) = self.line.split_once(' ').unwrap();
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        for (k, v) in self.headers {
            req = req.header(k, v);
        }
        let body = match self.body {
            Value::Null => Body::empty(),
            b => Body::from(b.to_string()),
        };
        let mut req = req.body(body).unwrap();
        if self.superuser {
            req.extensions_mut()
                .insert(AuthenticatedUser::new(UserId::new(1), "root").superuser(true));
        }
        QueryCounter::scope(async {
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status().as_u16();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                QueryCounter::current(),
            )
        })
        .await
    }
}

/// The list is short and loads nothing; every write answers as a retrieve.
async fn each_action_uses_its_own_serializer(pool: &Pool) {
    let app = shelves().router("/shelves", pool.clone());
    let (status, list, queries) = call("GET /shelves").send(&app).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["results"][0], json!({"id": 1, "name": "shelf1"}));
    assert_eq!(queries, 1, "the rows, whose last page is their count");

    let full = json!({
        "id": 1,
        "label": "shelf1",
        "room": {"name": "attic"},
        "books": [{"id": 1, "title": "book1", "state": "on_shelf", "shelf_id": 1}],
    });
    let (status, one, queries) = call("GET /shelves/1").send(&app).await;
    assert_eq!((status, &one, queries), (200, &full, 2), "{one}");

    // `called` is the create's key, `title` the update's; `label` is neither's.
    let (status, made, _) = call("POST /shelves")
        .body(json!({"id": 7, "called": "new", "room": 1}))
        .send(&app)
        .await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(
        made,
        json!({"id": 7, "label": "new", "room": {"name": "attic"}, "books": []})
    );
    let (status, many, _) = call("POST /shelves")
        .body(json!([{"id": 8, "called": "bulk", "room": 1}]))
        .send(&app)
        .await;
    assert_eq!((status, &many[0]["label"]), (201, &json!("bulk")), "{many}");
    let (status, err, _) = call("POST /shelves")
        .body(json!({"id": 9, "called": "ab", "room": 1}))
        .send(&app)
        .await;
    assert_eq!(status, 422, "{err}");
    assert!(err["details"]["called"].is_array(), "{err}");

    for method in ["PUT", "PATCH"] {
        let line = format!("{method} /shelves/7");
        let (status, err, _) = call(&line).body(json!({"title": "abcd"})).send(&app).await;
        assert_eq!(status, 422, "{err}");
        assert!(err["details"]["title"].is_array(), "{err}");
        let (status, v, _) = call(&line)
            .body(json!({"title": method.repeat(2)}))
            .send(&app)
            .await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["label"], method.repeat(2), "{v}");
        assert_eq!(v["room"], json!({"name": "attic"}), "{v}");
    }
}

/// Ordering and cursors read the list's shape, not the retrieve's.
async fn ordering_and_cursors_follow_the_list_serializer(pool: &Pool) {
    let app = shelves().router("/shelves", pool.clone());
    let (_, v, _) = call("GET /shelves?ordering=-name").send(&app).await;
    assert_eq!(v["results"][0]["name"], "shelf3", "{v}");
    // `cost` is not in a list row, so it is no sort key.
    let (_, v, _) = call("GET /shelves?ordering=-cost").send(&app).await;
    assert_eq!(v["results"][0]["name"], "shelf1", "{v}");
    let app = shelves()
        .cursor_pagination("name")
        .router("/shelves", pool.clone());
    let (_, v, _) = call("GET /shelves?page_size=1").send(&app).await;
    let next = format!(
        "GET /shelves?page_size=1&cursor={}",
        v["next"].as_str().unwrap()
    );
    let (_, v, _) = call(&next).send(&app).await;
    assert_eq!(v["results"][0]["name"], "shelf2", "{v}");
}

/// A locked column is a 403 on the create that names it.
async fn a_guarded_column_stays_guarded(pool: &Pool) {
    let app = shelves().router("/shelves", pool.clone());
    let (status, v, _) = call("POST /shelves")
        .body(json!({"id": 7, "called": "new", "cost": 5, "room": 1}))
        .send(&app)
        .await;
    assert_eq!(status, 403, "{v}");
    let (_, v, _) = call("GET /shelves/1").send(&app).await;
    assert!(v.get("cost").is_none(), "{v}");
    let root = Call {
        superuser: true,
        ..call("GET /shelves/1")
    };
    let (_, v, _) = root.send(&app).await;
    assert_eq!(v["cost"], 10, "{v}");
}

/// A column hidden from the caller is no sort key for them: no rank oracle.
async fn a_guarded_column_sorts_only_for_its_holders(pool: &Pool) {
    let app = ViewSet::for_model(Shelf::SCHEMA, &["id", "name", "cost"])
        .read_only()
        .serializer::<ShelfPriced>()
        .router("/shelves", pool.clone());
    let (status, v, _) = call("GET /shelves?ordering=-cost").send(&app).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["results"][0].get("cost").is_none(), "{v}");
    assert_eq!(v["results"][0]["name"], "shelf1", "{v}");
    let root = Call {
        superuser: true,
        ..call("GET /shelves?ordering=-cost")
    };
    let (_, v, _) = root.send(&app).await;
    assert_eq!(v["results"][0]["name"], "shelf3", "{v}");
}

#[derive(Clone)]
struct Region(&'static str);

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Room)]
struct RoomSeen {
    pub id: i64,
    #[serializer(method = "seen", context)]
    pub seen: Value,
}

impl RoomSeen {
    fn seen(_: &Room, ctx: &SerializerContext) -> Value {
        json!({
            "lang": ctx.header("Accept-Language"),
            "missing": ctx.header("x-none"),
            "secrets": [
                ctx.header("authorization"),
                ctx.header("Cookie"),
                ctx.header("proxy-authorization"),
            ],
            "expand": ctx.query("expand"),
            "region": ctx.extension::<Region>().map(|r| r.0),
        })
    }
}

/// A `context` method reads the request, never its credentials.
async fn a_context_method_reads_the_request(pool: &Pool) {
    let app = ViewSet::for_model(Room::SCHEMA, &["id"])
        .read_only()
        .serializer::<RoomSeen>()
        .router("/rooms", pool.clone())
        .layer(Extension(Region("eu")));
    let headers = || {
        vec![
            ("accept-language", "fr"),
            ("authorization", "Bearer secret"),
            ("proxy-authorization", "Basic secret"),
            ("cookie", "sid=secret"),
        ]
    };
    let want = json!({
        "lang": "fr", "missing": null, "secrets": [null, null, null],
        "expand": "a b", "region": "eu",
    });
    for line in ["GET /rooms/1?expand=a%20b", "GET /rooms?expand=a%20b"] {
        let c = Call {
            headers: headers(),
            ..call(line)
        };
        let (status, v, _) = c.send(&app).await;
        assert_eq!(status, 200, "{v}");
        let row = v.get("results").map_or(&v, |r| &r[0]);
        assert_eq!(row["seen"], want, "{line}");
    }
    // QUERY carries its criteria in the body, and reads the same.
    let c = Call {
        headers: headers(),
        ..call("QUERY /rooms").body(json!({"expand": "a b"}))
    };
    let (_, v, _) = c.send(&app).await;
    assert_eq!(v["results"][0]["seen"], want, "{v}");
}

/// An enum field takes its own names only.
async fn an_enum_field_refuses_an_unknown_name(pool: &Pool) {
    let app = books().router("/books", pool.clone());
    let body = |state: &str| json!({"title": "t", "state": state, "shelf_id": 1});
    let (status, v, _) = call("POST /books").body(body("lent")).send(&app).await;
    assert_eq!((status, &v["state"]), (201, &json!("lent")), "{v}");
    let line = format!("PATCH /books/{}", v["id"]);
    for (line, body) in [
        ("POST /books", body("burnt")),
        (line.as_str(), json!({"state": "burnt"})),
    ] {
        let (status, v, _) = call(line).body(body).send(&app).await;
        assert_eq!(status, 422, "{line}: {v}");
        assert!(v["details"]["state"].is_array(), "{v}");
    }
}

/// Every row at once, or a refusal; never a short list.
async fn an_unpaged_list_sends_all_or_refuses(pool: &Pool) {
    let app = |max| {
        books()
            .filter_fields(&["shelf_id"])
            .unpaged(max)
            .router("/books", pool.clone())
    };
    let (status, v, queries) = call("GET /books?page=2&page_size=1&ordering=-title")
        .send(&app(3))
        .await;
    assert_eq!((status, queries), (200, 1), "{v}");
    assert_eq!(v["count"], 3, "{v}");
    let titles: Vec<_> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["book3", "book2", "book1"]);
    assert_eq!(v.as_object().unwrap().len(), 2, "{v}");

    let (status, v, _) = call("GET /books").send(&app(2)).await;
    assert_eq!(status, 400, "{v}");
    assert!(v["message"].as_str().unwrap().contains("more than 2 rows"));
    let (status, v, _) = call("GET /books?shelf_id=1").send(&app(2)).await;
    assert_eq!((status, &v["count"]), (200, &json!(1)), "{v}");
}

/// An app's own refusal body, through the error format; the status stays.
async fn a_refusal_takes_the_apps_own_body(pool: &Pool) {
    use axum::response::{IntoResponse as _, Response};
    use rustango::http::api_errors::ApiError;
    use rustango::http::error_format::{
        ErrorContext, ErrorFormat, ErrorFormatRouterExt as _, ErrorRenderer,
    };
    struct OldShape;
    impl ErrorRenderer for OldShape {
        fn render(&self, err: &ApiError, _: &ErrorContext<'_>) -> Response {
            axum::Json(json!({
                "ok": false, "reason": err.message(), "fields": err.details(),
            }))
            .into_response()
        }
    }
    let app = shelves()
        .router("/shelves", pool.clone())
        .error_format(ErrorFormat::custom(OldShape));
    let (status, v, _) = call("POST /shelves")
        .body(json!({"id": 9, "called": "ab", "room": 1}))
        .send(&app)
        .await;
    assert_eq!((status, &v["ok"]), (422, &json!(false)), "{v}");
    assert!(v["fields"]["called"].is_array(), "{v}");
    for line in ["GET /shelves/99", "DELETE /shelves/99"] {
        let (status, v, _) = call(line).send(&app).await;
        assert_eq!((status, &v["ok"]), (404, &json!(false)), "{line}: {v}");
    }
    let (status, v, _) = call("GET /shelves/1").send(&app).await;
    assert_eq!((status, &v["label"]), (200, &json!("shelf1")), "{v}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        each_action_uses_its_own_serializer,
        ordering_and_cursors_follow_the_list_serializer,
        a_guarded_column_stays_guarded,
        a_guarded_column_sorts_only_for_its_holders,
        a_context_method_reads_the_request,
        an_enum_field_refuses_an_unknown_name,
        an_unpaged_list_sends_all_or_refuses,
        a_refusal_takes_the_apps_own_body,
    ],
}

/// Each tenant's list and detail, in both tenant modes.
async fn tenants_render_their_own_rows<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[Room::SCHEMA, Shelf::SCHEMA, Book::SCHEMA])
        .await
        .expect("tables");
    for (side, tag) in [(Side::A, "a-"), (Side::B, "b-")] {
        seed(&tt.pool(side).await.expect("pool"), tag).await;
    }
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let app = shelves()
        .unpaged(10)
        .tenant_router("/shelves")
        .layer(Extension(ctx));
    for (side, tag) in [(Side::B, "b-"), (Side::A, "a-")] {
        let on = |line| Call {
            headers: vec![("x-org", tt.slug(side))],
            ..call(line)
        };
        let (status, v, _) = on("GET /shelves").send(&app).await;
        assert_eq!((status, &v["count"]), (200, &json!(3)), "{v}");
        assert_eq!(v["results"][0]["name"], format!("{tag}shelf1"), "{v}");
        let (_, v, _) = on("GET /shelves/1").send(&app).await;
        assert_eq!(v["room"]["name"], format!("{tag}attic"), "{v}");
        assert_eq!(v["books"][0]["title"], format!("{tag}book1"), "{v}");
    }
}

rustango::two_tenants_test! {
    scenarios: [tenants_render_their_own_rows],
}

/// A list joins only what it shows: here the joined table is gone.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_list_loads_only_the_relations_it_shows() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    setup(&pool).await;
    let app = shelves().router("/shelves", pool.clone());
    for sql in ["PRAGMA foreign_keys = OFF", "DROP TABLE vpa_room"] {
        rustango::sql::raw_execute_pool(sql, Vec::new(), &pool)
            .await
            .unwrap();
    }
    let (status, v, _) = call("GET /shelves").send(&app).await;
    assert_eq!(status, 200, "{v}");
    let (status, _, _) = call("GET /shelves/1").send(&app).await;
    assert_eq!(status, 500, "the detail does read it");
}

/// The panic of a mount that must not happen.
#[cfg(feature = "sqlite")]
fn refused(vs: impl FnOnce() -> ViewSet) -> String {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _in = rt.enter();
    let pool = rt.block_on(Pool::connect("sqlite::memory:")).unwrap();
    let mount = std::panic::AssertUnwindSafe(|| vs().router("/x", pool));
    let panic = panic::catch_unwind(mount).expect_err("it mounted");
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap()
}

#[cfg(feature = "sqlite")]
#[test]
fn an_action_without_a_serializer_does_not_mount() {
    let vs = || ViewSet::for_model(Room::SCHEMA, &["id", "name"]).list_serializer::<RoomOut>();
    let msg = refused(|| vs().allow_anonymous());
    assert!(msg.contains("retrieve_serializer"), "{msg}");
    let msg = refused(|| vs().retrieve_serializer::<RoomOut>().allow_anonymous());
    assert!(msg.contains("create_serializer"), "{msg}");
}

/// A cursor on a column some callers may not see would leak it in the
/// token, or fail their pages: it does not mount.
#[cfg(feature = "sqlite")]
#[test]
fn a_cursor_on_a_guarded_column_does_not_mount() {
    let vs = || {
        ViewSet::for_model(Shelf::SCHEMA, &["id", "name", "cost"])
            .read_only()
            .serializer::<ShelfPriced>()
            .cursor_pagination("cost")
    };
    let msg = refused(vs);
    assert!(
        msg.contains("cursor_pagination(\"cost\")") && msg.contains("shelf.cost"),
        "{msg}"
    );
}

/// `cost` without its codename, shown or written, next to one with it.
#[cfg(feature = "sqlite")]
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Shelf)]
struct ShelfOpen {
    pub id: i64,
    #[serializer(source = "cost")]
    pub price: i64,
}

#[cfg(feature = "sqlite")]
#[test]
fn a_column_guarded_in_one_serializer_only_does_not_mount() {
    for vs in [
        || shelves().list_serializer::<ShelfOpen>(),
        || shelves().create_serializer::<ShelfOpen>(),
        || shelves().update_serializer::<ShelfOpen>(),
        || shelves().retrieve_serializer::<ShelfOpen>(),
    ] {
        let msg = refused(|| vs().skip_object_permissions());
        assert!(
            msg.contains("`cost`") && msg.contains("shelf.cost"),
            "{msg}"
        );
    }
}

#[cfg(feature = "sqlite")]
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Book)]
struct TitleOnly {
    pub title: String,
}

#[cfg(feature = "sqlite")]
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Book)]
struct TitleLocked {
    #[serializer(requires_perm = "book.title")]
    pub title: String,
}

/// A nested serializer's guards count too.
#[cfg(feature = "sqlite")]
#[test]
fn a_nested_column_guarded_in_one_serializer_only_does_not_mount() {
    #[derive(Serializer, serde::Deserialize, Default)]
    #[serializer(model = Shelf)]
    struct Open {
        #[serializer(many = TitleOnly)]
        pub books: Vec<TitleOnly>,
    }
    #[derive(Serializer, serde::Deserialize, Default)]
    #[serializer(model = Shelf)]
    struct Locked {
        #[serializer(many = TitleLocked)]
        pub books: Vec<TitleLocked>,
    }
    let msg = refused(|| {
        ViewSet::for_model(Shelf::SCHEMA, &["id"])
            .read_only()
            .list_serializer::<Open>()
            .retrieve_serializer::<Locked>()
    });
    assert!(msg.contains("`title`"), "{msg}");
}

#[cfg(feature = "sqlite")]
#[test]
fn an_unpaged_list_takes_no_other_paging() {
    let msg = refused(|| books().unpaged(5).cursor_pagination("id"));
    assert!(msg.contains("unpaged"), "{msg}");
    let msg = refused(|| books().limit_offset_pagination().unpaged(5));
    assert!(msg.contains("unpaged"), "{msg}");
    for max in [0, 10_001] {
        assert!(panic::catch_unwind(|| books().unpaged(max)).is_err());
    }
    let _ = books().unpaged(10_000);
}

#[test]
fn the_context_debug_shows_no_request() {
    let (parts, ()) = Request::builder()
        .uri("/?token=hidden")
        .header("x-key", "hidden")
        .extension(Region("hidden"))
        .body(())
        .unwrap()
        .into_parts();
    let ctx = SerializerContext::for_user(UserId::new(7), true, ["hidden"]).with_request(&parts);
    assert_eq!(ctx.query("token"), Some("hidden"));
    let text = format!("{ctx:?}");
    assert!(
        text.contains('7') && text.contains("superuser: true"),
        "{text}"
    );
    assert!(!text.contains("hidden"), "{text}");
}

#[cfg(feature = "openapi")]
#[test]
fn the_document_names_each_shape_and_lists_the_enum() {
    let vs = shelves();
    let names: Vec<String> = vs
        .openapi_schemas("Shelf")
        .into_iter()
        .map(|s| s.0)
        .collect();
    assert_eq!(names, ["Shelf", "ShelfList"]);
    let paths = serde_json::to_value(
        vs.openapi_paths("/shelves", "Shelf")
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .unwrap();
    let ok = |op: &Value, code: &str| {
        op["responses"][code]["content"]["application/json"]["schema"].clone()
    };
    let list = ok(&paths["/shelves"]["get"], "200");
    assert_eq!(
        list["properties"]["results"]["items"]["$ref"],
        "#/components/schemas/ShelfList"
    );
    let made = ok(&paths["/shelves"]["post"], "201");
    assert_eq!(made["$ref"], "#/components/schemas/Shelf", "{made}");
    let props = |op: &Value| {
        op["requestBody"]["content"]["application/json"]["schema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        props(&paths["/shelves"]["post"]),
        ["called", "cost", "id", "room"]
    );
    // Each body states the limits its own serializer enforces.
    let body = |op: &Value| {
        op["requestBody"]["content"]["application/json"]["schema"]["properties"].clone()
    };
    assert_eq!(body(&paths["/shelves"]["post"])["called"]["minLength"], 3);
    assert_eq!(
        body(&paths["/shelves/{pk}"]["put"])["title"]["minLength"],
        5
    );
    assert_eq!(props(&paths["/shelves/{pk}"]["put"]), ["title"]);

    // One serializer, one name; and the enum's names are in the schema.
    let one = books().unpaged(5).openapi_schemas("Book");
    assert_eq!(one.len(), 1);
    let book = serde_json::to_value(&one[0].1).unwrap();
    assert_eq!(
        book["properties"]["state"]["enum"],
        json!(["on_shelf", "lent"])
    );
    let paths = serde_json::to_value(books().unpaged(5).openapi_paths("/books", "Book")).unwrap();
    let get = &paths[0][1]["get"];
    let params = get["parameters"].to_string();
    assert!(!params.contains("\"page"), "{params}");
    let list = ok(get, "200");
    assert_eq!(list["required"], json!(["count", "results"]), "{list}");
    assert!(get["responses"]["400"].is_object());
}
