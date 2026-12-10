//! `save_partial` refuses a row with no PK and one with no row, like `save`;
//! an upsert that lands on an existing row reads `auto_now_add` back.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::prelude::*;
use chrono::{DateTime, Utc};
use rustango::sql::{Auto, ExecError, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};
use uuid::Uuid;

#[derive(Model, Debug, Clone)]
#[rustango(table = "wed_post", app = "write_edges")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "wed_page",
    app = "write_edges",
    unique_together = "slug, lang"
)]
pub struct Page {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(max_length = 32)]
    pub slug: String,
    #[rustango(max_length = 8)]
    pub lang: String,
    #[rustango(max_length = 64)]
    pub body: String,
}

/// A Rust-filled uuid PK beside `auto_now_add`, with update columns.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wed_tag", app = "write_edges")]
pub struct Tag {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(max_length = 32)]
    pub label: String,
}

/// The same with no update column: the conflict clause is `DoNothing`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wed_mark", app = "write_edges")]
pub struct Mark {
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Tag>(pool).await;
    rustango::testkit::matrix::fresh_table::<Mark>(pool).await;
    rustango::testkit::matrix::fresh_table::<Post>(pool).await;
    rustango::testkit::matrix::fresh_table::<Page>(pool).await;
}

fn is_not_found<T: std::fmt::Debug>(r: &Result<T, ExecError>) -> bool {
    matches!(
        r,
        Err(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
    )
}

/// An unsaved row has no row to update: an error, not `Ok(0)`.
async fn save_partial_of_an_unsaved_row_is_not_found(pool: &Pool) {
    let mut p = Post {
        id: Auto::Unset,
        title: "t".into(),
    };
    let r = p.save_partial(&["title"], pool).await;
    assert!(is_not_found(&r), "{r:?}");
}

/// A deleted row is `RowNotFound`, as for `save`.
async fn save_partial_of_a_deleted_row_is_not_found(pool: &Pool) {
    let mut p = Post {
        id: Auto::Unset,
        title: "t".into(),
    };
    p.insert(pool).await.unwrap();
    assert_eq!(p.save_partial(&["title"], pool).await.unwrap(), 1);
    p.delete(pool).await.unwrap();
    p.title = "u".into();
    let r = p.save_partial(&["title"], pool).await;
    assert!(is_not_found(&r), "{r:?}");
    let r = p.save(pool).await;
    assert!(is_not_found(&r), "{r:?}");
}

fn page(body: &str) -> Page {
    Page {
        id: Auto::Unset,
        created_at: Auto::Unset,
        slug: "a".into(),
        lang: "en".into(),
        body: body.into(),
    }
}

/// The upsert keeps the stored `created_at`, and `self` shows it, not the new clock value.
async fn upsert_reads_back_the_stored_created_at(pool: &Pool) {
    let mut first = page("one");
    first.upsert(pool).await.unwrap();
    let stored: Page = Page::objects().fetch(pool).await.unwrap().remove(0);
    let t0 = *stored.created_at.get().expect("stored created_at");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let mut second = page("two");
    second.upsert(pool).await.unwrap();
    let rows: Vec<Page> = Page::objects().fetch(pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].body, "two");
    assert_eq!(rows[0].created_at.get(), Some(&t0), "the DB kept it");
    assert_eq!(
        second.created_at.get(),
        Some(&t0),
        "self shows the stored one"
    );
    assert_eq!(second.id, rows[0].id);
    assert_eq!(first.created_at.get(), Some(&t0), "an insert reads it too");
}

/// Upserting identical data onto a stored row (MySQL reports one affected
/// row, as for an insert) still shows the stored stamp, also inside a tx.
async fn upsert_of_identical_data_keeps_the_stored_created_at(pool: &Pool) {
    let mut first = page("same");
    first.upsert(pool).await.unwrap();
    let t0 = *first.created_at.get().expect("insert reads created_at");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let mut again = page("same");
    again.upsert(pool).await.unwrap();
    assert_eq!(again.created_at.get(), Some(&t0));

    let mut in_tx = page("same");
    let mut tx = rustango::sql::transaction_pool(pool).await.unwrap();
    in_tx.upsert_on(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(in_tx.created_at.get(), Some(&t0));
    assert_eq!(Page::objects().fetch(pool).await.unwrap().len(), 1);
}

/// A uuid PK upserts on insert and on a PK conflict, keeping the stored stamp
/// (MySQL once read back by `last_insert_id`, 0 for it: `RowNotFound`).
async fn uuid_pk_upsert_reads_the_stamp_on_insert_and_conflict(pool: &Pool) {
    let mut a = Tag {
        id: Auto::Unset,
        created_at: Auto::Unset,
        label: "one".into(),
    };
    a.upsert(pool).await.unwrap();
    let t0 = *a.created_at.get().expect("stamp on insert");
    let stored: Tag = Tag::objects().fetch(pool).await.unwrap().remove(0);
    assert_eq!(stored.created_at.get(), Some(&t0));
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let mut b = Tag {
        id: a.id,
        created_at: Auto::Unset,
        label: "two".into(),
    };
    b.upsert(pool).await.unwrap();
    assert_eq!(b.created_at.get(), Some(&t0), "the stored stamp");
    let rows: Vec<Tag> = Tag::objects().fetch(pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "two");
}

/// No update column means `DoNothing`: a conflict stays `Ok`, as in 0.71.
async fn do_nothing_upsert_conflict_is_ok(pool: &Pool) {
    let mut a = Mark {
        created_at: Auto::Unset,
        id: Auto::Unset,
    };
    a.upsert(pool).await.unwrap();
    let mut b = Mark {
        created_at: Auto::Unset,
        id: a.id,
    };
    b.upsert(pool).await.unwrap();
    assert_eq!(Mark::objects().fetch(pool).await.unwrap().len(), 1);
}

/// `is_not_found` and `db_code` name the failure without matching driver errors.
async fn exec_error_names_not_found_and_the_db_code(pool: &Pool) {
    let mut p = Post {
        id: Auto::Unset,
        title: "t".into(),
    };
    let r = p.save_partial(&["title"], pool).await;
    assert!(r.as_ref().is_err_and(ExecError::is_not_found), "{r:?}");
    assert_eq!(r.unwrap_err().db_code(), None);
    let page = || Page {
        id: Auto::Unset,
        created_at: Auto::Unset,
        slug: "dup".into(),
        lang: "en".into(),
        body: "b".into(),
    };
    page().insert(pool).await.unwrap();
    let err = page().insert(pool).await.unwrap_err();
    assert!(!err.is_not_found());
    let want = match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => "23505",
        rustango::sql::DialectKind::Mysql => "23000",
        rustango::sql::DialectKind::Sqlite => "2067",
        other => panic!("no code expected for {other:?}"),
    };
    assert_eq!(err.db_code().as_deref(), Some(want), "{err}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        exec_error_names_not_found_and_the_db_code,
        save_partial_of_an_unsaved_row_is_not_found,
        save_partial_of_a_deleted_row_is_not_found,
        upsert_reads_back_the_stored_created_at,
        upsert_of_identical_data_keeps_the_stored_created_at,
        uuid_pk_upsert_reads_the_stamp_on_insert_and_conflict,
        do_nothing_upsert_conflict_is_ok,
    ],
}
