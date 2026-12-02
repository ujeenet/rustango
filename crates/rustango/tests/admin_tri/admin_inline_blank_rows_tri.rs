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

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "ibr_book").await;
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

tri_dialect_test! {
    setup: setup,
    scenarios: [an_untouched_add_row_adds_nothing, an_add_row_requires_nothing],
}
