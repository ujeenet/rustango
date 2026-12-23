//! UPDATE runs the same field checks as INSERT; ModelForm checks them too (#1893).

#![cfg(all(
    feature = "forms",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::collections::HashMap;

use rustango::core::{
    Assignment, Filter, Model as _, Op, QueryError, SqlValue, UpdateQuery, WhereExpr,
};
use rustango::forms::{ModelForm, ModelFormError};
use rustango::sql::{Auto, ExecError, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "val1893_post", app = "val1893")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub title: String,
    #[rustango(max_length = 16, choices = "draft:Draft, live:Live")]
    pub status: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "val1893_note", app = "val1893", audit(track = "status"))]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 16, choices = "draft:Draft, live:Live")]
    pub status: String,
}

/// Same table as [`Contact`] minus the validator: stands in for a row
/// written before `validate_email` stopped trimming (#1897).
#[derive(Model, Debug, Clone)]
#[rustango(table = "val1897_contact", app = "val1893")]
pub struct LegacyContact {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub email: String,
    #[rustango(max_length = 50)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "val1897_contact", app = "val1893")]
pub struct Contact {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100, validators = "email")]
    pub email: String,
    #[rustango(max_length = 50)]
    pub name: String,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Post>(pool).await;
    rustango::testkit::matrix::fresh_table::<LegacyContact>(pool).await;
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
}

async fn seed(pool: &Pool) -> Post {
    let mut p = Post {
        id: Auto::Unset,
        title: "ok".into(),
        status: "draft".into(),
    };
    p.save(pool).await.expect("seed");
    p
}

async fn stored_status(pool: &Pool) -> String {
    Post::objects().fetch(pool).await.expect("fetch")[0]
        .status
        .clone()
}

fn is_choice_error(e: &ExecError) -> bool {
    matches!(e, ExecError::Query(QueryError::InvalidChoice { .. }))
}

fn set_status(pk: i64, status: &str) -> UpdateQuery {
    UpdateQuery::new(
        Post::SCHEMA,
        vec![Assignment::new("status", SqlValue::String(status.into()))],
        WhereExpr::Predicate(Filter::new("id", Op::Eq, pk)),
    )
}

/// Every backend stores a bad choice as-is, so only the check refuses it.
async fn update_pool_and_tx_check_choices(pool: &Pool) {
    let p = seed(pool).await;
    let pk = *p.id.get().expect("pk");
    let err = rustango::sql::update_pool(&set_status(pk, "bogus"), pool)
        .await
        .expect_err("update_pool");
    assert!(is_choice_error(&err), "{err:?}");

    let mut tx = rustango::sql::transaction_pool(pool).await.expect("tx");
    let err = rustango::sql::update_tx(&set_status(pk, "bogus"), &mut tx)
        .await
        .expect_err("update_tx");
    assert!(is_choice_error(&err), "{err:?}");
    drop(tx);
    assert_eq!(stored_status(pool).await, "draft");
}

async fn save_pool_update_checks_fields(pool: &Pool) {
    let mut p = seed(pool).await;
    p.status = "bogus".into();
    let err = p.save(pool).await.expect_err("save_pool");
    assert!(is_choice_error(&err), "{err:?}");
    assert_eq!(stored_status(pool).await, "draft");

    let mut n = Note {
        id: Auto::Unset,
        status: "draft".into(),
    };
    n.save(pool).await.expect("seed note");
    n.status = "bogus".into();
    let err = n.save(pool).await.expect_err("audited save_pool");
    assert!(is_choice_error(&err), "{err:?}");
}

async fn model_form_reports_field_errors(pool: &Pool) {
    let p = seed(pool).await;
    let pk = *p.id.get().expect("pk");
    let data = HashMap::from([
        ("title".to_owned(), "t".repeat(60)),
        ("status".to_owned(), "bogus".to_owned()),
    ]);
    let form = ModelForm::for_update(Post::SCHEMA, data, SqlValue::I64(pk));
    let errors = form.validate();
    assert!(errors.fields().get("title").is_some(), "{errors:?}");
    assert!(errors.fields().get("status").is_some(), "{errors:?}");
    let err = form.save(pool).await.expect_err("save");
    assert!(matches!(err, ModelFormError::Validation(_)), "{err:?}");
    assert_eq!(stored_status(pool).await, "draft");
}

/// An edit of a row deleted since says so, as `save` on a model does; an
/// edit that changes nothing is still a save.
async fn model_form_edit_of_a_gone_row_fails(pool: &Pool) {
    fn gone(e: &ModelFormError) -> bool {
        matches!(e, ModelFormError::Database(e) if e.is_not_found())
    }
    let p = seed(pool).await;
    let pk = SqlValue::I64(*p.id.get().expect("pk"));
    let data = |status: &str| {
        HashMap::from([
            ("title".to_owned(), "ok".to_owned()),
            ("status".to_owned(), status.to_owned()),
        ])
    };
    let form = |status| ModelForm::for_update(Post::SCHEMA, data(status), pk.clone());
    assert_eq!(form("draft").save(pool).await.expect("same values"), pk);
    p.delete(pool).await.expect("delete");
    let err = form("live").save(pool).await.expect_err("the row is gone");
    assert!(gone(&err), "{err:?}");

    let mut n = Note {
        id: Auto::Unset,
        status: "draft".into(),
    };
    n.save(pool).await.expect("seed note");
    let pk = SqlValue::I64(*n.id.get().expect("pk"));
    let form = |status| ModelForm::for_update(Note::SCHEMA, data(status), pk.clone());
    assert_eq!(form("draft").save(pool).await.expect("same values"), pk);
    n.delete(pool).await.expect("delete");
    let err = form("live").save(pool).await.expect_err("audited, gone");
    assert!(gone(&err), "{err:?}");
}

/// `save` writes every column, so a stored untrimmed email blocks an
/// unrelated edit; a narrow `update().set(..)` and the trim cleanup do not.
async fn legacy_email_blocks_save_until_trimmed(pool: &Pool) {
    let mut legacy = LegacyContact {
        id: Auto::Unset,
        email: " a@b.com".into(),
        name: "old".into(),
    };
    legacy.save(pool).await.expect("seed legacy row");

    let mut c = Contact::objects().fetch(pool).await.expect("fetch")[0].clone();
    c.name = "new".into();
    let err = c.save(pool).await.expect_err("untrimmed email blocks save");
    assert!(
        matches!(err, ExecError::Query(QueryError::ValidatorFailed { .. })),
        "{err:?}"
    );

    let n = Contact::objects()
        .update()
        .set("name", "renamed")
        .execute(pool)
        .await
        .expect("SET of another column is not blocked");
    assert_eq!(n, 1);

    let mut c = Contact::objects().fetch(pool).await.expect("fetch")[0].clone();
    c.email = c.email.trim().to_owned();
    c.save(pool).await.expect("trimmed row saves");
    let stored = Contact::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored[0].email, "a@b.com");
    assert_eq!(stored[0].name, "renamed");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        legacy_email_blocks_save_until_trimmed,
        update_pool_and_tx_check_choices,
        save_pool_update_checks_fields,
        model_form_reports_field_errors,
        model_form_edit_of_a_gone_row_fails,
    ],
}
