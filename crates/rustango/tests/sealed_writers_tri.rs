//! Every schema-driven writer seals a `Cast<EncryptedString>` field, as an
//! ORM save does: admin create, edit and inline rows, `ModelForm`,
//! `ModelFormFor` and `collect_values`.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin",
    feature = "casts"
))]

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::core::{Model as _, SqlValue};
use rustango::orm::casts::{Cast, CastValue as _, EncryptedString};
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "sw_box", display = "name")]
#[allow(dead_code)]
pub struct SafeBox {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "sw_vault", audit(track = "name"))]
#[allow(dead_code)]
pub struct Vault {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "sw_box", on = "id")]
    pub box_id: i64,
    #[rustango(max_length = 32)]
    pub name: String,
    pub ssn: Cast<EncryptedString>,
    pub note: Option<Cast<EncryptedString>>,
}

rustango::register_admin_inline!(
    parent = "sw_box",
    child = "sw_vault",
    fk = "box_id",
    fields = &["name", "ssn", "note"],
    extra = 1,
);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    std::env::set_var(
        "RUSTANGO_SECRET_KEY",
        "sealed-writers-tri-key-sealed-writers",
    );
    drop_table(pool, "sw_vault").await;
    fresh_table::<SafeBox>(pool).await;
    fresh_table::<Vault>(pool).await;
    rustango::orm::audit::ensure_table_pool(pool)
        .await
        .expect("audit table");
}

async fn post(pool: &Pool, uri: &str, form: String) -> (StatusCode, String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn safe_box(pool: &Pool) -> i64 {
    let mut b = SafeBox {
        id: Auto::default(),
        name: "b".into(),
    };
    b.insert(pool).await.expect("box");
    *b.id.get().expect("pk")
}

/// The id of the vault row named `name`.
async fn vault_id(pool: &Pool, name: &str) -> i64 {
    let rows = Vault::objects()
        .filter("name", name.to_owned())
        .values_list(&["id"])
        .fetch(pool)
        .await
        .expect("vault id");
    match rows.first().and_then(|r| r.first()) {
        Some(SqlValue::I64(id)) => *id,
        Some(SqlValue::I32(id)) => i64::from(*id),
        other => panic!("no vault `{name}`: {other:?}"),
    }
}

/// Row `id` stores `ssn` and `note` sealed, and the ORM reads it back.
async fn assert_sealed(pool: &Pool, id: i64, ssn: &str, note: Option<&str>) {
    let raw = Vault::objects()
        .filter("id", id)
        .values_list(&["ssn", "note"])
        .fetch(pool)
        .await
        .expect("raw row")
        .remove(0);
    let SqlValue::String(stored) = &raw[0] else {
        panic!("ssn not text: {raw:?}");
    };
    assert_ne!(stored, ssn, "ssn stored in the clear");
    assert_eq!(EncryptedString::from_db(stored).expect("ssn opens"), ssn);
    match (&raw[1], note) {
        (SqlValue::Null, None) => {}
        (SqlValue::String(stored), Some(note)) => {
            assert_ne!(stored, note, "note stored in the clear");
            assert_eq!(EncryptedString::from_db(stored).expect("note opens"), note);
        }
        (got, want) => panic!("note: {got:?}, want {want:?}"),
    }
    let row = Vault::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .expect("the ORM reads the row")
        .remove(0);
    assert_eq!(row.ssn.as_str(), ssn);
}

/// The admin's create and edit forms seal what was typed; an empty secret
/// on an edit keeps the stored value. A ViewSet write on the row then still works.
async fn admin_create_and_edit_seal(pool: &Pool) {
    let b = safe_box(pool).await;
    let form = format!("box_id={b}&name=adm&ssn=plain-vault-1&note=n-1");
    let (status, body) = post(pool, "/sw_vault", form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let id = vault_id(pool, "adm").await;
    assert_sealed(pool, id, "plain-vault-1", Some("n-1")).await;

    let form = format!("box_id={b}&name=adm&ssn=plain-vault-2&note=");
    let (status, body) = post(pool, &format!("/sw_vault/{id}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_sealed(pool, id, "plain-vault-2", Some("n-1")).await;

    let form = format!("box_id={b}&name=adm2&ssn=&note=n-2");
    let (status, body) = post(pool, &format!("/sw_vault/{id}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_sealed(pool, id, "plain-vault-2", Some("n-2")).await;

    let app = rustango::api::viewset::ViewSet::for_model(Vault::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .router("/vaults", pool.clone());
    let req = Request::builder()
        .method(Method::PATCH)
        .uri(format!("/vaults/{id}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"via-api"}"#))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_sealed(pool, id, "plain-vault-2", Some("n-2")).await;
}

/// An inline add row and an inline edit seal too.
async fn admin_inline_rows_seal(pool: &Pool) {
    let b = safe_box(pool).await;
    let form = format!(
        "name=b&sw_vault-TOTAL_FORMS=1&sw_vault-INITIAL_FORMS=0\
         &sw_vault-0-name=inl&sw_vault-0-ssn=plain-inline-1&sw_vault-0-note="
    );
    let (status, body) = post(pool, &format!("/sw_box/{b}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let id = vault_id(pool, "inl").await;
    assert_sealed(pool, id, "plain-inline-1", None).await;

    let form = format!(
        "name=b&sw_vault-TOTAL_FORMS=1&sw_vault-INITIAL_FORMS=1\
         &sw_vault-0-id={id}&sw_vault-0-name=inl&sw_vault-0-ssn=plain-inline-2\
         &sw_vault-0-note=n-2"
    );
    let (status, body) = post(pool, &format!("/sw_box/{b}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_sealed(pool, id, "plain-inline-2", Some("n-2")).await;
}

fn data(b: i64, name: &str, ssn: &str) -> HashMap<String, String> {
    [
        ("box_id", b.to_string()),
        ("name", name.to_owned()),
        ("ssn", ssn.to_owned()),
        ("note", String::new()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

/// `ModelForm` create and update, `ModelFormFor` and `collect_values`.
async fn forms_seal(pool: &Pool) {
    use rustango::forms::{collect_values, ModelForm, ModelFormFor};
    let b = safe_box(pool).await;
    let form = ModelForm::new(Vault::SCHEMA, data(b, "mf", "plain-form-1"));
    let pk = form.save(pool).await.expect("form insert");
    let id = vault_id(pool, "mf").await;
    assert_sealed(pool, id, "plain-form-1", None).await;
    let form = ModelForm::for_update(Vault::SCHEMA, data(b, "mf", "plain-form-2"), pk);
    form.save(pool).await.expect("form update");
    assert_sealed(pool, id, "plain-form-2", None).await;

    let typed = ModelFormFor::<Vault>::parse(&data(b, "typed", "plain-typed")).expect("parse");
    rustango::sql::insert_pool(pool, &typed.into_insert_query())
        .await
        .expect("typed insert");
    let id = vault_id(pool, "typed").await;
    assert_sealed(pool, id, "plain-typed", None).await;

    let values =
        collect_values(Vault::SCHEMA, &data(b, "cv", "plain-cv"), &["id"]).expect("values");
    let ssn = values
        .iter()
        .find(|(c, _)| *c == "ssn")
        .expect("ssn")
        .1
        .clone();
    let SqlValue::String(stored) = ssn else {
        panic!("ssn not text");
    };
    assert_eq!(
        EncryptedString::from_db(&stored).expect("opens"),
        "plain-cv"
    );
}

tri_dialect_test! {
    setup: setup,
    scenarios: [admin_create_and_edit_seal, admin_inline_rows_seal, forms_seal],
}
