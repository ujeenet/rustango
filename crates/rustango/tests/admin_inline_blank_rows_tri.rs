//! A blank inline add row is ignored even when its inputs always post a
//! value: a choices select, a range, a colour.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "ibr_shelf", display = "name")]
#[allow(dead_code)]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "ibr_book",
    admin(formfield_overrides = "rating:range, tint:color")
)]
#[allow(dead_code)]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "ibr_shelf", on = "id")]
    pub shelf_id: i64,
    #[rustango(max_length = 16, choices = "new:New, used:Used")]
    pub state: String,
    pub rating: i32,
    #[rustango(max_length = 7)]
    pub tint: String,
    #[rustango(max_length = 32, default = "")]
    pub title: String,
}

rustango::register_admin_inline!(
    parent = "ibr_shelf",
    child = "ibr_book",
    fk = "shelf_id",
    fields = &["state", "rating", "tint", "title"],
    extra = 1,
);

/// A colour and a slider that may have no value.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "ibr_wall",
    admin(formfield_overrides = "tint:color, level:range")
)]
pub struct Wall {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 7)]
    pub tint: Option<String>,
    #[rustango(max = 100)]
    pub level: Option<i32>,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "ibr_tile",
    admin(formfield_overrides = "tint:color, level:range")
)]
pub struct Tile {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "ibr_wall", on = "id")]
    pub wall_id: i64,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 7)]
    pub tint: Option<String>,
    #[rustango(max = 100)]
    pub level: Option<i32>,
}

rustango::register_admin_inline!(
    parent = "ibr_wall",
    child = "ibr_tile",
    fk = "wall_id",
    fields = &["name", "tint", "level"],
    extra = 1,
);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "ibr_book").await;
    drop_table(pool, "ibr_tile").await;
    fresh_table::<Wall>(pool).await;
    fresh_table::<Tile>(pool).await;
    fresh_table::<Shelf>(pool).await;
    fresh_table::<Book>(pool).await;
}

async fn call(pool: &Pool, req: Request<Body>) -> (StatusCode, String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn shelf(pool: &Pool) -> i64 {
    let mut s = Shelf {
        id: Auto::default(),
        name: "s".into(),
    };
    s.insert(pool).await.expect("shelf");
    *s.id.get().expect("pk")
}

async fn books(pool: &Pool) -> usize {
    Book::objects().fetch(pool).await.expect("books").len()
}

/// The add row's select offers an empty option first, and an untouched row
/// (the browser posts the range midpoint and `#000000`) adds nothing.
async fn an_untouched_add_row_adds_nothing(pool: &Pool) {
    let s = shelf(pool).await;
    let (status, html) = call(
        pool,
        Request::get(format!("/ibr_shelf/{s}/edit"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let at = html
        .find(r#"name="ibr_book-0-state""#)
        .expect("add row select");
    let select = &html[at..html[at..].find("</select>").map(|e| at + e).unwrap()];
    assert!(select.contains(r#"<option value=""></option>"#), "{select}");
    assert!(!select.contains("required"), "{select}");

    let post = |state: &str, rating: &str, tint: &str, title: &str| {
        let form = format!(
            "name=s&ibr_book-TOTAL_FORMS=1&ibr_book-INITIAL_FORMS=0\
             &ibr_book-0-state={state}&ibr_book-0-rating={rating}\
             &ibr_book-0-tint=%23{tint}&ibr_book-0-title={title}"
        );
        Request::post(format!("/ibr_shelf/{s}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap()
    };
    // Untouched: empty select, midpoint range, black colour.
    let (status, body) = call(pool, post("", "50", "000000", "")).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(books(pool).await, 0, "a blank add row inserted a child");
    // Filled in: the row is real.
    let (status, body) = call(pool, post("used", "50", "000000", "Dune")).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(books(pool).await, 1);
}

/// No add-row input is `required`, so the browser never blocks the parent's
/// save on an untouched row: a blank row is the server's to ignore.
async fn an_add_row_requires_nothing(pool: &Pool) {
    let s = shelf(pool).await;
    let (status, html) = call(
        pool,
        Request::get(format!("/ibr_shelf/{s}/edit"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let mut seen = 0;
    for (at, _) in html.match_indices(r#"name="ibr_book-0-"#) {
        let start = html[..at].rfind('<').expect("tag start");
        let end = at + html[at..].find('>').expect("tag end");
        let tag = &html[start..=end];
        assert!(!tag.contains(" required"), "{tag}");
        seen += 1;
    }
    assert!(seen >= 4, "add-row inputs not found: {html}");
}

type Posted = std::collections::BTreeMap<String, String>;

/// What a browser posts for the inputs of `html`: an empty colour as black,
/// an empty slider as its middle, no unticked box.
fn as_posted(html: &str) -> Posted {
    let mut out = Posted::new();
    for (at, _) in html.match_indices("<input ") {
        let tag = &html[at..at + html[at..].find('>').expect("tag end")];
        let attr = |name: &str| {
            let open = format!(" {name}=\"");
            let v = &tag[tag.find(&open)? + open.len()..];
            Some(v[..v.find('"')?].to_owned())
        };
        let Some(name) = attr("name") else { continue };
        let value = attr("value").unwrap_or_default();
        let value = match attr("type").as_deref() {
            Some("checkbox") if !tag.contains(" checked") => continue,
            Some("color") if value.is_empty() => "#000000".to_owned(),
            Some("range") if value.is_empty() => "50".to_owned(),
            _ => value,
        };
        out.insert(name, value);
    }
    out
}

async fn page(pool: &Pool, uri: &str) -> Posted {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let (status, html) = call(pool, req).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    as_posted(&html)
}

async fn save(pool: &Pool, uri: &str, form: &Posted) -> (StatusCode, String) {
    let req = Request::post(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(serde_urlencoded::to_string(form).unwrap()))
        .unwrap();
    call(pool, req).await
}

async fn saved(pool: &Pool, uri: &str, form: &Posted) {
    let (status, body) = save(pool, uri, form).await;
    assert!(status.is_redirection(), "{status}: {body}");
}

/// The parent's and its child's colour and level.
async fn wall_and_tile(pool: &Pool) -> [(Option<String>, Option<i32>); 2] {
    let w = Wall::objects().fetch(pool).await.expect("wall").remove(0);
    let t = Tile::objects().fetch(pool).await.expect("tile").remove(0);
    [(w.tint, w.level), (t.tint, t.level)]
}

const EMPTY: [(Option<String>, Option<i32>); 2] = [(None, None), (None, None)];

/// An empty colour or slider stays empty when nobody touches it, on the main
/// form and on an existing inline row.
async fn an_untouched_empty_colour_or_slider_stays_empty(pool: &Pool) {
    let id = wall_with_tile(pool).await;
    let (uri, edit) = (format!("/ibr_wall/{id}"), format!("/ibr_wall/{id}/edit"));
    let mut form = page(pool, &edit).await;
    form.insert("name".into(), "w2".into());
    saved(pool, &uri, &form).await;
    assert_eq!(wall_and_tile(pool).await, EMPTY, "untouched row");
    let mut form = page(pool, &edit).await;
    form.insert("ibr_tile-0-name".into(), "t2".into());
    saved(pool, &uri, &form).await;
    assert_eq!(wall_and_tile(pool).await, EMPTY, "renamed row");
}

async fn wall_with_tile(pool: &Pool) -> i64 {
    let mut w = Wall {
        id: Auto::default(),
        name: "w".into(),
        tint: None,
        level: None,
    };
    w.insert(pool).await.expect("wall");
    let wall_id = *w.id.get().expect("pk");
    let mut t = Tile {
        id: Auto::default(),
        wall_id,
        name: "t".into(),
        tint: None,
        level: None,
    };
    t.insert(pool).await.expect("tile");
    wall_id
}

/// So it is on a new object and on a filled-in add row.
async fn a_new_row_has_no_colour_or_level(pool: &Pool) {
    let mut form = page(pool, "/ibr_wall/new").await;
    form.insert("name".into(), "w".into());
    saved(pool, "/ibr_wall", &form).await;
    let id = *Wall::objects().fetch(pool).await.expect("wall")[0]
        .id
        .get()
        .expect("pk");
    let mut form = page(pool, &format!("/ibr_wall/{id}/edit")).await;
    form.insert("ibr_tile-0-name".into(), "t".into());
    saved(pool, &format!("/ibr_wall/{id}"), &form).await;
    assert_eq!(wall_and_tile(pool).await, EMPTY);
}

/// A colour and a level can be picked, black and the middle too, and cleared.
async fn a_colour_and_a_level_are_set_and_cleared(pool: &Pool) {
    let id = wall_with_tile(pool).await;
    let (uri, edit) = (format!("/ibr_wall/{id}"), format!("/ibr_wall/{id}/edit"));
    // Picking a value unticks the box.
    let mut form = page(pool, &edit).await;
    form.retain(|k, _| !k.contains("empty-"));
    saved(pool, &uri, &form).await;
    let set = || (Some("#000000".to_owned()), Some(50));
    assert_eq!(wall_and_tile(pool).await, [set(), set()]);

    let mut form = page(pool, &edit).await;
    assert!(!form.contains_key("empty-tint"), "{form:?}");
    assert!(!form.contains_key("ibr_tile-0-empty-tint"), "{form:?}");
    for key in ["empty-tint", "empty-level"] {
        form.insert(key.into(), "1".into());
        form.insert(format!("ibr_tile-0-{key}"), "1".into());
    }
    // A refused save shows the boxes as they were ticked.
    form.insert("name".into(), String::new());
    let (status, html) = save(pool, &uri, &form).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let mut form = as_posted(&html);
    form.insert("name".into(), "w3".into());
    saved(pool, &uri, &form).await;
    assert_eq!(wall_and_tile(pool).await, EMPTY, "cleared");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        an_untouched_add_row_adds_nothing,
        an_add_row_requires_nothing,
        an_untouched_empty_colour_or_slider_stays_empty,
        a_new_row_has_no_colour_or_level,
        a_colour_and_a_level_are_set_and_cleared,
    ],
}
