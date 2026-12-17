//! Admin permission edges on every backend: a gate's extension session,
//! a locked flag on an inline add, a child table the user cannot view, and
//! a ViewSet create that sets a locked required field.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::admin::AdminSession;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_widget")]
#[allow(dead_code)]
pub struct Widget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub flag: bool,
}

rustango::register_admin_superuser_fields!(Widget, Change, [flag]);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_order")]
#[allow(dead_code)]
pub struct Order {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_line")]
#[allow(dead_code)]
pub struct Line {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aae_order", on = "id")]
    pub order_id: i64,
    pub qty: i64,
    pub flag: bool,
}

rustango::register_admin_superuser_fields!(Line, Add, [flag]);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_key")]
#[allow(dead_code)]
pub struct Key {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub owner_id: i64,
    #[rustango(max_length = 32)]
    pub label: String,
}

rustango::register_admin_superuser_fields!(Key, Add, [owner_id]);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_shelf", admin(actions = "delete_selected"))]
#[allow(dead_code)]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// Goes with its shelf.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_book")]
#[allow(dead_code)]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aae_shelf", on = "id", on_delete = "cascade")]
    pub shelf_id: i64,
}

/// Goes with its line.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_lnote")]
#[allow(dead_code)]
pub struct LineNote {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aae_line", on = "id", on_delete = "cascade")]
    pub line_id: i64,
}

/// Loses its shelf when the shelf goes.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_label")]
#[allow(dead_code)]
pub struct Label {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aae_shelf", on = "id", on_delete = "set_null")]
    pub shelf_id: Option<i64>,
}

/// A table the scoped user may not view, named by its rows' FK labels.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_owner", display = "name")]
#[allow(dead_code)]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aae_pet", display = "name")]
#[allow(dead_code)]
pub struct Pet {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(fk = "aae_owner", on = "id")]
    pub owner_id: i64,
}

rustango::register_admin_inline!(
    parent = "aae_order",
    child = "aae_line",
    fk = "order_id",
    extra = 1,
);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    fresh_table::<Widget>(pool).await;
    drop_table(pool, "aae_lnote").await;
    drop_table(pool, "aae_line").await;
    fresh_table::<Order>(pool).await;
    fresh_table::<Line>(pool).await;
    fresh_table::<LineNote>(pool).await;
    fresh_table::<Key>(pool).await;
    drop_table(pool, "aae_book").await;
    drop_table(pool, "aae_label").await;
    fresh_table::<Shelf>(pool).await;
    fresh_table::<Book>(pool).await;
    fresh_table::<Label>(pool).await;
    drop_table(pool, "aae_pet").await;
    fresh_table::<Owner>(pool).await;
    fresh_table::<Pet>(pool).await;
}

async fn send(app: axum::Router, method: &str, uri: &str, form: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn admin(pool: &Pool) -> rustango::admin::Builder {
    rustango::admin::Builder::new(pool.clone()).admin_prefix("")
}

fn perms(list: &[&str]) -> Vec<String> {
    list.iter().map(|p| (*p).to_owned()).collect()
}

async fn widget(pool: &Pool) -> i64 {
    let mut w = Widget {
        id: Auto::default(),
        name: "w".into(),
        flag: false,
    };
    w.insert(pool).await.expect("widget");
    *w.id.get().expect("pk")
}

async fn flag_of(pool: &Pool, id: i64) -> bool {
    Widget::objects()
        .fetch(pool)
        .await
        .expect("widgets")
        .into_iter()
        .find(|w| w.id.get() == Some(&id))
        .expect("widget")
        .flag
}

/// A custom gate that sets only `Extension<AdminSession>` is a signed-in
/// non-superuser, not "no login".
async fn extension_session_locks_superuser_fields(pool: &Pool) {
    let id = widget(pool).await;
    let member = admin(pool)
        .build()
        .layer(axum::Extension(AdminSession::new(7, "m", false)));
    let (status, body) = send(
        member,
        "POST",
        &format!("/aae_widget/{id}"),
        "name=x&flag=on",
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert!(!flag_of(pool, id).await, "a member must not set the flag");
    // The control: no login is full access.
    let (status, body) = send(
        admin(pool).build(),
        "POST",
        &format!("/aae_widget/{id}"),
        "name=x&flag=on",
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert!(flag_of(pool, id).await);
}

async fn order(pool: &Pool) -> i64 {
    let mut o = Order {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("order");
    *o.id.get().expect("pk")
}

/// A locked NOT NULL flag defaults on an inline add, as on the create form.
async fn inline_add_defaults_a_locked_flag(pool: &Pool) {
    let o = order(pool).await;
    let app = admin(pool)
        .with_user_perms(perms(&[
            "aae_order.view",
            "aae_order.change",
            "aae_line.view",
            "aae_line.add",
            "aae_line.change",
        ]))
        .build();
    let form = "name=o&aae_line-TOTAL_FORMS=1&aae_line-INITIAL_FORMS=0\
                &aae_line-0-qty=3&aae_line-0-flag=on";
    let (status, body) = send(app, "POST", &format!("/aae_order/{o}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let lines = Line::objects().fetch(pool).await.expect("lines");
    let line = lines.iter().find(|l| l.order_id == o).expect("added line");
    assert_eq!(line.qty, 3);
    assert!(!line.flag, "a member must not set the flag");
}

/// Without `{child}.view` the parent's pages show no child rows, and an
/// inline POST writes none.
async fn hidden_child_is_not_rendered_or_written(pool: &Pool) {
    let o = order(pool).await;
    let mut l = Line {
        id: Auto::default(),
        order_id: o,
        qty: 4242,
        flag: false,
    };
    l.insert(pool).await.expect("line");
    let parent_only = || {
        admin(pool)
            .with_user_perms(perms(&["aae_order.view", "aae_order.change"]))
            .build()
    };
    for uri in [format!("/aae_order/{o}"), format!("/aae_order/{o}/edit")] {
        let (status, html) = send(parent_only(), "GET", &uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {html}");
        assert!(!html.contains("4242"), "{uri} shows a hidden child row");
        assert!(!html.contains("aae_line-TOTAL_FORMS"), "{uri}");
    }
    let form = "name=o&aae_line-TOTAL_FORMS=1&aae_line-INITIAL_FORMS=0&aae_line-0-qty=7";
    let (status, body) = send(parent_only(), "POST", &format!("/aae_order/{o}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let lines = Line::objects().fetch(pool).await.expect("lines");
    assert_eq!(lines.iter().filter(|l| l.order_id == o).count(), 1);
}

/// A non-superuser create that sets a locked NOT NULL field is a 403,
/// single or bulk, and writes nothing.
async fn viewset_create_with_a_locked_required_field_is_forbidden(pool: &Pool) {
    let app = rustango::api::viewset::ViewSet::for_model(
        <Key as rustango::core::Model>::SCHEMA,
        &["id", "owner_id", "label"],
    )
    .allow_anonymous()
    .router("/keys", pool.clone());
    for body in [
        r#"{"owner_id": 9, "label": "k"}"#,
        r#"[{"owner_id": 9, "label": "k"}]"#,
    ] {
        let req = Request::builder()
            .method("POST")
            .uri("/keys")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{body}");
    }
    let keys = Key::objects().fetch(pool).await.expect("keys");
    assert!(keys.is_empty(), "a forbidden create wrote a row");
}

async fn shelf(pool: &Pool, books: usize) -> i64 {
    let mut s = Shelf {
        id: Auto::default(),
        name: "s".into(),
    };
    s.insert(pool).await.expect("shelf");
    let id = *s.id.get().expect("pk");
    for _ in 0..books {
        let mut b = Book {
            id: Auto::default(),
            shelf_id: id,
        };
        b.insert(pool).await.expect("book");
    }
    id
}

/// Without `{child}.delete` a delete that would cascade into child rows is a
/// 403, single or bulk; with it, or with no child rows, the delete runs.
async fn cascade_into_child_rows_needs_the_child_delete_perm(pool: &Pool) {
    let full = shelf(pool, 2).await;
    let empty = shelf(pool, 0).await;
    let with = |extra: &[&str]| {
        let mut p = perms(&["aae_shelf.view", "aae_shelf.change", "aae_shelf.delete"]);
        p.extend(perms(extra));
        admin(pool).with_user_perms(p).build()
    };
    let bulk = |id: i64| format!("action=delete_selected&_selected={id}");
    let (status, body) = send(with(&[]), "POST", &format!("/aae_shelf/{full}/delete"), "").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(with(&[]), "POST", "/aae_shelf/__action", &bulk(full)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A browser is told which child table blocks it, as the API is.
    let refusal = "the delete would also delete rows of `aae_book`";
    for (uri, form) in [
        (format!("/aae_shelf/{full}/delete"), String::new()),
        ("/aae_shelf/__action".to_owned(), bulk(full)),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(&uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "text/html")
            .body(Body::from(form))
            .unwrap();
        let res = with(&[]).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&bytes);
        let shown = html.replace("&#96;", "`").replace("&#x60;", "`");
        assert!(shown.contains(refusal), "{uri}: {html}");
    }
    let books = Book::objects().fetch(pool).await.expect("books");
    assert_eq!(books.len(), 2, "a refused delete cascaded");
    let (status, body) = send(with(&[]), "POST", &format!("/aae_shelf/{empty}/delete"), "").await;
    assert!(status.is_redirection(), "{status}: {body}");
    let (status, body) = send(
        with(&["aae_book.delete"]),
        "POST",
        "/aae_shelf/__action",
        &bulk(full),
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert!(Shelf::objects()
        .fetch(pool)
        .await
        .expect("shelves")
        .is_empty());
    assert!(Book::objects().fetch(pool).await.expect("books").is_empty());
}

/// An inline child delete that cascades into grandchild rows needs the
/// grandchild's delete perm, as the child's own delete does.
async fn inline_delete_cascade_needs_the_grandchild_delete_perm(pool: &Pool) {
    let o = order(pool).await;
    let mut l = Line {
        id: Auto::default(),
        order_id: o,
        qty: 1,
        flag: false,
    };
    l.insert(pool).await.expect("line");
    let line = *l.id.get().expect("pk");
    let mut n = LineNote {
        id: Auto::default(),
        line_id: line,
    };
    n.insert(pool).await.expect("note");
    let with = |extra: &[&str]| {
        let mut p = perms(&[
            "aae_order.view",
            "aae_order.change",
            "aae_line.view",
            "aae_line.change",
            "aae_line.delete",
        ]);
        p.extend(perms(extra));
        admin(pool).with_user_perms(p).build()
    };
    let form = format!(
        "name=o&aae_line-TOTAL_FORMS=1&aae_line-INITIAL_FORMS=1\
         &aae_line-0-id={line}&aae_line-0-qty=1&aae_line-0-DELETE=on"
    );
    let (status, body) = send(with(&[]), "POST", &format!("/aae_order/{o}"), &form).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("aae_lnote"), "{body}");
    assert_eq!(Line::objects().fetch(pool).await.expect("lines").len(), 1);
    assert_eq!(
        LineNote::objects().fetch(pool).await.expect("notes").len(),
        1
    );
    let (status, body) = send(
        with(&["aae_lnote.delete"]),
        "POST",
        &format!("/aae_order/{o}"),
        &form,
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert!(Line::objects().fetch(pool).await.expect("lines").is_empty());
    assert!(LineNote::objects()
        .fetch(pool)
        .await
        .expect("notes")
        .is_empty());
}

/// A delete that sets a child's FK to NULL needs the child's change perm.
async fn set_null_into_child_rows_needs_the_child_change_perm(pool: &Pool) {
    let id = shelf(pool, 0).await;
    let mut l = Label {
        id: Auto::default(),
        shelf_id: Some(id),
    };
    l.insert(pool).await.expect("label");
    let with = |extra: &[&str]| {
        let mut p = perms(&["aae_shelf.view", "aae_shelf.change", "aae_shelf.delete"]);
        p.extend(perms(extra));
        admin(pool).with_user_perms(p).build()
    };
    let bulk = format!("action=delete_selected&_selected={id}");
    for (uri, form) in [
        (format!("/aae_shelf/{id}/delete"), String::new()),
        ("/aae_shelf/__action".to_owned(), bulk.clone()),
    ] {
        let (status, body) = send(with(&[]), "POST", &uri, &form).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert!(body.contains("change rows of"), "{uri}: {body}");
    }
    let labels = Label::objects().fetch(pool).await.expect("labels");
    assert_eq!(labels[0].shelf_id, Some(id), "a refused delete set the FK");
    let (status, body) = send(
        with(&["aae_label.change"]),
        "POST",
        "/aae_shelf/__action",
        &bulk,
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    let labels = Label::objects().fetch(pool).await.expect("labels");
    assert_eq!(labels[0].shelf_id, None);
}

/// The Add link on the home tile and the list page follows `add`, not
/// `change`, and a read-only model shows none.
async fn home_add_link_follows_the_add_permission(pool: &Pool) {
    let add_link = "/aae_widget/new";
    for (held, read_only, shown) in [
        (&["aae_widget.view", "aae_widget.change"][..], false, false),
        (&["aae_widget.view", "aae_widget.add"][..], false, true),
        (&["aae_widget.view", "aae_widget.add"][..], true, false),
    ] {
        for uri in ["/", "/aae_widget"] {
            let mut builder = admin(pool).with_user_perms(perms(held));
            if read_only {
                builder = builder.read_only(["aae_widget"]);
            }
            let (status, body) = send(builder.build(), "GET", uri, "").await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(
                body.contains(add_link),
                shown,
                "{uri} {held:?} read_only={read_only}: {body}"
            );
        }
    }
}

/// Under fixed perms a hidden table shows nowhere: not as FK labels, in the
/// docs, through its autocomplete, on the home page, nor as a 403 to a
/// visitor no gate signed in.
async fn a_hidden_table_leaks_through_no_path(pool: &Pool) {
    let mut owner = Owner {
        id: Auto::default(),
        name: "leaky_owner_name".into(),
    };
    owner.insert(pool).await.expect("owner");
    let mut pet = Pet {
        id: Auto::default(),
        name: "rex".into(),
        owner_id: *owner.id.get().unwrap(),
    };
    pet.insert(pool).await.expect("pet");
    let pet_id = *pet.id.get().unwrap();
    let scoped = || {
        admin(pool)
            .with_user_perms(perms(&["aae_pet.view", "aae_pet.change"]))
            .build()
    };
    // Control: with the owner visible, the list labels the FK.
    let (status, body) = send(admin(pool).build(), "GET", "/aae_pet", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("leaky_owner_name"),
        "the FK label path is live: {body}"
    );
    for uri in [
        "/aae_pet".to_owned(),
        format!("/aae_pet/{pet_id}"),
        format!("/aae_pet/{pet_id}/edit"),
        "/__docs".to_owned(),
        "/".to_owned(),
    ] {
        let (status, body) = send(scoped(), "GET", &uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(
            !body.contains("leaky_owner_name"),
            "{uri} names a hidden row"
        );
        assert!(
            !body.contains("href=\"/aae_owner"),
            "{uri} links the hidden table"
        );
    }
    let (_, body) = send(scoped(), "GET", "/__docs", "").await;
    assert!(
        !body.contains("docs-table\">aae_owner<"),
        "the docs list a hidden table"
    );
    // Nobody signed in: a hidden table is not even named as a permission.
    for uri in ["/aae_owner", "/aae_owner/__autocomplete?q=leaky"] {
        let (status, body) = send(scoped(), "GET", uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert!(
            !body.contains("leaky_owner_name") && !body.contains(".view"),
            "{uri}: {body}"
        );
    }
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        a_hidden_table_leaks_through_no_path,
        home_add_link_follows_the_add_permission,
        cascade_into_child_rows_needs_the_child_delete_perm,
        inline_delete_cascade_needs_the_grandchild_delete_perm,
        set_null_into_child_rows_needs_the_child_change_perm,
        extension_session_locks_superuser_fields,
        inline_add_defaults_a_locked_flag,
        hidden_child_is_not_rendered_or_written,
        viewset_create_with_a_locked_required_field_is_forbidden,
    ],
);
