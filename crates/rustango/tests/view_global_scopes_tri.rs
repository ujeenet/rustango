//! `ViewSet` and the template views apply the model's global scopes:
//! a row every `QuerySet` hides is not listed, counted, read or written (#1746).
//! The ViewSet list follows `default_order` (#2047).
//! The ViewSet soft-deletes on `DELETE` and hides soft-deleted rows (#1998);
//! so do the template views (#2082).

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    any(feature = "admin", feature = "tenancy"),
    feature = "template_views"
))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::api::viewset::ViewSet;
use rustango::core::{Filter, Model as _, Op, SqlValue, WhereExpr};
use rustango::orm::shortcuts::SoftDeleteShortcuts as _;
use rustango::sql::{Auto, CounterPool as _, FetcherPool as _, ForeignKey, Pool, UpdaterPool as _};
use rustango::templates::views::BulkActionFn;
use rustango::templates::views::{DeleteView, DetailView, ListView, UpdateView};
use rustango::{tri_dialect_test, Model};
use tera::Tera;
use tower::ServiceExt as _;

fn visible_only() -> WhereExpr {
    WhereExpr::Predicate(Filter::new("visible", Op::Eq, SqlValue::Bool(true)))
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "scope1746_note",
    app = "scope1746",
    global_scope(name = "visible", apply = visible_only)
)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub tag: String,
    pub visible: bool,
}

/// A top-level OR, so an appended search clause must not bind into it.
fn listed_only() -> WhereExpr {
    WhereExpr::Or(vec![
        WhereExpr::Predicate(Filter::new("visible", Op::Eq, SqlValue::Bool(true))),
        WhereExpr::Predicate(Filter::new("name", Op::Eq, SqlValue::from("keep"))),
    ])
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "scope1746_owner",
    app = "scope1746",
    display = "name",
    global_scope(name = "listed", apply = listed_only)
)]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub visible: bool,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "scope1746_pet", app = "scope1746")]
pub struct Pet {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub tag: String,
    pub owner_id: ForeignKey<Owner, i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "scope1998_memo", app = "scope1746")]
pub struct Memo {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub tag: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "order2047_rank", app = "scope1746", default_order = "-rank")]
pub struct Ranked {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub rank: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "scope_shelf", app = "scope1746")]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

/// Goes with its shelf, trashed or not.
#[derive(Model, Debug, Clone)]
#[rustango(table = "scope_book", app = "scope1746")]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "scope_shelf", on = "id", on_delete = "cascade")]
    pub shelf_id: i64,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

const CSRF: &str = "scope1746-csrf-token-scope1746-csrf-token-x";

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Pet::SCHEMA.table).await;
    rustango::testkit::matrix::drop_table(pool, Book::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Shelf>(pool).await;
    rustango::testkit::matrix::fresh_table::<Book>(pool).await;
    rustango::testkit::matrix::fresh_table::<Owner>(pool).await;
    rustango::testkit::matrix::fresh_table::<Pet>(pool).await;
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::testkit::matrix::fresh_table::<Memo>(pool).await;
    rustango::testkit::matrix::fresh_table::<Ranked>(pool).await;
}

/// A custom bulk action that writes unscoped, so only the PK narrowing
/// keeps a hidden row out of it.
fn retag_action() -> BulkActionFn {
    Arc::new(|pool, pks| {
        Box::pin(async move {
            Note::objects()
                .without_global_scopes()
                .filter("id__in", SqlValue::List(pks.to_vec()))
                .update()
                .set("tag", "m")
                .execute(pool)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    })
}

/// Seeds three visible rows and two hidden ones; returns `(visible, hidden)` PKs.
async fn seed(pool: &Pool) -> (Vec<i64>, Vec<i64>) {
    let (mut shown, mut hidden) = (Vec::new(), Vec::new());
    for (tag, visible) in [
        ("a", true),
        ("h", false),
        ("b", true),
        ("h", false),
        ("c", true),
    ] {
        let mut row = Note {
            id: Auto::default(),
            tag: tag.into(),
            visible,
        };
        row.insert(pool).await.expect("seed row");
        let pk = *row.id.get().expect("pk");
        if visible {
            shown.push(pk)
        } else {
            hidden.push(pk)
        }
    }
    (shown, hidden)
}

async fn all_rows(pool: &Pool) -> Vec<Note> {
    Note::objects()
        .without_global_scopes()
        .fetch(pool)
        .await
        .expect("unscoped fetch")
}

fn tera() -> Arc<Tera> {
    let mut t = Tera::default();
    t.add_raw_templates(vec![
        (
            "list.html",
            "rows={{ object_list | length }} total={{ total }}",
        ),
        ("detail.html", "tag={{ object.tag }}"),
        ("form.html", "form"),
        ("confirm.html", "confirm"),
        ("bulk.html", "objects={{ objects | length }}"),
        (
            "pets.html",
            r#"{% for r in object_list %}{{ r.tag }}:{{ r.owner_id_display | default(value="-") }};{% endfor %}"#,
        ),
    ])
    .unwrap();
    Arc::new(t)
}

fn app(pool: &Pool) -> axum::Router {
    let t = tera();
    ViewSet::for_model(Note::SCHEMA, &["id", "tag", "visible"])
        .allow_anonymous()
        .filter_fields(&["tag"])
        .search_fields(&["tag"])
        .router("/api/notes", pool.clone())
        .merge(
            ViewSet::for_model(Note::SCHEMA, &["id", "tag", "visible"])
                .allow_anonymous()
                .cursor_pagination("id")
                .router("/api/cursor", pool.clone()),
        )
        .merge(
            ListView::for_model(Note::SCHEMA)
                .allow_anonymous()
                .template("list.html")
                .filter_fields(&["tag"])
                .bulk_actions(true)
                .action("retag", "Retag", retag_action())
                .with_delete_confirmation(true)
                .with_delete_confirmation_template("bulk.html")
                .router("/notes", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Pet::SCHEMA)
                .allow_anonymous()
                .template("pets.html")
                .with_fk_display(true)
                .router("/pets", t.clone(), pool.clone()),
        )
        .merge(
            ViewSet::for_model(Owner::SCHEMA, &["id", "name", "visible"])
                .allow_anonymous()
                .search_fields(&["name"])
                .router("/api/owners", pool.clone()),
        )
        .merge(
            ViewSet::for_model(Memo::SCHEMA, &["id", "tag", "deleted_at"])
                .allow_anonymous()
                .router("/api/memos", pool.clone()),
        )
        .merge(
            ViewSet::for_model(Pet::SCHEMA, &["id", "tag", "owner_id"])
                .allow_anonymous()
                .router("/api/pets", pool.clone()),
        )
        .merge(
            ViewSet::for_model(Pet::SCHEMA, &["id", "tag", "owner_id"])
                .allow_anonymous()
                .related_filter(
                    "owner_id",
                    |_: &std::collections::HashMap<String, String>, _| {
                        vec![WhereExpr::Predicate(Filter::new(
                            "name",
                            Op::Eq,
                            SqlValue::from("ann"),
                        ))]
                    },
                )
                .router("/api/ann-pets", pool.clone()),
        )
        .merge(
            ListView::for_model(Memo::SCHEMA)
                .allow_anonymous()
                .template("list.html")
                .bulk_actions(true)
                .router("/memos", t.clone(), pool.clone()),
        )
        .merge(
            DetailView::for_model(Memo::SCHEMA)
                .allow_anonymous()
                .template("detail.html")
                .router("/memos", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Memo::SCHEMA, &["tag", "deleted_at"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/memos")
                .router("/memos", t.clone(), pool.clone()),
        )
        .merge(
            DeleteView::for_model(Memo::SCHEMA)
                .allow_anonymous()
                .template("confirm.html")
                .success_url("/memos")
                .router("/memos", t.clone(), pool.clone()),
        )
        .merge(
            ViewSet::for_model(Shelf::SCHEMA, &["id"])
                .allow_anonymous()
                .router("/api/shelves", pool.clone()),
        )
        .merge(
            ViewSet::for_model(Ranked::SCHEMA, &["id", "rank"])
                .allow_anonymous()
                .router("/api/ranked", pool.clone()),
        )
        .merge(
            DetailView::for_model(Note::SCHEMA)
                .allow_anonymous()
                .template("detail.html")
                .router("/notes", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Note::SCHEMA, &["tag", "visible"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/notes")
                .router("/notes", t.clone(), pool.clone()),
        )
        .merge(
            DeleteView::for_model(Note::SCHEMA)
                .allow_anonymous()
                .template("confirm.html")
                .success_url("/notes")
                .router("/notes", t, pool.clone()),
        )
}

async fn send(
    pool: &Pool,
    method: Method,
    uri: &str,
    ctype: &str,
    body: &str,
) -> (StatusCode, String) {
    let body = if ctype.starts_with("application/x-www-form-urlencoded") {
        format!("_csrf={CSRF}&{body}")
    } else {
        body.to_owned()
    };
    let resp = app(pool)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, ctype)
                .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn get(pool: &Pool, uri: &str) -> (StatusCode, String) {
    send(pool, Method::GET, uri, "text/plain", "").await
}

const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not JSON ({e}): {body}"))
}

async fn viewset_list_hides_scoped_rows(pool: &Pool) {
    seed(pool).await;
    let (status, body) = get(pool, "/api/notes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v = json(&body);
    assert_eq!(v["count"], 3, "{body}");
    assert_eq!(v["results"].as_array().unwrap().len(), 3, "{body}");

    for uri in ["/api/notes?tag=h", "/api/notes?search=h"] {
        let (_, body) = get(pool, uri).await;
        assert_eq!(json(&body)["count"], 0, "{uri}: {body}");
    }

    let (_, body) = get(pool, "/api/cursor").await;
    assert_eq!(
        json(&body)["results"].as_array().unwrap().len(),
        3,
        "{body}"
    );
}

async fn viewset_pk_actions_404_on_hidden_rows(pool: &Pool) {
    let (shown, hidden) = seed(pool).await;
    let h = hidden[0];
    let (status, _) = get(pool, &format!("/api/notes/{}", shown[0])).await;
    assert_eq!(status, StatusCode::OK, "control: a visible row reads");

    let (status, _) = get(pool, &format!("/api/notes/{h}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "retrieve");
    let put = r#"{"tag":"x","visible":true}"#;
    let (status, _) = send(pool, Method::PUT, &format!("/api/notes/{h}"), JSON, put).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "update");
    let (status, _) = send(
        pool,
        Method::PATCH,
        &format!("/api/notes/{h}"),
        JSON,
        r#"{"tag":"x"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "partial update");
    let (status, _) = send(pool, Method::DELETE, &format!("/api/notes/{h}"), JSON, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "destroy");

    let rows = all_rows(pool).await;
    assert_eq!(rows.len(), 5, "nothing deleted");
    assert!(
        rows.iter().filter(|r| !r.visible).all(|r| r.tag == "h"),
        "nothing updated"
    );
}

async fn list_view_hides_scoped_rows(pool: &Pool) {
    seed(pool).await;
    let (status, body) = get(pool, "/notes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "rows=3 total=3");
    let (_, body) = get(pool, "/notes?tag=h").await;
    assert_eq!(body, "rows=0 total=0");
}

async fn detail_update_delete_views_404_on_hidden_rows(pool: &Pool) {
    let (shown, hidden) = seed(pool).await;
    let h = hidden[0];
    let (status, _) = get(pool, &format!("/notes/{}", shown[0])).await;
    assert_eq!(status, StatusCode::OK, "control: a visible row renders");

    for uri in [
        format!("/notes/{h}"),
        format!("/notes/{h}/edit"),
        format!("/notes/{h}/delete"),
    ] {
        let (status, _) = get(pool, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {uri}");
    }
    let (status, _) = send(
        pool,
        Method::POST,
        &format!("/notes/{h}/edit"),
        FORM,
        "tag=x&visible=true",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "UpdateView POST");
    let (status, _) = send(pool, Method::POST, &format!("/notes/{h}/delete"), FORM, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "DeleteView POST");

    let rows = all_rows(pool).await;
    assert_eq!(rows.len(), 5, "nothing deleted");
    assert!(
        rows.iter().filter(|r| !r.visible).all(|r| r.tag == "h"),
        "nothing updated"
    );
}

async fn bulk_delete_skips_hidden_rows(pool: &Pool) {
    let (shown, hidden) = seed(pool).await;
    let pick = format!(
        "action=delete_selected&_selected_action={}&_selected_action={}",
        hidden[0], shown[0]
    );
    let (status, body) = send(pool, Method::POST, "/notes", FORM, &pick).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body, "objects=1",
        "the confirm page lists only the visible row"
    );

    let (status, body) = send(
        pool,
        Method::POST,
        "/notes",
        FORM,
        &format!("{pick}&confirmed=true"),
    )
    .await;
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = all_rows(pool).await;
    assert_eq!(rows.len(), 4);
    assert!(
        rows.iter().any(|r| *r.id.get().unwrap() == hidden[0]),
        "hidden row kept"
    );
    assert_eq!(Note::objects().count(pool).await.unwrap(), 2);
}

async fn note(pool: &Pool, pk: i64) -> Option<Note> {
    all_rows(pool)
        .await
        .into_iter()
        .find(|r| *r.id.get().unwrap() == pk)
}

async fn viewset_writes_on_visible_rows_work(pool: &Pool) {
    let (shown, _) = seed(pool).await;
    let (status, body) = send(
        pool,
        Method::PATCH,
        &format!("/api/notes/{}", shown[0]),
        JSON,
        r#"{"tag":"p"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH: {body}");
    assert_eq!(json(&body)["tag"], "p");
    let put = r#"{"tag":"u","visible":true}"#;
    let uri = format!("/api/notes/{}", shown[1]);
    let (status, body) = send(pool, Method::PUT, &uri, JSON, put).await;
    assert_eq!(status, StatusCode::OK, "PUT: {body}");
    assert_eq!(json(&body)["tag"], "u");
    let uri = format!("/api/notes/{}", shown[2]);
    let (status, _) = send(pool, Method::DELETE, &uri, JSON, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "DELETE");

    assert_eq!(note(pool, shown[0]).await.unwrap().tag, "p");
    assert_eq!(note(pool, shown[1]).await.unwrap().tag, "u");
    assert!(note(pool, shown[2]).await.is_none(), "deleted");
}

async fn viewset_update_out_of_scope_is_204(pool: &Pool) {
    let (shown, _) = seed(pool).await;
    let uri = format!("/api/notes/{}", shown[0]);
    let (status, body) = send(pool, Method::PATCH, &uri, JSON, r#"{"visible":false}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "PATCH: {body}");
    assert!(body.is_empty(), "no row echoed: {body}");
    let uri = format!("/api/notes/{}", shown[1]);
    let put = r#"{"tag":"q","visible":false}"#;
    let (status, body) = send(pool, Method::PUT, &uri, JSON, put).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "PUT: {body}");

    assert!(
        !note(pool, shown[0]).await.unwrap().visible,
        "PATCH committed"
    );
    let moved = note(pool, shown[1]).await.unwrap();
    assert!(!moved.visible && moved.tag == "q", "PUT committed");
}

/// A create a global scope hides is written; only its key is echoed.
async fn viewset_create_out_of_scope_echoes_its_key(pool: &Pool) {
    let (status, body) = send(
        pool,
        Method::POST,
        "/api/notes",
        JSON,
        r#"{"tag":"n","visible":false}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let echoed = json(&body);
    assert!(
        echoed["id"].is_i64(),
        "the key, never an empty body: {body}"
    );
    assert!(
        echoed.get("tag").is_none(),
        "the hidden row is not echoed: {body}"
    );

    let (status, body) = send(
        pool,
        Method::POST,
        "/api/notes",
        JSON,
        r#"{"tag":"v","visible":true}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(json(&body)["tag"], "v");

    let bulk = r#"[{"tag":"bv","visible":true},{"tag":"bh","visible":false}]"#;
    let (status, body) = send(pool, Method::POST, "/api/notes", JSON, bulk).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let v = json(&body);
    assert_eq!(v[0]["tag"], "bv", "{body}");
    assert!(v[1].is_null(), "hidden entry not echoed: {body}");

    let tags: Vec<String> = all_rows(pool).await.into_iter().map(|r| r.tag).collect();
    assert_eq!(tags.len(), 4, "every row written: {tags:?}");
}

async fn custom_bulk_action_gets_only_visible_pks(pool: &Pool) {
    let (shown, hidden) = seed(pool).await;
    let pick = format!(
        "action=retag&_selected_action={}&_selected_action={}",
        hidden[0], shown[0]
    );
    let (status, body) = send(pool, Method::POST, "/notes", FORM, &pick).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(note(pool, shown[0]).await.unwrap().tag, "m", "visible row");
    assert_eq!(note(pool, hidden[0]).await.unwrap().tag, "h", "hidden row");
}

async fn template_writes_on_visible_rows_work(pool: &Pool) {
    let (shown, _) = seed(pool).await;
    let (status, body) = send(
        pool,
        Method::POST,
        &format!("/notes/{}/edit", shown[0]),
        FORM,
        "tag=e&visible=true",
    )
    .await;
    assert!(status.is_redirection(), "UpdateView: {status}: {body}");
    let uri = format!("/notes/{}/delete", shown[1]);
    let (status, body) = send(pool, Method::POST, &uri, FORM, "").await;
    assert!(status.is_redirection(), "DeleteView: {status}: {body}");

    assert_eq!(note(pool, shown[0]).await.unwrap().tag, "e");
    assert!(note(pool, shown[1]).await.is_none(), "deleted");
}

/// Seeds `ann` (visible), `bob` (hidden) and `keep` (listed by name).
async fn seed_owners(pool: &Pool) -> Vec<i64> {
    let mut pks = Vec::new();
    for (name, visible) in [("ann", true), ("bob", false), ("keep", false)] {
        let mut o = Owner {
            id: Auto::default(),
            name: name.into(),
            visible,
        };
        o.insert(pool).await.expect("seed owner");
        pks.push(*o.id.get().expect("pk"));
    }
    pks
}

async fn fk_display_skips_scoped_out_targets(pool: &Pool) {
    let owners = seed_owners(pool).await;
    for (tag, owner) in [("p1", owners[0]), ("p2", owners[1])] {
        let mut p = Pet {
            id: Auto::default(),
            tag: tag.into(),
            owner_id: ForeignKey::new(owner),
        };
        p.insert(pool).await.expect("seed pet");
    }
    let (status, body) = get(pool, "/pets").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "p1:ann;p2:-;");
}

/// A write may not point an FK at a row the target's scopes hide, nor
/// outside a `related_filter`; nothing is written.
async fn viewset_fk_must_point_at_a_visible_row(pool: &Pool) {
    let owners = seed_owners(pool).await;
    let (ann, bob, keep) = (owners[0], owners[1], owners[2]);
    let post = |uri: &'static str, owner: i64| async move {
        let body = format!(r#"{{"tag":"t","owner_id":{owner}}}"#);
        send(pool, Method::POST, uri, JSON, &body).await
    };
    let (status, body) = post("/api/pets", bob).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "hidden owner: {body}"
    );
    let bulk = format!(r#"[{{"tag":"t","owner_id":{ann}}},{{"tag":"t","owner_id":{bob}}}]"#);
    let (status, body) = send(pool, Method::POST, "/api/pets", JSON, &bulk).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "bulk: {body}");
    let (status, body) = post("/api/ann-pets", keep).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "related_filter: {body}"
    );
    let pets = || async { Pet::objects().fetch(pool).await.expect("pets") };
    assert!(pets().await.is_empty(), "a refused write left a row");

    let (status, body) = post("/api/pets", keep).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = post("/api/ann-pets", ann).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let pk = pets().await[0].id.get().copied().expect("pk");
    for uri in ["/api/pets", "/api/ann-pets"] {
        let (status, body) = send(
            pool,
            Method::PATCH,
            &format!("{uri}/{pk}"),
            JSON,
            &format!(r#"{{"owner_id":{bob}}}"#),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{uri} update: {body}"
        );
    }
    let owners: Vec<i64> = pets().await.iter().map(|p| *p.owner_id.key()).collect();
    assert!(
        !owners.contains(&bob),
        "an update moved a pet to a hidden owner"
    );
}

/// An update may resend the FK it already holds, even to a hidden parent;
/// moving it to another hidden parent is still refused.
async fn viewset_update_keeps_an_unchanged_hidden_fk(pool: &Pool) {
    let owners = seed_owners(pool).await;
    let bob = owners[1];
    let mut cid = Owner {
        id: Auto::default(),
        name: "cid".into(),
        visible: false,
    };
    cid.insert(pool).await.expect("hidden owner");
    let cid = *cid.id.get().expect("pk");
    let mut pet = Pet {
        id: Auto::default(),
        tag: "old".into(),
        owner_id: ForeignKey::new(bob),
    };
    pet.insert(pool).await.expect("pet of a hidden owner");
    let pk = *pet.id.get().expect("pk");
    let patch = |body: String| async move {
        send(pool, Method::PATCH, &format!("/api/pets/{pk}"), JSON, &body).await
    };
    let (status, body) = patch(format!(r#"{{"tag":"new","owner_id":{bob}}}"#)).await;
    assert_eq!(status, StatusCode::OK, "unchanged FK: {body}");
    let (status, body) = send(
        pool,
        Method::PUT,
        &format!("/api/pets/{pk}"),
        JSON,
        &format!(r#"{{"tag":"put","owner_id":{bob}}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT with the unchanged FK: {body}");
    let (status, body) = patch(format!(r#"{{"owner_id":{cid}}}"#)).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "moved to hidden: {body}"
    );
    let pets = Pet::objects().fetch(pool).await.expect("pets");
    assert_eq!(
        (pets[0].tag.as_str(), *pets[0].owner_id.key()),
        ("put", bob)
    );
}

async fn search_narrows_an_or_scope(pool: &Pool) {
    seed_owners(pool).await;
    let (_, body) = get(pool, "/api/owners").await;
    assert_eq!(json(&body)["count"], 2, "{body}");
    for (q, n) in [("ann", 1), ("keep", 1), ("bob", 0)] {
        let (_, body) = get(pool, &format!("/api/owners?search={q}")).await;
        let v = json(&body);
        assert_eq!(v["count"], n, "?search={q}: {body}");
        assert_eq!(v["results"].as_array().unwrap().len(), n, "{body}");
    }
}

async fn memos(pool: &Pool) -> Vec<Memo> {
    Memo::objects()
        .without_global_scopes()
        .fetch(pool)
        .await
        .expect("memos")
}

/// DELETE stamps `deleted_at`, and every action then treats the row as gone (#1998).
async fn viewset_soft_deletes_and_hides_deleted_rows(pool: &Pool) {
    let mut pks = Vec::new();
    for tag in ["a", "b"] {
        let mut m = Memo {
            id: Auto::default(),
            tag: tag.into(),
            deleted_at: None,
        };
        m.insert(pool).await.expect("seed memo");
        pks.push(*m.id.get().expect("pk"));
    }
    let gone = format!("/api/memos/{}", pks[0]);
    let (status, _) = send(pool, Method::DELETE, &gone, JSON, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "DELETE");

    let rows = memos(pool).await;
    assert_eq!(rows.len(), 2, "the row is kept, not deleted");
    let row = rows
        .iter()
        .find(|m| *m.id.get().unwrap() == pks[0])
        .unwrap();
    assert!(row.deleted_at.is_some(), "deleted_at stamped");

    let (_, body) = get(pool, "/api/memos").await;
    let v = json(&body);
    assert_eq!(v["count"], 1, "{body}");
    assert_eq!(v["results"][0]["tag"], "b", "{body}");
    let (status, _) = get(pool, &gone).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "retrieve");
    let (status, _) = send(pool, Method::PATCH, &gone, JSON, r#"{"tag":"x"}"#).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "update");
    let (status, _) = send(pool, Method::DELETE, &gone, JSON, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "second DELETE");
    let rows = memos(pool).await;
    let row = rows
        .iter()
        .find(|m| *m.id.get().unwrap() == pks[0])
        .unwrap();
    assert_eq!(row.tag, "a", "a deleted row is not updated");
}

async fn seed_memos(pool: &Pool, tags: &[&str]) -> Vec<i64> {
    let mut pks = Vec::new();
    for tag in tags {
        let mut m = Memo {
            id: Auto::default(),
            tag: (*tag).into(),
            deleted_at: None,
        };
        m.insert(pool).await.expect("seed memo");
        pks.push(*m.id.get().expect("pk"));
    }
    pks
}

async fn memo(pool: &Pool, pk: i64) -> Memo {
    memos(pool)
        .await
        .into_iter()
        .find(|m| *m.id.get().unwrap() == pk)
        .expect("memo row")
}

/// A request body cannot stamp or clear `deleted_at` (#2074).
async fn viewset_body_cannot_set_deleted_at(pool: &Pool) {
    let pks = seed_memos(pool, &["a"]).await;
    let uri = format!("/api/memos/{}", pks[0]);
    let stamp = r#"{"tag":"x","deleted_at":"2020-01-01T00:00:00Z"}"#;
    for method in [Method::PATCH, Method::PUT] {
        let (status, body) = send(pool, method.clone(), &uri, JSON, stamp).await;
        assert!(status.is_success(), "{method}: {status} {body}");
        let row = memo(pool, pks[0]).await;
        assert_eq!(row.tag, "x", "{method}: the rest of the body is written");
        assert!(row.deleted_at.is_none(), "{method} soft-deleted the row");
        let (status, body) = get(pool, &uri).await;
        assert_eq!(status, StatusCode::OK, "{method} hid the row: {body}");
    }
    let (status, body) = send(pool, Method::POST, "/api/memos", JSON, stamp).await;
    assert!(status.is_success(), "create: {status} {body}");
    assert!(
        memos(pool).await.iter().all(|m| m.deleted_at.is_none()),
        "create stamped deleted_at"
    );
}

/// DeleteView and `delete_selected` soft-delete; the other template views hide the row (#2082).
async fn template_views_soft_delete_and_hide_deleted_rows(pool: &Pool) {
    let pks = seed_memos(pool, &["a", "b", "c"]).await;
    let (status, body) = send(
        pool,
        Method::POST,
        &format!("/memos/{}/delete", pks[0]),
        FORM,
        "",
    )
    .await;
    assert!(status.is_redirection(), "DeleteView: {status} {body}");
    let pick = format!(
        "action=delete_selected&_selected_action={}&confirmed=true",
        pks[1]
    );
    let (status, body) = send(pool, Method::POST, "/memos", FORM, &pick).await;
    assert!(status.is_redirection(), "delete_selected: {status} {body}");

    let rows = memos(pool).await;
    assert_eq!(rows.len(), 3, "rows are kept, not deleted");
    assert!(
        memo(pool, pks[0]).await.deleted_at.is_some(),
        "DeleteView stamped"
    );
    assert!(
        memo(pool, pks[1]).await.deleted_at.is_some(),
        "bulk stamped"
    );

    let (_, body) = get(pool, "/memos").await;
    assert_eq!(body, "rows=1 total=1", "list");
    let gone = pks[0];
    for uri in [
        format!("/memos/{gone}"),
        format!("/memos/{gone}/edit"),
        format!("/memos/{gone}/delete"),
    ] {
        let (status, _) = get(pool, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {uri}");
    }
    let (status, _) = send(
        pool,
        Method::POST,
        &format!("/memos/{gone}/edit"),
        FORM,
        "tag=x",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "UpdateView POST");
    assert_eq!(
        memo(pool, gone).await.tag,
        "a",
        "a deleted row is not updated"
    );

    // The form cannot set `deleted_at` on a live row.
    let live = pks[2];
    let (status, body) = send(
        pool,
        Method::POST,
        &format!("/memos/{live}/edit"),
        FORM,
        "tag=y&deleted_at=2020-01-01T00:00",
    )
    .await;
    assert!(status.is_redirection(), "UpdateView: {status} {body}");
    let row = memo(pool, live).await;
    assert_eq!(row.tag, "y");
    assert!(row.deleted_at.is_none(), "UpdateView soft-deleted the row");
}

/// A destroy cascades into a trashed child too: the hidden row is not
/// judged as one outside the child's scope.
async fn viewset_destroy_cascades_into_trashed_children(pool: &Pool) {
    let mut shelf = Shelf {
        id: Auto::default(),
    };
    shelf.insert(pool).await.expect("seed shelf");
    let id = *shelf.id.get().expect("pk");
    for trash in [false, true] {
        let mut b = Book {
            id: Auto::default(),
            shelf_id: id,
            deleted_at: None,
        };
        b.insert(pool).await.expect("seed book");
        if trash {
            b.soft_delete(pool).await.expect("trash book");
        }
    }
    let uri = format!("/api/shelves/{id}");
    let (status, body) = send(pool, Method::DELETE, &uri, JSON, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let left = Book::objects().with_trashed().count(pool).await.unwrap();
    assert_eq!(left, 0, "the books go with their shelf");
}

/// The list follows the model's `default_order`, ties broken by the PK (#2047).
async fn viewset_lists_in_default_order(pool: &Pool) {
    // Explicit PKs, inserted out of order, so a tie shows the tiebreak.
    for (id, rank) in [(4, 1), (3, 2), (2, 1), (1, 3)] {
        let mut r = Ranked {
            id: Auto::Set(id),
            rank,
        };
        r.insert(pool).await.expect("seed ranked");
    }
    let (status, body) = get(pool, "/api/ranked").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<i64> = json(&body)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![1, 3, 2, 4], "{body}");
    let (_, body) = get(pool, "/api/ranked?ordering=rank").await;
    let ids: Vec<i64> = json(&body)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![2, 4, 3, 1],
        "?ordering= with the tiebreak: {body}"
    );
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        viewset_list_hides_scoped_rows,
        viewset_pk_actions_404_on_hidden_rows,
        list_view_hides_scoped_rows,
        detail_update_delete_views_404_on_hidden_rows,
        bulk_delete_skips_hidden_rows,
        viewset_writes_on_visible_rows_work,
        viewset_update_out_of_scope_is_204,
        viewset_create_out_of_scope_echoes_its_key,
        custom_bulk_action_gets_only_visible_pks,
        template_writes_on_visible_rows_work,
        fk_display_skips_scoped_out_targets,
        viewset_fk_must_point_at_a_visible_row,
        viewset_update_keeps_an_unchanged_hidden_fk,
        search_narrows_an_or_scope,
        viewset_soft_deletes_and_hides_deleted_rows,
        viewset_body_cannot_set_deleted_at,
        template_views_soft_delete_and_hide_deleted_rows,
        viewset_lists_in_default_order,
        viewset_destroy_cascades_into_trashed_children,
    ],
}
