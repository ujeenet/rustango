//! Template views keep credential columns out of the Tera context unless
//! a view lists them; UpdateView and the bulk-delete confirm page carry
//! only their field lists plus the primary key.

#![cfg(all(feature = "sqlite", feature = "template_views"))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request};
use rustango::core::Model as _;
use rustango::sql::{Auto, Pool};
use rustango::templates::views::{DetailView, ListView, UpdateView};
use rustango::testkit::matrix::{fresh_table, Backend};
use rustango::Model;
use tera::Tera;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvsecret_account", app = "tvsecret")]
pub struct Account {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 64)]
    pub password_hash: String,
    #[rustango(max_length = 32)]
    pub note: String,
    /// Secret by attribute, not by name.
    #[rustango(secret, max_length = 64)]
    pub recovery: String,
    /// Secret by the `*_token` name rule.
    #[rustango(max_length = 64)]
    pub reset_token: String,
    /// A `*_token` name opted out with `secret = false`.
    #[rustango(secret = false, max_length = 64)]
    pub share_token: String,
}

const CSRF: &str = "tvsecret-csrf-token-tvsecret-csrf-token-xxxx";

fn app(pool: &Pool) -> axum::Router {
    let mut t = rustango::templates::extensions::html_tera();
    t.add_raw_templates(vec![
        ("one.html", "{{ object | json_encode() | safe }}"),
        ("list.html", "list"),
        ("bulk.html", "{{ objects | json_encode() | safe }}"),
    ])
    .unwrap();
    let t = Arc::new(t);
    UpdateView::for_model(Account::SCHEMA, &["name"])
        .allow_anonymous()
        .template("one.html")
        .router("/acc", t.clone(), pool.clone())
        .merge(
            UpdateView::for_model(Account::SCHEMA, &["name"])
                .allow_anonymous()
                .context_fields(&["note"])
                .template("one.html")
                .router("/ctx", t.clone(), pool.clone()),
        )
        .merge(
            DetailView::for_model(Account::SCHEMA)
                .allow_anonymous()
                .template("one.html")
                .router("/acc", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Account::SCHEMA)
                .allow_anonymous()
                .template("list.html")
                .fields(&["name"])
                .bulk_actions(true)
                .with_delete_confirmation(true)
                .with_delete_confirmation_template("bulk.html")
                .router("/acc", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Account::SCHEMA)
                .allow_anonymous()
                .template("list.html")
                .bulk_actions(true)
                .with_delete_confirmation(true)
                .with_delete_confirmation_template("bulk.html")
                .router("/all", t, pool.clone()),
        )
}

async fn send(pool: &Pool, method: Method, uri: &str, body: &str) -> String {
    let resp = app(pool)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
                .body(Body::from(format!("_csrf={CSRF}&{body}")))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(status.is_success(), "{uri}: {status}: {body}");
    body
}

#[tokio::test]
async fn credential_columns_stay_out_of_the_context() {
    let pool = Backend::Sqlite.pool().await.expect("sqlite");
    fresh_table::<Account>(&pool).await;
    let mut row = Account {
        id: Auto::default(),
        name: "ada".into(),
        password_hash: "argon2-SECRET".into(),
        note: "UNLISTED".into(),
        recovery: "RECOVERY-SECRET".into(),
        reset_token: "TOKEN-SECRET".into(),
        share_token: "SHARE-PUBLIC".into(),
    };
    row.insert(&pool).await.expect("seed");
    let pk = *row.id.get().unwrap();

    let edit = send(&pool, Method::GET, &format!("/acc/{pk}/edit"), "").await;
    let confirm = send(
        &pool,
        Method::POST,
        "/acc",
        &format!("action=delete_selected&_selected_action={pk}"),
    )
    .await;
    let detail = send(&pool, Method::GET, &format!("/acc/{pk}"), "").await;
    for (uri, out) in [("edit", &edit), ("confirm", &confirm), ("detail", &detail)] {
        assert!(!out.contains("SECRET"), "{uri} leaks the hash: {out}");
        assert!(out.contains("ada"), "{uri}: {out}");
        assert!(
            out.contains(&format!("\"id\":{pk}")),
            "{uri} lacks the pk: {out}"
        );
    }
    // UpdateView and the confirm page carry only their field lists and the pk.
    for (uri, out) in [("edit", &edit), ("confirm", &confirm)] {
        assert!(
            !out.contains("UNLISTED"),
            "{uri} leaks an unlisted column: {out}"
        );
        assert!(!out.contains("\"note\""), "{uri}: {out}");
    }
    // Without `.fields()`, DetailView and the confirm page show every non-secret column.
    assert!(detail.contains("UNLISTED"), "{detail}");
    assert!(
        detail.contains("SHARE-PUBLIC"),
        "`secret = false` opts out: {detail}"
    );
    let all = send(
        &pool,
        Method::POST,
        "/all",
        &format!("action=delete_selected&_selected_action={pk}"),
    )
    .await;
    assert!(
        all.contains("UNLISTED") && all.contains("ada") && !all.contains("SECRET"),
        "{all}"
    );
    // `.context_fields()` opts a read-only column in.
    let out = send(&pool, Method::GET, &format!("/ctx/{pk}/edit"), "").await;
    assert!(out.contains("UNLISTED") && !out.contains("SECRET"), "{out}");
}

#[test]
fn the_secret_attribute_reaches_the_schema() {
    let field = |n| Account::SCHEMA.field(n).unwrap();
    assert!(field("recovery").secret == Some(true) && field("recovery").is_credential());
    assert!(field("reset_token").secret.is_none() && field("reset_token").is_credential());
    assert!(field("share_token").secret == Some(false) && !field("share_token").is_credential());
    assert!(!field("note").is_credential());
}

#[test]
#[should_panic(expected = "UpdateView context_fields: `tvsecret_account` has no field [\"nope\"]")]
fn context_fields_refuses_an_unknown_name() {
    let _ = UpdateView::for_model(Account::SCHEMA, &["name"])
        .allow_anonymous()
        .context_fields(&["note", "nope"]);
}

fn refusal(mount: impl FnOnce() -> axum::Router) -> String {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(mount())))
        .err()
        .and_then(|e| e.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

/// No template view mounts with a credential in any of its field lists.
#[tokio::test]
async fn a_view_naming_a_credential_refuses_to_mount() {
    let pool = Backend::Sqlite.pool().await.expect("sqlite");
    let t = Arc::new(Tera::default());
    let mounts: [(&str, Box<dyn FnOnce() -> axum::Router>); 6] = [
        ("update", {
            let (t, p) = (t.clone(), pool.clone());
            Box::new(move || {
                UpdateView::for_model(Account::SCHEMA, &["name", "password_hash"])
                    .allow_anonymous()
                    .router("/u", t, p)
            })
        }),
        ("context", {
            let (t, p) = (t.clone(), pool.clone());
            Box::new(move || {
                UpdateView::for_model(Account::SCHEMA, &["name"])
                    .context_fields(&["recovery"])
                    .allow_anonymous()
                    .router("/u", t, p)
            })
        }),
        ("create", {
            let (t, p) = (t.clone(), pool.clone());
            Box::new(move || {
                rustango::templates::views::CreateView::for_model(Account::SCHEMA, &["reset_token"])
                    .allow_anonymous()
                    .router("/c", t, p)
            })
        }),
        ("detail", {
            let (t, p) = (t.clone(), pool.clone());
            Box::new(move || {
                DetailView::for_model(Account::SCHEMA)
                    .fields(&["password_hash"])
                    .allow_anonymous()
                    .router("/d", t, p)
            })
        }),
        ("list search", {
            let (t, p) = (t.clone(), pool.clone());
            Box::new(move || {
                ListView::for_model(Account::SCHEMA)
                    .search_fields(&["password_hash"])
                    .allow_anonymous()
                    .router("/l", t, p)
            })
        }),
        ("delete", {
            let (t, p) = (t.clone(), pool.clone());
            Box::new(move || {
                rustango::templates::views::DeleteView::for_model(Account::SCHEMA)
                    .fields(&["recovery"])
                    .allow_anonymous()
                    .router("/x", t, p)
            })
        }),
    ];
    for (what, mount) in mounts {
        assert!(refusal(mount).contains("hold credentials"), "{what}");
    }
    // `secret = false` is not a credential.
    drop(
        DetailView::for_model(Account::SCHEMA)
            .fields(&["name", "share_token"])
            .allow_anonymous()
            .router("/d", t, pool),
    );
}
