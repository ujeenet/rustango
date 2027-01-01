//! `save()` writes what `self` holds: a soft delete sticks, and a missing
//! row is an error rather than a silent `Ok(0)`.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use chrono::{DateTime, Utc};
use rustango::core::QueryError;
use rustango::orm::audit;
use rustango::prelude::*;
use rustango::sql::{raw_execute_pool, Auto, DialectKind, ExecError, Pool};
use rustango::testkit::matrix;
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "oss_entry", app = "orm_save_state")]
pub struct Entry {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oss_slug", app = "orm_save_state")]
pub struct Slug {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,
    #[rustango(max_length = 64)]
    pub title: String,
}

/// Fields filled by the database and in Rust, and a rule a write can break.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "oss_reading",
    app = "orm_save_state",
    check(name = "oss_reading_positive", expr = "score > 0")
)]
pub struct Reading {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub score: i64,
    #[rustango(auto_now_add)]
    pub made_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now)]
    pub seen_at: Auto<DateTime<Utc>>,
}

/// [`Reading`] with an audit log.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "oss_logged",
    app = "orm_save_state",
    check(name = "oss_logged_positive", expr = "score > 0"),
    audit(track = "score")
)]
pub struct Logged {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub score: i64,
    #[rustango(auto_now_add)]
    pub made_at: Auto<DateTime<Utc>>,
}

/// Its key is a Rust keyword, its title sits in another column.
#[derive(Model, Debug, Clone)]
#[rustango(table = "oss_kind", app = "orm_save_state")]
pub struct Kind {
    #[rustango(primary_key, max_length = 32)]
    pub r#type: String,
    #[rustango(column = "kind_title", max_length = 32)]
    pub title: String,
    pub uses: i64,
}

async fn setup(pool: &Pool) {
    matrix::fresh_table::<Entry>(pool).await;
    matrix::fresh_table::<Slug>(pool).await;
    matrix::fresh_table::<Reading>(pool).await;
    matrix::fresh_table::<Logged>(pool).await;
    for table in ["oss_reading", "oss_logged"] {
        refuse_a_zero_score(pool, table).await;
    }
    matrix::fresh_table::<Kind>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
}

/// `fresh_table` leaves out a model's CHECK, and SQLite adds none later: a trigger there.
async fn refuse_a_zero_score(pool: &Pool, table: &str) {
    let sql = match pool.dialect().kind() {
        DialectKind::Sqlite => format!(
            "CREATE TRIGGER {table}_positive BEFORE INSERT ON {table} WHEN NEW.score <= 0 \
             BEGIN SELECT RAISE(ABORT, 'score > 0'); END"
        ),
        _ => format!("ALTER TABLE {table} ADD CONSTRAINT {table}_positive CHECK (score > 0)"),
    };
    raw_execute_pool(&sql, Vec::new(), pool)
        .await
        .expect("the score rule");
}

async fn new_entry(pool: &Pool, title: &str) -> Entry {
    let mut e = Entry {
        id: Auto::Unset,
        title: title.into(),
        deleted_at: None,
    };
    e.insert(pool).await.expect("insert entry");
    e
}

async fn stored(pool: &Pool, e: &Entry) -> Entry {
    let id = e.id.get().copied().expect("id");
    let rows: Vec<Entry> = Entry::objects()
        .with_trashed()
        .filter("id", id)
        .fetch(pool)
        .await
        .unwrap();
    rows.into_iter().next().expect("row")
}

fn not_found(r: Result<u64, ExecError>) {
    assert!(
        matches!(
            r,
            Err(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
        ),
        "{r:?}"
    );
}

/// `soft_delete` / `restore` update `self`, so a later `save` keeps them.
async fn soft_delete_survives_a_later_save(pool: &Pool) {
    let mut e = new_entry(pool, "a").await;
    let _other = new_entry(pool, "b").await;
    assert_eq!(e.soft_delete(pool).await.unwrap(), 1);
    assert!(e.trashed(), "self still reads live");
    e.title = "a2".into();
    e.save(pool).await.unwrap();
    let row = stored(pool, &e).await;
    assert_eq!(row.title, "a2");
    assert!(row.deleted_at.is_some(), "save undid the soft delete");

    assert_eq!(e.restore(pool).await.unwrap(), 1);
    assert!(!e.trashed(), "self still reads trashed");
    e.title = "a3".into();
    e.save(pool).await.unwrap();
    assert!(
        stored(pool, &e).await.deleted_at.is_none(),
        "save undid the restore"
    );
}

/// A set PK with no row is an error, not a silent `Ok(0)`.
async fn save_of_a_missing_row_is_not_found(pool: &Pool) {
    Slug {
        code: "kept".into(),
        title: "Kept".into(),
    }
    .insert(pool)
    .await
    .unwrap();
    let mut ghost = Slug {
        code: "ghost".into(),
        title: "Ghost".into(),
    };
    not_found(ghost.save(pool).await);
    let mut tx = rustango::sql::transaction_pool(pool).await.unwrap();
    not_found(ghost.save_tx(&mut tx).await);
    tx.rollback().await.unwrap();
    assert_eq!(Slug::objects().count(pool).await.unwrap(), 1);

    let mut gone = new_entry(pool, "gone").await;
    gone.delete(pool).await.unwrap();
    not_found(gone.save(pool).await);
    not_found(gone.save_on(pool).await);
    assert_eq!(Entry::objects().count(pool).await.unwrap(), 0);
}

fn reading(score: i64) -> Reading {
    Reading {
        id: Auto::Unset,
        score,
        made_at: Auto::Unset,
        seen_at: Auto::Unset,
    }
}

fn is_new(r: &Reading) -> bool {
    r.id.get().is_none() && r.made_at.get().is_none() && r.seen_at.get().is_none()
}

/// The stamps of a refused insert stayed, so a later try kept a wrong time.
async fn a_failed_insert_leaves_no_stamp(pool: &Pool) {
    let mut r = reading(0);
    r.insert(pool).await.expect_err("the check refuses 0");
    assert!(is_new(&r), "insert: {r:?}");
    r.save(pool).await.expect_err("the check refuses 0");
    assert!(is_new(&r), "save: {r:?}");
    r.upsert(pool).await.expect_err("the check refuses 0");
    assert!(is_new(&r), "upsert: {r:?}");

    let mut logged = Logged {
        id: Auto::Unset,
        score: 0,
        made_at: Auto::Unset,
    };
    logged.insert(pool).await.expect_err("the check refuses 0");
    assert!(logged.made_at.get().is_none(), "audited: {logged:?}");

    let mut rows = [reading(1), reading(0)];
    let written = Reading::bulk_insert(&mut rows, pool).await;
    written.expect_err("the check refuses 0");
    assert!(rows.iter().all(is_new), "bulk_insert: {rows:?}");

    r.score = 5;
    r.insert(pool).await.expect("insert");
    assert!(r.made_at.get().is_some() && r.id.get().is_some());
}

/// `bulk_insert` hands its stamps back, as `insert` does.
async fn bulk_insert_hands_the_stamps_back(pool: &Pool) {
    let mut rows = [reading(1), reading(2)];
    Reading::bulk_insert(&mut rows, pool).await.expect("insert");
    let stored = Reading::objects().order_by(&[("score", false)]);
    let stored = stored.fetch(pool).await.expect("fetch");
    for (row, stored) in rows.iter().zip(&stored) {
        let made = row.made_at.get().expect("made_at");
        assert_eq!(Some(made), stored.made_at.get());
        assert_eq!(
            row.seen_at.get().expect("seen_at"),
            stored.seen_at.get().unwrap()
        );
    }
}

/// A row that names its own key was saved, not inserted, so it was "not found".
async fn find_or_insert_inserts_a_row_with_its_own_key(pool: &Pool) {
    let new = || Slug {
        code: "own".into(),
        title: "Own".into(),
    };
    for found in [false, true] {
        let row = Slug::find_or_insert("own", pool, new).await;
        let (row, was_found) = row.expect("find_or_insert");
        assert_eq!((row.title.as_str(), was_found), ("Own", found));
    }
    assert_eq!(Slug::objects().count(pool).await.unwrap(), 1);
}

async fn kinds(pool: &Pool) -> Vec<Kind> {
    let rows = Kind::objects().order_by(&[("type", false)]);
    rows.fetch(pool).await.expect("fetch")
}

async fn seed_kinds(pool: &Pool) -> Vec<Kind> {
    for (key, uses) in [("a", 1), ("b", 5), ("c", 9)] {
        let kind = Kind {
            r#type: key.into(),
            title: key.into(),
            uses,
        };
        kind.insert(pool).await.expect("insert");
    }
    kinds(pool).await
}

/// `r#type` was looked up under that spelling and found no field.
async fn a_key_named_as_a_keyword_is_found(pool: &Pool) {
    let rows = seed_kinds(pool).await;
    let fresh = rows[0].fresh(pool).await.expect("fresh").expect("row");
    assert_eq!(fresh.r#type, "a");
    let n = rows[0].increment("uses", 2, pool).await;
    assert_eq!(n.expect("increment"), 1);
    assert_eq!(kinds(pool).await[0].uses, 3);
}

/// Every write takes the field's name or its column, twice or once.
async fn writes_take_a_field_by_either_name(pool: &Pool) {
    let mut rows = seed_kinds(pool).await;
    for name in ["title", "kind_title"] {
        for row in &mut rows {
            row.title = name.into();
        }
        let n = Kind::bulk_update(&rows, &[name, "title"], pool).await;
        assert_eq!(n.expect(name), 3);
        assert!(kinds(pool).await.iter().all(|k| k.title == name));
        rows[0].title = format!("{name}!");
        let n = rows[0].save_partial(&[name], pool).await;
        assert_eq!(n.expect(name), 1);
        assert_eq!(kinds(pool).await[0].title, format!("{name}!"));
    }
    let key = Kind::bulk_update(&rows, &["type"], pool).await;
    assert!(
        matches!(
            key,
            Err(ExecError::Query(QueryError::BulkUpdatePrimaryKey { .. }))
        ),
        "{key:?}"
    );
}

/// `delete_where` reads a lookup, as `update_where` does.
async fn delete_where_takes_a_lookup(pool: &Pool) {
    seed_kinds(pool).await;
    let n = Kind::delete_where("uses__gte", 5_i64, pool).await;
    assert_eq!(n.expect("delete"), 2);
    assert_eq!(kinds(pool).await.len(), 1);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_failed_insert_leaves_no_stamp,
        bulk_insert_hands_the_stamps_back,
        find_or_insert_inserts_a_row_with_its_own_key,
        a_key_named_as_a_keyword_is_found,
        writes_take_a_field_by_either_name,
        delete_where_takes_a_lookup,
        soft_delete_survives_a_later_save,
        save_of_a_missing_row_is_not_found,
    ],
}
