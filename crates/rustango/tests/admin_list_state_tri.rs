//! Admin list paging order, filter-keeping links, the mounted prefix,
//! bool checkboxes, soft-deleted rows, filtered facet counts, encoded PK
//! redirects, URL filter allow-list, NULL and empty facets and capped actions on
//! every backend.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::core::{Filter, Op, SqlValue};
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

const PREFIX: &str = "/adm";

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "adminls_item",
    display = "title",
    admin(
        list_display = "title, flag",
        list_filter = "rank, flag",
        list_per_page = 2,
        ordering = "rank",
        date_hierarchy = "made_on",
        actions = "delete_selected, restore_selected"
    )
)]
#[allow(dead_code)]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
    pub flag: bool,
    pub rank: i64,
    pub made_on: chrono::NaiveDate,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "adminls_slug",
    admin(
        list_display = "title",
        list_filter = "rank",
        formfield_overrides = "token:password"
    )
)]
#[allow(dead_code)]
pub struct Slugged {
    #[rustango(primary_key, max_length = 32)]
    pub slug: String,
    #[rustango(max_length = 64)]
    pub title: String,
    #[rustango(max_length = 64)]
    pub token: String,
    pub rank: Option<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "adminls_tag", display = "name", admin(list_filter = "tag"))]
#[allow(dead_code)]
pub struct Tagged {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 16)]
    pub tag: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "adminls_owner", display = "name")]
#[allow(dead_code)]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// An FK facet with more values than the facet shows.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "adminls_pet",
    admin(
        list_display = "name",
        list_filter = "owner_id, name",
        list_per_page = 1,
        ordering = "id"
    )
)]
#[allow(dead_code)]
pub struct Pet {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(fk = "adminls_owner", on = "id")]
    pub owner_id: i64,
}

/// Fields named like the list's own params.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "adminls_car",
    admin(list_display = "name, year, page", list_filter = "year, page, sort")
)]
#[allow(dead_code)]
pub struct Car {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub year: i32,
    pub page: i32,
    pub sort: i32,
}

/// Owner ids whose row the admin read for a display name.
static OWNERS_READ: std::sync::Mutex<Vec<i64>> = std::sync::Mutex::new(Vec::new());
/// Scenarios on [`OWNERS_READ`] run one at a time.
static OWNERS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn record_owner_read(_: &axum::http::request::Parts, row: Option<&serde_json::Value>) -> bool {
    if let Some(id) = row
        .and_then(|r| r.get("id"))
        .and_then(serde_json::Value::as_i64)
    {
        OWNERS_READ.lock().unwrap().push(id);
    }
    true
}
rustango::register_object_permission!("adminls_owner", "view", record_owner_read);

async fn seed_slug(pool: &Pool, slug: &str, token: &str, rank: Option<i64>) {
    let s = Slugged {
        slug: slug.into(),
        title: format!("{slug}-title"),
        token: token.into(),
        rank,
    };
    s.insert(pool).await.expect("insert slug");
}

/// No searchable column: only a number.
#[derive(Model, Debug, Clone)]
#[rustango(table = "adminls_counter")]
#[allow(dead_code)]
pub struct Counter {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub qty: i32,
}

/// Its FK target has a "view" hook.
#[derive(Model, Debug, Clone)]
#[rustango(table = "adminls_chew")]
#[allow(dead_code)]
pub struct Chew {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(fk = "adminls_owner", on = "id")]
    pub owner_id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "adminls_shelf", display = "label")]
#[allow(dead_code)]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub label: String,
}

/// Header sorting: an FK shown by name, a nullable number, a listed secret
/// and a computed column.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "adminls_book",
    admin(
        list_display = "title, shelf_id, price, token, shout",
        search_fields = "title",
        ordering = "-title",
        list_per_page = 3,
        formfield_overrides = "token:password"
    )
)]
#[allow(dead_code)]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(fk = "adminls_shelf", on = "id")]
    pub shelf_id: Option<i64>,
    pub price: Option<i64>,
    #[rustango(max_length = 32)]
    pub token: String,
    pub hidden_rank: i64,
}

rustango::register_admin_computed!("adminls_book", "shout", "", |row| {
    row["title"].as_str().unwrap_or_default().to_uppercase()
});

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "adminls_book").await;
    rustango::testkit::matrix::fresh_table::<Shelf>(pool).await;
    rustango::testkit::matrix::fresh_table::<Book>(pool).await;
    rustango::testkit::matrix::fresh_table::<Counter>(pool).await;
    rustango::testkit::matrix::fresh_table::<Slugged>(pool).await;
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    rustango::testkit::matrix::fresh_table::<Tagged>(pool).await;
    rustango::testkit::matrix::drop_table(pool, "adminls_pet").await;
    rustango::testkit::matrix::drop_table(pool, "adminls_chew").await;
    rustango::testkit::matrix::fresh_table::<Owner>(pool).await;
    rustango::testkit::matrix::fresh_table::<Pet>(pool).await;
    rustango::testkit::matrix::fresh_table::<Chew>(pool).await;
    rustango::testkit::matrix::fresh_table::<Car>(pool).await;
}

fn kind_filters(value: &str) -> Vec<Filter> {
    match value {
        "low" => vec![Filter::new("rank", Op::Eq, SqlValue::I64(0))],
        _ => Vec::new(),
    }
}
rustango::register_admin_list_filter!(
    "adminls_item",
    "kind",
    "Kind",
    &[("low", "Low")],
    kind_filters,
);

async fn get(pool: &Pool, uri: &str) -> String {
    let (status, body) = send(pool, Request::builder().uri(uri), Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

async fn post(pool: &Pool, uri: &str, form: &str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded");
    send(pool, req, Body::from(form.to_owned())).await.0
}

async fn send(pool: &Pool, req: axum::http::request::Builder, body: Body) -> (StatusCode, String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix(PREFIX)
        .build();
    let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    // Tera escapes `/` in `{{ admin_prefix }}`; undo it to read hrefs.
    let body = String::from_utf8_lossy(&bytes)
        .replace("&#x2F;", "/")
        .replace("&amp;", "&");
    (status, body)
}

async fn seed(pool: &Pool, title: &str, flag: bool) -> i64 {
    *seed_item(pool, title, flag).await.id.get().expect("pk")
}

async fn seed_item(pool: &Pool, title: &str, flag: bool) -> Item {
    let mut item = Item {
        id: Auto::default(),
        title: title.into(),
        flag,
        rank: 0,
        made_on: chrono::NaiveDate::from_ymd_opt(2024, 3, 9).unwrap(),
        deleted_at: None,
    };
    item.insert(pool).await.expect("insert");
    item
}

/// Every `href` (and `<option data-href>`) into the list in the page's
/// main column, bare paths included. The sidebar's model link is skipped.
/// The chips' remove links.
fn chip_links(body: &str) -> Vec<String> {
    body.split(r#"class="chip-x" href=""#)
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .map(|s| s.replace("&amp;", "&"))
        .collect()
}

/// `body` without the chips row and the rail's "Reset": links that drop filters on purpose.
fn strip_filter_resets(body: &str) -> String {
    let mut out = body.to_owned();
    if let Some(start) = out.find(r#"<div class="chips"#) {
        let end = start + out[start..].find("</div>").expect("chips end") + "</div>".len();
        out.replace_range(start..end, "");
    }
    while let Some(start) = out.find(r#"<a class="hint" href=""#) {
        let end = start + out[start..].find("</a>").expect("reset end") + "</a>".len();
        out.replace_range(start..end, "");
    }
    out
}

fn list_links(body: &str) -> Vec<String> {
    let main = body
        .split_once(r#"<main class="content">"#)
        .map_or(body, |(_, m)| m);
    main.split("href=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .filter(|s| {
            s.split('?')
                .next()
                .is_some_and(|p| p.ends_with("/adminls_item"))
        })
        .map(str::to_owned)
        .collect()
}

/// Equal `rank`s tie; the PK breaks the tie, even after an UPDATE moved
/// row one to the end of the PG heap.
async fn equal_sort_keys_page_in_pk_order(pool: &Pool) {
    let mut first = seed_item(pool, "row-a", false).await;
    for t in ["row-b", "row-c", "row-d"] {
        seed(pool, t, false).await;
    }
    first.save(pool).await.expect("touch row one");
    let page1 = get(pool, "/adminls_item").await;
    assert!(
        page1.contains("row-a") && page1.contains("row-b"),
        "{page1}"
    );
    let page2 = get(pool, "/adminls_item?page=2").await;
    assert!(
        page2.contains("row-c") && page2.contains("row-d"),
        "{page2}"
    );
}

/// Pager, facet, date and custom-filter links keep every other filter
/// and carry the mounted prefix.
async fn links_keep_the_whole_filter_state(pool: &Pool) {
    for t in ["it-a", "it-b", "it-c"] {
        seed(pool, t, true).await;
    }
    let body = get(
        pool,
        "/adminls_item?rank=0&kind=low&year=2024&count=skip&q=it&sort=-title",
    )
    .await;
    // "Clear all" drops every filter; the order is no filter.
    let clear =
        format!(r#"<a class="clear" href="{PREFIX}/adminls_item?sort=-title">Clear all</a>"#);
    assert!(body.contains(&clear), "{body}");
    // Each chip drops its own filter and keeps the rest; the rail's
    // "Reset" keeps only the search.
    for (key, kept) in [
        ("q=", "rank=0"),
        ("rank=", "kind=low"),
        ("kind=", "year=2024"),
    ] {
        let x = chip_links(&body)
            .into_iter()
            .find(|l| !l.contains(key))
            .unwrap_or_else(|| panic!("no chip dropping {key}: {body}"));
        assert!(x.contains(kept) && x.contains("count=skip"), "{x}");
    }
    let links = list_links(&strip_filter_resets(&body.replace(&clear, "")));
    assert!(!links.is_empty(), "{body}");
    let next = links
        .iter()
        .find(|l| l.contains("page=2"))
        .unwrap_or_else(|| panic!("no next link: {links:?}"));
    for want in [
        "rank=0",
        "kind=low",
        "year=2024",
        "count=skip",
        "sort=-title",
    ] {
        assert!(next.contains(want), "pager drops {want}: {next}");
    }
    assert!(body.contains(r#"name="sort" value="-title""#), "{body}");
    for l in &links {
        assert!(l.starts_with(&format!("{PREFIX}/")), "unprefixed: {l}");
        assert!(l.contains("count=skip"), "drops count: {l}");
        assert_eq!(l.matches("q=it").count(), 1, "q dropped or doubled: {l}");
        if !l.contains("year=") {
            // Only the date strip's "All" link may drop the date.
            assert!(l.contains("kind="), "drops date and kind: {l}");
        }
    }
    let facet_off = links
        .iter()
        .find(|l| !l.contains("rank=") && l.contains("kind=low"))
        .unwrap_or_else(|| panic!("no facet-clear link: {links:?}"));
    assert!(
        facet_off.contains("year=2024"),
        "facet drops date: {facet_off}"
    );
    let date_all = links
        .iter()
        .find(|l| !l.contains("year="))
        .unwrap_or_else(|| panic!("no date All link: {links:?}"));
    assert!(
        date_all.contains("kind=low") && date_all.contains("rank=0"),
        "{date_all}"
    );
    let kind_all = links
        .iter()
        .find(|l| !l.contains("kind=") && l.contains("rank=0"))
        .unwrap_or_else(|| panic!("no custom-filter All link: {links:?}"));
    assert!(kind_all.contains("year=2024"), "{kind_all}");
    // The search form keeps the custom filter and the date as hidden
    // inputs; `q` is its own visible input, never a hidden copy.
    assert!(body.contains(r#"name="kind" value="low""#), "{body}");
    assert!(body.contains(r#"name="year" value="2024""#), "{body}");
    assert!(body.contains(r#"name="q" value="it""#), "{body}");
    assert_eq!(body.matches(r#"name="q""#).count(), 1, "{body}");
}

/// The "+N more" facet link keeps the filter state, and the show-all
/// page lists every value and keeps `facet_show_all` on its links.
async fn facet_show_all_keeps_the_filter_state(pool: &Pool) {
    for rank in 0..17 {
        let mut item = seed_item(pool, &format!("it-{rank}"), true).await;
        item.rank = rank;
        item.save(pool).await.expect("set rank");
    }
    let body = get(pool, "/adminls_item?flag=true&year=2024&count=skip&q=it").await;
    assert!(!body.contains("rank=16"), "not truncated: {body}");
    let links = list_links(&body);
    let more = links
        .iter()
        .find(|l| l.contains("facet_show_all="))
        .unwrap_or_else(|| panic!("no show-all link: {links:?}"));
    for want in [
        "facet_show_all=rank",
        "flag=true",
        "year=2024",
        "count=skip",
        "q=it",
    ] {
        assert!(more.contains(want), "show-all drops {want}: {more}");
    }
    let all = get(pool, more.strip_prefix(PREFIX).unwrap()).await;
    assert!(
        !all.contains(r#"class="facet-more""#),
        "still truncated: {all}"
    );
    assert!(all.contains("rank=16"), "{all}");
    let next = list_links(&all)
        .into_iter()
        .find(|l| l.contains("page=2"))
        .unwrap_or_else(|| panic!("no next link: {all}"));
    assert_eq!(next.matches("facet_show_all=rank").count(), 1, "{next}");
}

/// "Show all" lists at most 200 values of a facet, not every one.
async fn facet_show_all_is_capped(pool: &Pool) {
    for i in 0..205 {
        seed_slug(pool, &format!("c{i:03}"), "k", Some(i)).await;
    }
    let body = get(pool, "/adminls_slug?facet_show_all=rank").await;
    let shown: std::collections::BTreeSet<&str> = body
        .split("href=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .filter_map(|l| l.split("rank=").nth(1))
        .map(|v| v.split('&').next().unwrap_or(v))
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    assert_eq!(shown.len(), 200, "{shown:?}");
    // Past the cap the active value stays, and the rest is counted, not linked.
    let body = get(pool, "/adminls_slug?rank=204&facet_show_all=rank").await;
    assert!(body.contains(r#"aria-current="true">204<span"#), "{body}");
    assert!(
        body.contains(r#"<li class="facet-more">+5 more&hellip;</li>"#),
        "{body}"
    );
}

/// The bulk-action form posts under the prefix.
async fn action_form_posts_under_the_prefix(pool: &Pool) {
    seed(pool, "x", true).await;
    let body = get(pool, "/adminls_item?rank=0").await;
    assert!(
        body.contains(&format!(r#"action="{PREFIX}/adminls_item/__action""#)),
        "{body}"
    );
}

/// A stored `true` renders a checked box, whatever the backend stores.
async fn edit_form_checks_a_true_bool(pool: &Pool) {
    let on = seed(pool, "on", true).await;
    let off = seed(pool, "off", false).await;
    let body = get(pool, &format!("/adminls_item/{on}/edit")).await;
    assert!(
        body.contains(r#"name="flag" id="flag" value="true" checked"#),
        "{body}"
    );
    let body = get(pool, &format!("/adminls_item/{off}/edit")).await;
    assert!(
        body.contains(r#"name="flag" id="flag" value="true">"#),
        "{body}"
    );
}

/// A bool facet reads Yes/No and marks the active value, where
/// SQLite and MySQL hand back `1`/`0`.
async fn bool_facet_reads_true_and_toggles_off(pool: &Pool) {
    seed(pool, "on", true).await;
    seed(pool, "off", false).await;
    let body = get(pool, "/adminls_item?flag=true").await;
    assert!(
        body.contains(r#"class="active" aria-current="true">Yes<span class="count">"#),
        "{body}"
    );
    assert!(body.contains(r#">No<span class="count">"#), "{body}");
    let links = list_links(&body);
    assert!(!links.iter().any(|l| l.contains("flag=1")), "{links:?}");
}

/// A soft-deleted row leaves the list, its count and its detail page;
/// `?trashed=1` lists it and `restore_selected` brings it back.
async fn soft_deleted_rows_leave_the_list(pool: &Pool) {
    seed(pool, "alive-row", true).await;
    let gone = seed(pool, "gone-row", true).await;
    let redirect = post(pool, &format!("/adminls_item/{gone}/delete"), "").await;
    assert!(redirect.is_redirection(), "{redirect}");

    let body = get(pool, "/adminls_item").await;
    assert!(
        body.contains("alive-row") && !body.contains("gone-row"),
        "{body}"
    );
    assert!(
        body.contains("1 row"),
        "count includes the deleted row: {body}"
    );
    let detail = format!("/adminls_item/{gone}");
    let (status, _) = send(pool, Request::builder().uri(&detail), Body::empty()).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleted row has a detail page"
    );

    let trash = get(pool, "/adminls_item?trashed=1").await;
    assert!(
        trash.contains("gone-row") && !trash.contains("alive-row"),
        "{trash}"
    );
    // The trash list offers only restore, and its action keeps `?trashed=1`.
    assert!(body.contains(r#"value="delete_selected""#), "{body}");
    assert!(
        trash.contains(r#"value="restore_selected""#)
            && !trash.contains(r#"value="delete_selected""#)
            && trash.contains(r#"name="trashed" value="1""#),
        "{trash}"
    );
    let req = Request::builder()
        .method("POST")
        .uri("/adminls_item/__action")
        .header("content-type", "application/x-www-form-urlencoded");
    let form = format!("trashed=1&action=restore_selected&_selected={gone}");
    let res = rustango::admin::Builder::new(pool.clone())
        .admin_prefix(PREFIX)
        .build()
        .oneshot(req.body(Body::from(form)).unwrap())
        .await
        .unwrap();
    assert!(res.status().is_redirection(), "{}", res.status());
    assert_eq!(
        res.headers()["location"],
        format!("{PREFIX}/adminls_item?trashed=1&_notice=action")
    );
    let body = get(pool, "/adminls_item").await;
    assert!(
        body.contains("gone-row"),
        "restore did not bring it back: {body}"
    );
}

/// Facet and date counts are within the other filters; a facet ignores its own.
async fn facet_and_date_counts_follow_the_filters(pool: &Pool) {
    for (title, flag, rank, y) in [
        ("a", true, 0, 2024),
        ("b", true, 1, 2023),
        ("c", false, 1, 2024),
    ] {
        let mut item = seed_item(pool, title, flag).await;
        item.rank = rank;
        item.made_on = chrono::NaiveDate::from_ymd_opt(y, 3, 9).unwrap();
        item.save(pool).await.expect("set row");
    }
    let body = get(pool, "/adminls_item?flag=true").await;
    let count_after = |link: &str| {
        let at = body
            .find(link)
            .unwrap_or_else(|| panic!("no {link}: {body}"));
        // The first number after the link's text: a facet or bucket count.
        let rest = &body[at..];
        let text = &rest[rest.find('>').unwrap() + 1..];
        let text = &text[text.find('<').unwrap()..];
        let start = text.find(|c: char| c.is_ascii_digit()).unwrap();
        text[start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
    };
    assert_eq!(
        count_after("flag=true&rank=1\""),
        "1",
        "rank facet ignores flag"
    );
    assert_eq!(count_after("flag=true&rank=0\""), "1");
    assert_eq!(
        count_after("?flag=false\""),
        "1",
        "flag facet drops its own filter"
    );
    assert_eq!(count_after(">2024 <small>"), "1", "year count ignores flag");
    assert_eq!(count_after(">2023 <small>"), "1");
    let body = get(pool, "/adminls_item?flag=false&year=2024").await;
    assert!(
        body.contains(">March <small>(1)</small>"),
        "month count ignores flag: {body}"
    );
}

/// A table marked `skip_count_for` skips the facet and date-bucket scans too;
/// the date breadcrumb still renders.
async fn skip_count_tables_skip_facet_and_date_scans(pool: &Pool) {
    for t in ["a", "b", "c"] {
        seed(pool, t, true).await;
    }
    let list = |skip: bool| async move {
        let mut b = rustango::admin::Builder::new(pool.clone()).admin_prefix(PREFIX);
        if skip {
            b = b.skip_count_for(["adminls_item"]);
        }
        let app = b.build();
        let req = Request::builder().uri("/adminls_item?year=2024");
        rustango::testkit::assertions::QueryCounter::scope(async move {
            let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&bytes).into_owned();
            (rustango::testkit::assertions::QueryCounter::current(), body)
        })
        .await
    };
    let (counted, full) = list(false).await;
    assert!(full.contains("<h4>Rank</h4>") && full.contains("date-hierarchy-buckets"));
    let (skipped, body) = list(true).await;
    assert!(
        !body.contains("<h4>Rank</h4>") && !body.contains("<h4>Flag</h4>"),
        "{body}"
    );
    assert!(!body.contains("date-hierarchy-buckets"), "{body}");
    assert!(body.contains("date-hierarchy-crumbs"), "{body}");
    // COUNT, two facets and the month buckets.
    assert!(skipped + 4 <= counted, "{skipped} vs {counted}");
}

/// A line break in a string PK, saved as LF, is percent-encoded into the redirect, not a panic.
async fn string_pk_redirect_is_encoded(pool: &Pool) {
    let req = Request::builder()
        .method("POST")
        .uri("/adminls_slug")
        .header("content-type", "application/x-www-form-urlencoded");
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix(PREFIX)
        .build();
    let body = Body::from("slug=a%0D%0Ab%2Fc&title=t&token=k&_continue=1");
    let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let to = res.headers()["location"].to_str().unwrap().to_owned();
    assert_eq!(
        to,
        format!("{PREFIX}/adminls_slug/a%0Ab%2Fc/edit?_notice=created")
    );
    // The encoded segment routes back to the row (404 otherwise).
    get(pool, to.strip_prefix(PREFIX).unwrap()).await;
}

/// A secret or unshown field is no URL filter; a displayed one is.
async fn url_filters_skip_secret_and_unshown_fields(pool: &Pool) {
    seed_slug(pool, "x", "alpha", Some(1)).await;
    seed_slug(pool, "y", "beta", Some(2)).await;
    let body = get(pool, "/adminls_slug?token=alpha").await;
    assert!(
        body.contains("x-title") && body.contains("y-title"),
        "{body}"
    );
    let body = get(pool, "/adminls_slug?title=x-title").await;
    assert!(
        body.contains("x-title") && !body.contains("y-title"),
        "{body}"
    );
}

/// The NULL facet links `?rank__isnull=1`, which lists only NULL rows.
async fn null_facet_lists_the_null_rows(pool: &Pool) {
    seed_slug(pool, "x", "k", None).await;
    seed_slug(pool, "y", "k", Some(3)).await;
    let body = get(pool, "/adminls_slug").await;
    assert!(body.contains("/adminls_slug?rank__isnull=1"), "{body}");
    let body = get(pool, "/adminls_slug?rank__isnull=1").await;
    assert!(
        body.contains("x-title") && !body.contains("y-title"),
        "{body}"
    );
    // The chip says what the filter means, not its flag.
    assert!(body.contains("<b>Rank</b> no value"), "{body}");
    // The active NULL value toggles back off.
    assert!(body.contains(r#"href="/adm/adminls_slug""#), "{body}");
}

/// A facet on a field named `year` or `page` filters on it, not on the
/// date strip or the pager.
async fn reserved_name_facets_filter(pool: &Pool) {
    for (name, year, page) in [("car-aaa", 2020, 1), ("car-bbb", 2024, 2)] {
        let mut c = Car {
            id: Auto::default(),
            name: name.into(),
            year,
            page,
            sort: page + 7,
        };
        c.insert(pool).await.expect("insert car");
    }
    let body = get(pool, "/adminls_car").await;
    for link in [
        "/adminls_car?year__exact=2020",
        "/adminls_car?page__exact=2",
        "/adminls_car?sort__exact=9",
    ] {
        assert!(body.contains(link), "{link}: {body}");
    }
    let body = get(pool, "/adminls_car?year__exact=2020").await;
    assert!(
        body.contains("car-aaa") && !body.contains("car-bbb"),
        "{body}"
    );
    let body = get(pool, "/adminls_car?sort__exact=9").await;
    assert!(
        body.contains("car-bbb") && !body.contains("car-aaa"),
        "{body}"
    );
    let body = get(pool, "/adminls_car?page__exact=2").await;
    assert!(
        body.contains("car-bbb") && !body.contains("car-aaa"),
        "{body}"
    );
    // The active value toggles back off.
    assert!(body.contains(r#"href="/adm/adminls_car""#), "{body}");
}

/// The empty-string facet links `?tag__isempty=1`, which lists only those rows.
async fn empty_facet_lists_the_empty_rows(pool: &Pool) {
    for (name, tag) in [("plain-row", ""), ("red-row", "red")] {
        let mut t = Tagged {
            id: Auto::default(),
            name: name.into(),
            tag: tag.into(),
        };
        t.insert(pool).await.expect("insert tag");
    }
    let body = get(pool, "/adminls_tag").await;
    assert!(body.contains("/adminls_tag?tag__isempty=1"), "{body}");
    let body = get(pool, "/adminls_tag?tag__isempty=1").await;
    assert!(
        body.contains("plain-row") && !body.contains("red-row"),
        "{body}"
    );
    // The active empty value toggles back off.
    assert!(body.contains(r#"href="/adm/adminls_tag""#), "{body}");
}

/// A facet reads only the values it shows, not every one; the "+N more"
/// count stays exact and an active value past the cut still shows.
async fn facet_reads_only_the_values_it_shows(pool: &Pool) {
    let _g = OWNERS_LOCK.lock().await;
    let mut owners = Vec::new();
    for i in 0..20 {
        let mut o = Owner {
            id: Auto::default(),
            name: format!("owner-{i:02}"),
        };
        o.insert(pool).await.expect("insert owner");
        let id = *o.id.get().expect("pk");
        let mut p = Pet {
            id: Auto::default(),
            name: format!("pet-{i:02}"),
            owner_id: id,
        };
        p.insert(pool).await.expect("insert pet");
        owners.push(id);
    }
    // Equal counts tie-break by key, so the last owner is past the cut.
    let last = *owners.last().unwrap();

    OWNERS_READ.lock().unwrap().clear();
    let body = get(pool, "/adminls_pet").await;
    let read = std::mem::take(&mut *OWNERS_READ.lock().unwrap());
    assert!(!read.contains(&last), "read past the cut: {read:?}");
    assert!(body.contains("+5 more"), "{body}");

    let body = get(pool, &format!("/adminls_pet?owner_id={last}")).await;
    assert!(body.contains("owner-19"), "active FK value hidden: {body}");
    let body = get(pool, "/adminls_pet?name=pet-19").await;
    assert!(
        body.contains(r#"aria-current="true">pet-19<"#),
        "active value hidden: {body}"
    );
    assert!(body.contains("+5 more"), "{body}");
}

/// An FK facet value past the cut is reachable through its show-all link.
async fn fk_facet_past_the_cut_is_reachable(pool: &Pool) {
    for i in 0..20 {
        let mut o = Owner {
            id: Auto::default(),
            name: format!("owner-{i:02}"),
        };
        o.insert(pool).await.expect("insert owner");
        let mut p = Pet {
            id: Auto::default(),
            name: format!("pet-{i:02}"),
            owner_id: *o.id.get().expect("pk"),
        };
        p.insert(pool).await.expect("insert pet");
    }
    let body = get(pool, "/adminls_pet").await;
    assert!(!body.contains("owner-19"), "not truncated: {body}");
    let more = body
        .split("href=\"")
        .filter_map(|s| s.split('"').next())
        .find(|l| l.contains("facet_show_all=owner_id"))
        .unwrap_or_else(|| panic!("no FK show-all link: {body}"));
    let all = get(pool, more.strip_prefix(PREFIX).unwrap()).await;
    assert!(all.contains("owner-19"), "{all}");
}

/// Past the count cap the active FK value past the cut is looked up typed,
/// not as text (Postgres refuses `bigint = text`).
async fn uncounted_fk_facet_reads_an_active_value_past_the_cut(pool: &Pool) {
    let _g = OWNERS_LOCK.lock().await;
    let mut last = 0;
    for i in 0..20 {
        let mut o = Owner {
            id: Auto::default(),
            name: format!("owner-{i:02}"),
        };
        o.insert(pool).await.expect("insert owner");
        last = *o.id.get().expect("pk");
        let mut p = Pet {
            id: Auto::default(),
            name: format!("pet-{i:02}"),
            owner_id: last,
        };
        p.insert(pool).await.expect("insert pet");
    }
    // The filtered list itself must be past the cap.
    for i in 0..6 {
        let mut p = Pet {
            id: Auto::default(),
            name: format!("extra-{i}"),
            owner_id: last,
        };
        p.insert(pool).await.expect("insert pet");
    }
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix(PREFIX)
        .count_cap(5)
        .build();
    let req = Request::builder()
        .uri(format!("/adminls_pet?owner_id={last}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("owner-19"), "active FK value hidden: {body}");
}

/// The capped facet counts NULL as one more value.
async fn capped_facet_counts_null_as_a_value(pool: &Pool) {
    for i in 0..20 {
        seed_slug(pool, &format!("r{i:02}"), "k", Some(i)).await;
    }
    seed_slug(pool, "n1", "k", None).await;
    seed_slug(pool, "n2", "k", None).await;
    // 21 values, 15 shown.
    let body = get(pool, "/adminls_slug").await;
    assert!(body.contains("+6 more"), "{body}");
}

/// `?owner_id=01` names a shown value; the facet lists it once.
async fn noncanonical_active_value_is_listed_once(pool: &Pool) {
    let _g = OWNERS_LOCK.lock().await;
    let mut first = None;
    for i in 0..20 {
        let mut o = Owner {
            id: Auto::default(),
            name: format!("owner-{i:02}"),
        };
        o.insert(pool).await.expect("insert owner");
        let id = *o.id.get().expect("pk");
        first.get_or_insert(id);
        let mut p = Pet {
            id: Auto::default(),
            name: format!("pet-{i:02}"),
            owner_id: id,
        };
        p.insert(pool).await.expect("insert pet");
    }
    let first = first.unwrap();
    let canonical = get(pool, &format!("/adminls_pet?owner_id={first}")).await;
    let padded = get(pool, &format!("/adminls_pet?owner_id=0{first}")).await;
    assert_eq!(
        padded.matches("owner-00").count(),
        canonical.matches("owner-00").count(),
        "{padded}"
    );
}

/// A bulk action past the bind-safe key cap is a 400 and writes nothing.
async fn bulk_action_selection_is_capped(pool: &Pool) {
    let id = seed(pool, "kept-row", false).await;
    let mut form = String::from("action=delete_selected");
    for _ in 0..10_001 {
        form.push_str(&format!("&_selected={id}"));
    }
    let req = Request::builder()
        .method("POST")
        .uri("/adminls_item/__action")
        .header("content-type", "application/x-www-form-urlencoded");
    let (status, body) = send(pool, req, Body::from(form)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(get(pool, "/adminls_item").await.contains("kept-row"));
}

/// A query with no searchable column matches nothing, in autocomplete and
/// the changelist.
async fn autocomplete_without_search_columns_is_empty(pool: &Pool) {
    let mut c = Counter {
        id: Auto::default(),
        qty: 7,
    };
    c.insert(pool).await.expect("insert");
    let results = |body: String| {
        let json: serde_json::Value = serde_json::from_str(&body).expect("json");
        json["results"].as_array().expect("results").len()
    };
    let all = get(pool, "/adminls_counter/__autocomplete").await;
    assert_eq!(results(all), 1, "no query lists the rows");
    let none = get(pool, "/adminls_counter/__autocomplete?q=zzz").await;
    assert_eq!(results(none), 0);

    // The changelist agrees: the writer, not each view, decides.
    let link = format!("adminls_counter/{}\"", c.id.get().expect("pk"));
    assert!(get(pool, "/adminls_counter").await.contains(&link));
    let searched = get(pool, "/adminls_counter?q=zzz").await;
    assert!(
        !searched.contains(&link),
        "a search with no column listed the row"
    );
}

/// Postgres refuses a NUL byte in text, so every backend answers 400, not 500.
async fn a_nul_byte_in_search_or_a_filter_is_400(pool: &Pool) {
    for uri in [
        "/adminls_tag?q=a%00b",
        "/adminls_tag?tag=a%00b",
        "/adminls_item?kind=a%00b",
        "/adminls_tag/__autocomplete?q=a%00b",
    ] {
        let (status, body) = send(pool, Request::builder().uri(uri), Body::empty()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}

/// A page past the admin's offset cap is a 400, not a deep OFFSET scan.
async fn a_page_past_the_offset_cap_is_400(pool: &Pool) {
    get(pool, "/adminls_tag?page=2").await;
    let (status, body) = send(
        pool,
        Request::builder().uri("/adminls_tag?page=10000000"),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// `(title, shelf, price)` in insert order: b, c, a, d.
async fn seed_books(pool: &Pool) {
    let mut shelves = Vec::new();
    // The names sort against the keys.
    for label in ["zoo", "attic"] {
        let mut s = Shelf {
            id: Auto::default(),
            label: label.into(),
        };
        s.insert(pool).await.expect("insert shelf");
        shelves.push(*s.id.get().expect("pk"));
    }
    for (title, shelf, price, token, rank) in [
        ("book-b", Some(shelves[0]), Some(5), "t1", 4),
        ("book-c", None, None, "t2", 3),
        ("book-a", Some(shelves[1]), Some(9), "t3", 2),
        ("book-d", Some(shelves[1]), Some(5), "t4", 1),
    ] {
        let mut b = Book {
            id: Auto::default(),
            title: title.into(),
            shelf_id: shelf,
            price,
            token: token.into(),
            hidden_rank: rank,
        };
        b.insert(pool).await.expect("insert book");
    }
}

/// The last letters of the books on the page, in row order.
fn books(body: &str) -> String {
    body.split(r#"data-label="Title">book-"#)
        .skip(1)
        .filter_map(|s| s.chars().next())
        .collect()
}

/// The `<th …>…</th>` whose text starts with `label`.
fn header<'b>(body: &'b str, label: &str) -> &'b str {
    let head = body.split("<tbody").next().unwrap_or(body);
    head.split("<th")
        .find(|th| th.contains(&format!(">{label}<")))
        .unwrap_or_else(|| panic!("no {label} header: {body}"))
}

/// A header sorts by its column over every page, NULLs last when ascending,
/// ties in pk order; an FK sorts by the name its cell shows.
async fn a_header_sorts_the_whole_list(pool: &Pool) {
    seed_books(pool).await;
    for (sort, page1, page2) in [
        ("title", "abc", "d"),
        ("-title", "dcb", "a"),
        ("price", "bda", "c"),
        ("-price", "cab", "d"),
        ("shelf_id", "adb", "c"),
        ("-shelf_id", "cba", "d"),
    ] {
        let body = get(pool, &format!("/adminls_book?sort={sort}")).await;
        assert_eq!(books(&body), page1, "{sort}");
        let body = get(pool, &format!("/adminls_book?sort={sort}&page=2")).await;
        assert_eq!(books(&body), page2, "{sort} page 2");
        // Without a count the page is cut from one extra row.
        let body = get(pool, &format!("/adminls_book?sort={sort}&count=skip")).await;
        assert_eq!(books(&body), page1, "{sort}, no count");
    }
    // Joined to the FK name, a search column of the same table still works.
    let body = get(pool, "/adminls_book?sort=shelf_id&q=book-").await;
    assert_eq!(books(&body), "adb");
}

/// The first click sorts up, the next down, the third goes back to the
/// default order, whose own column is marked too.
async fn a_header_shows_its_order_and_the_next_click(pool: &Pool) {
    seed_books(pool).await;
    let link = |sort: &str| format!(r#"href="{PREFIX}/adminls_book{sort}""#);
    let body = get(pool, "/adminls_book").await;
    assert_eq!(books(&body), "dcb", "the admin's own order");
    let title = header(&body, "Title");
    assert!(title.contains(r#"aria-sort="descending""#), "{title}");
    assert!(title.contains(&link("?sort=title")), "{title}");
    assert_eq!(body.matches("aria-sort").count(), 1, "{body}");

    let price = |body: &str| header(body, "Price").to_owned();
    let plain = price(&body);
    assert!(plain.contains(&link("?sort=price")), "{plain}");
    let up = price(&get(pool, "/adminls_book?sort=price&page=2").await);
    assert!(up.contains(r#"aria-sort="ascending""#), "{up}");
    assert!(
        up.contains(&link("?sort=-price")),
        "a new order starts at page one: {up}"
    );
    let body = get(pool, "/adminls_book?sort=-price").await;
    let down = price(&body);
    assert!(down.contains(r#"aria-sort="descending""#), "{down}");
    assert!(down.contains(&link("")), "{down}");
    assert_eq!(body.matches("aria-sort").count(), 1, "{body}");
}

/// A secret, unlisted, computed or unknown column never orders the list,
/// is no link, and is left out of the page's own links.
async fn only_listed_plain_columns_sort(pool: &Pool) {
    seed_books(pool).await;
    for sort in [
        "token",
        "-token",
        "hidden_rank",
        "shout",
        "nope",
        "",
        "-",
        "--title",
        "title%20DESC",
        "id",
    ] {
        let body = get(pool, &format!("/adminls_book?sort={sort}")).await;
        assert_eq!(books(&body), "dcb", "sort={sort}");
        let next = body
            .split("href=\"")
            .filter_map(|s| s.split('"').next())
            .find(|l| l.contains("page=2"))
            .unwrap_or_else(|| panic!("no next link: {body}"));
        assert!(!next.contains("sort"), "sort={sort}: {next}");
        for name in ["token", "hidden_rank", "shout"] {
            assert!(!body.contains(&format!("sort={name}")), "{name}: {body}");
        }
    }
    let body = get(pool, "/adminls_book").await;
    for label in ["Token", "Shout"] {
        let th = header(&body, label);
        assert!(!th.contains("href"), "{th}");
    }
}

/// The names of a target with a "view" hook come through the hook, so its
/// column sorts by the stored key: the order tells nothing about them.
async fn a_hooked_fk_sorts_by_its_key(pool: &Pool) {
    let _g = OWNERS_LOCK.lock().await;
    for (i, name) in ["zed", "amy"].into_iter().enumerate() {
        let mut o = Owner {
            id: Auto::default(),
            name: name.into(),
        };
        o.insert(pool).await.expect("insert owner");
        let mut c = Chew {
            id: Auto::default(),
            title: format!("chew-{i}"),
            owner_id: *o.id.get().expect("pk"),
        };
        c.insert(pool).await.expect("insert chew");
    }
    // Descending too: ascending by key is also the default order.
    for (sort, first, second) in [
        ("owner_id", ">zed<", ">amy<"),
        ("-owner_id", ">amy<", ">zed<"),
    ] {
        let body = get(pool, &format!("/adminls_chew?sort={sort}")).await;
        let at = |s: &str| body.find(s).unwrap_or_else(|| panic!("no {s}: {body}"));
        assert!(at(first) < at(second), "{sort}: {body}");
    }
}

/// A page past the end shows the last one; an empty narrowed list never
/// says the table has no rows.
async fn an_empty_page_never_says_the_table_is_empty(pool: &Pool) {
    let body = get(pool, "/adminls_item").await;
    assert!(body.contains("No rows yet"), "{body}");
    for title in ["one", "two", "three"] {
        seed(pool, title, false).await;
    }
    let body = get(pool, "/adminls_item?page=9").await;
    assert!(body.contains("Page 2 of 2"), "{body}");
    assert!(body.contains("three"), "{body}");
    let body = get(pool, "/adminls_item?page=9&count=skip").await;
    assert!(body.contains("No more rows"), "{body}");
    let body = get(pool, "/adminls_item?year=1999").await;
    assert!(body.contains("No rows in this period."), "{body}");
    let body = get(pool, "/adminls_item?trashed=1").await;
    assert!(body.contains("No deleted rows"), "{body}");
    assert!(!body.contains("No rows yet"), "{body}");
}

/// Where a bulk action posted with `form` returns to.
async fn bulk_target(pool: &Pool, form: &str) -> String {
    let req = Request::builder()
        .method("POST")
        .uri("/adminls_item/__action")
        .header("content-type", "application/x-www-form-urlencoded");
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix(PREFIX)
        .build();
    let res = app
        .oneshot(req.body(Body::from(form.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    res.headers()["location"].to_str().unwrap().to_owned()
}

/// The value of the hidden input `name`.
fn hidden(body: &str, name: &str) -> String {
    let at = format!(r#"<input type="hidden" name="{name}" value=""#);
    let (_, rest) = body
        .split_once(&at)
        .unwrap_or_else(|| panic!("no hidden {name}: {body}"));
    rest.split('"').next().unwrap().to_owned()
}

/// A bulk action goes back to the same filters, order and page, and never
/// off the list.
async fn a_bulk_action_keeps_the_list_state(pool: &Pool) {
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(seed(pool, &format!("a&b-{i}"), true).await);
    }
    let body = get(pool, "/adminls_item?q=a%26b&flag=true&sort=-title&page=2").await;
    let list = hidden(&body, "_list");
    let form = format!(
        "action=delete_selected&_selected={}&_list={}",
        ids[0],
        rustango::http::url_codec::url_encode(&list)
    );
    let to = bulk_target(pool, &form).await;
    let query = "q=a%26b&flag=true&sort=-title&page=2";
    assert_eq!(
        to,
        format!("{PREFIX}/adminls_item?{query}&_notice=deleted"),
        "{list}"
    );
    get(pool, to.strip_prefix(PREFIX).unwrap()).await;

    // Whatever `_list` says, it stays a query on this list.
    let form = format!(
        "action=delete_selected&_selected={}&_list=//evil.test/%3Fa%3D1",
        ids[1]
    );
    let to = bulk_target(pool, &form).await;
    assert!(
        to.starts_with(&format!("{PREFIX}/adminls_item?")) && !to.contains("//evil"),
        "{to}"
    );
}

/// The list's own form asks before it deletes, names the count, and its
/// answer deletes those rows.
async fn delete_selected_asks_first(pool: &Pool) {
    let mut ids = Vec::new();
    for t in ["one", "two", "three"] {
        ids.push(seed(pool, t, true).await);
    }
    let list = get(pool, "/adminls_item?flag=true").await;
    let ask = hidden(&list, "_ask");
    let form = format!(
        "action=delete_selected&_selected={}&_selected={}&_ask={ask}&_list=flag%3Dtrue",
        ids[0], ids[1]
    );
    let req = Request::builder()
        .method("POST")
        .uri("/adminls_item/__action")
        .header("content-type", "application/x-www-form-urlencoded");
    let (status, page) = send(pool, req, Body::from(form)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Delete 2 rows?"), "{page}");
    assert!(
        page.contains(r#"href="/adm/adminls_item?flag=true""#),
        "{page}"
    );
    // A soft delete can be undone.
    assert!(!page.contains("cannot be undone"), "{page}");
    for id in &ids[..2] {
        let row = format!(r#"name="_selected" value="{id}""#);
        assert!(page.contains(&row), "{page}");
    }
    assert!(!page.contains(r#"name="_ask""#), "{page}");
    let live = get(pool, "/adminls_item?count=skip").await;
    assert!(live.contains("one"), "deleted before the answer: {live}");

    let answer = format!(
        "action={}&_selected={}&_selected={}&_list={}",
        hidden(&page, "action"),
        ids[0],
        ids[1],
        rustango::http::url_codec::url_encode(&hidden(&page, "_list"))
    );
    let to = bulk_target(pool, &answer).await;
    assert_eq!(to, "/adm/adminls_item?flag=true&_notice=deleted");
    let left = get(pool, "/adminls_item").await;
    assert!(left.contains("1 row") && left.contains("three"), "{left}");
}

/// Keys spelled like the admin's own pages open and save; `.` and `..`,
/// which no URL can carry, are refused.
async fn keys_named_like_a_page_are_reachable(pool: &Pool) {
    for key in ["new", "__action", "__autocomplete"] {
        seed_slug(pool, key, "k", None).await;
    }
    let list = get(pool, "/adminls_slug").await;
    for path in ["%6Eew", "%5F_action", "%5F_autocomplete"] {
        assert!(list.contains(&format!("/adminls_slug/{path}")), "{list}");
        for uri in [
            format!("/adminls_slug/{path}"),
            format!("/adminls_slug/{path}/edit"),
        ] {
            let page = get(pool, &uri).await;
            assert!(page.contains("-title"), "{uri}: {page}");
        }
    }
    let form = "slug=new&title=changed&token=";
    let status = post(pool, "/adminls_slug/%6Eew", form).await;
    assert!(status.is_redirection(), "{status}");
    let page = get(pool, "/adminls_slug/%6Eew").await;
    assert!(page.contains("changed"), "{page}");

    for key in [".", ".."] {
        let req = Request::builder()
            .method("POST")
            .uri("/adminls_slug")
            .header("content-type", "application/x-www-form-urlencoded");
        let body = Body::from(format!("slug={key}&title=dots&token=k"));
        let (status, page) = send(pool, req, body).await;
        assert_eq!(status, StatusCode::OK, "{key}: {page}");
        assert!(page.contains(r#"id="slug-error""#), "{key}: {page}");
    }
    assert!(!get(pool, "/adminls_slug").await.contains("dots"));
}

/// "Clear" keeps the trash view and the order: neither is a filter.
async fn clear_all_stays_in_the_trash(pool: &Pool) {
    let body = get(pool, "/adminls_item?trashed=1&q=zzz&flag=true&sort=-title").await;
    let clear: Vec<&str> = body
        .split(r#"<a class="clear" href=""#)
        .chain(body.split(r#"<a class="btn btn-secondary" href=""#).skip(1))
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .filter(|s| s.contains("adminls_item"))
        .collect();
    assert!(!clear.is_empty(), "{body}");
    for link in clear {
        assert_eq!(link, format!("{PREFIX}/adminls_item?trashed=1&sort=-title"));
    }
}

/// With an action set in both bars, the bar whose Apply was pressed wins.
async fn the_pressed_action_bar_wins(pool: &Pool) {
    let id = seed(pool, "a", true).await;
    let both = format!("action=restore_selected&action_bottom=delete_selected&_selected={id}");
    let live = || async {
        let row = Item::objects().filter("id", id).fetch(pool).await;
        // The default scope hides a soft-deleted row.
        !row.expect("items").is_empty()
    };
    use rustango::sql::FetcherPool as _;
    assert!(post(pool, "/adminls_item/__action", &both)
        .await
        .is_redirection());
    assert!(live().await, "the top bar was pressed");
    let bottom = format!("{both}&_bar=bottom");
    assert!(post(pool, "/adminls_item/__action", &bottom)
        .await
        .is_redirection());
    assert!(!live().await, "the bottom bar was pressed");
}

/// The Delete button follows the "delete" right, Edit the "change" right.
async fn the_detail_page_shows_the_buttons_the_user_may_use(pool: &Pool) {
    let id = seed(pool, "a", true).await;
    let page = |perms: &'static [&'static str]| async move {
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix(PREFIX)
            .with_user_perms(perms.iter().map(|p| (*p).to_owned()))
            .build();
        let uri = format!("/adminls_item/{id}");
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&bytes).replace("&#x2F;", "/");
        (
            body.contains(&format!("/adminls_item/{id}/delete")),
            body.contains(&format!("/adminls_item/{id}/edit")),
        )
    };
    assert_eq!(
        page(&["adminls_item.view", "adminls_item.change"]).await,
        (false, true)
    );
    assert_eq!(
        page(&["adminls_item.view", "adminls_item.delete"]).await,
        (true, false)
    );
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        clear_all_stays_in_the_trash,
        the_pressed_action_bar_wins,
        the_detail_page_shows_the_buttons_the_user_may_use,
        a_bulk_action_keeps_the_list_state,
        delete_selected_asks_first,
        keys_named_like_a_page_are_reachable,
        an_empty_page_never_says_the_table_is_empty,
        autocomplete_without_search_columns_is_empty,
        equal_sort_keys_page_in_pk_order,
        links_keep_the_whole_filter_state,
        facet_show_all_keeps_the_filter_state,
        facet_show_all_is_capped,
        action_form_posts_under_the_prefix,
        edit_form_checks_a_true_bool,
        bool_facet_reads_true_and_toggles_off,
        soft_deleted_rows_leave_the_list,
        facet_and_date_counts_follow_the_filters,
        skip_count_tables_skip_facet_and_date_scans,
        string_pk_redirect_is_encoded,
        url_filters_skip_secret_and_unshown_fields,
        null_facet_lists_the_null_rows,
        empty_facet_lists_the_empty_rows,
        facet_reads_only_the_values_it_shows,
        capped_facet_counts_null_as_a_value,
        fk_facet_past_the_cut_is_reachable,
        uncounted_fk_facet_reads_an_active_value_past_the_cut,
        noncanonical_active_value_is_listed_once,
        bulk_action_selection_is_capped,
        reserved_name_facets_filter,
        a_nul_byte_in_search_or_a_filter_is_400,
        a_page_past_the_offset_cap_is_400,
        a_header_sorts_the_whole_list,
        a_header_shows_its_order_and_the_next_click,
        only_listed_plain_columns_sort,
        a_hooked_fk_sorts_by_its_key,
    ],
}
