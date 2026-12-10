//! `save_if`: a save that lands only while a column still holds the value it
//! was read with, so of two writes that read the same row only the first wins.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::prelude::*;
use chrono::{DateTime, Utc};
use rustango::orm::audit::AuditLog;
use rustango::sql::{Auto, CounterPool as _, ExecError, FetcherPool as _, Pool, SaveIf};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "sif_doc", app = "save_if")]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
    pub pages: i32,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "sif_card", app = "save_if", audit(track = "title"))]
pub struct Card {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "sif_note", app = "save_if")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub body: String,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Doc>(pool).await;
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::testkit::matrix::fresh_table::<Card>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    AuditLog::delete_where("entity_table", "sif_card", pool)
        .await
        .expect("clear audit rows");
}

fn now() -> DateTime<Utc> {
    use chrono::SubsecRound as _;
    Utc::now().trunc_subsecs(6)
}

async fn doc(pool: &Pool, id: i64) -> Doc {
    Doc::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("row")
}

/// Two writers read the same version; the second is refused, and the first's
/// fields survive — including the one the second did not mean to touch.
async fn the_second_of_two_writers_is_refused(pool: &Pool) {
    let mut d = Doc {
        id: Auto::Unset,
        title: "draft".into(),
        pages: 1,
        updated_at: Some(now()),
    };
    d.insert(pool).await.unwrap();
    let id = d.id.get().copied().unwrap();
    let mut a = doc(pool, id).await;
    let mut b = doc(pool, id).await;
    let read = a.updated_at;

    a.title = "final".into();
    a.updated_at = Some(now() + chrono::Duration::seconds(1));
    assert_eq!(
        a.save_if(Doc::updated_at, read, pool).await.unwrap(),
        SaveIf::Saved
    );

    b.pages = 9;
    b.updated_at = Some(now() + chrono::Duration::seconds(2));
    assert_eq!(
        b.save_if(Doc::updated_at, read, pool).await.unwrap(),
        SaveIf::Stale
    );

    let stored = doc(pool, id).await;
    assert_eq!(stored.title, "final");
    assert_eq!(stored.pages, 1, "the refused write changed nothing");

    // Read again, the second writer goes through.
    let mut b = stored;
    let read = b.updated_at;
    b.pages = 9;
    assert_eq!(
        b.save_if(Doc::updated_at, read, pool).await.unwrap(),
        SaveIf::Saved
    );
    assert_eq!(doc(pool, id).await.pages, 9);
}

/// A NULL read matches `IS NULL`; on a connection and in a transaction too.
async fn null_and_executor_forms(pool: &Pool) {
    let mut d = Doc {
        id: Auto::Unset,
        title: "t".into(),
        pages: 1,
        updated_at: None,
    };
    d.insert(pool).await.unwrap();
    d.updated_at = Some(now());
    assert_eq!(
        d.save_if(Doc::updated_at, None, pool).await.unwrap(),
        SaveIf::Saved
    );
    let read = d.updated_at;
    d.pages = 2;
    assert_eq!(
        d.save_if_on(Doc::updated_at, None, pool).await.unwrap(),
        SaveIf::Stale
    );
    let mut tx = rustango::sql::transaction_pool(pool).await.unwrap();
    assert_eq!(
        d.save_if_on(Doc::updated_at, read, &mut tx).await.unwrap(),
        SaveIf::Saved
    );
    tx.commit().await.unwrap();
    assert_eq!(doc(pool, d.id.get().copied().unwrap()).await.pages, 2);
}

/// A row with no id yet is not a row to guard.
async fn an_unsaved_row_is_not_found(pool: &Pool) {
    let mut d = Doc {
        id: Auto::Unset,
        title: "t".into(),
        pages: 1,
        updated_at: None,
    };
    let r = d.save_if(Doc::updated_at, None, pool).await;
    assert!(
        matches!(
            r,
            Err(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
        ),
        "{r:?}"
    );
    assert_eq!(Doc::objects().count(pool).await.unwrap(), 0);
}

/// An audited model audits the save that landed, and nothing for the refused one.
async fn an_audited_refusal_writes_no_audit_row(pool: &Pool) {
    let mut c = Card {
        id: Auto::Unset,
        title: "one".into(),
        updated_at: Some(now()),
    };
    c.insert(pool).await.unwrap();
    let read = c.updated_at;
    let mut stale = c.clone();
    let before = AuditLog::objects()
        .filter("entity_table", "sif_card")
        .count(pool)
        .await
        .unwrap();

    c.title = "two".into();
    c.updated_at = Some(now() + chrono::Duration::seconds(1));
    assert_eq!(
        c.save_if(Card::updated_at, read, pool).await.unwrap(),
        SaveIf::Saved
    );
    stale.title = "three".into();
    assert_eq!(
        stale.save_if(Card::updated_at, read, pool).await.unwrap(),
        SaveIf::Stale
    );

    let after = AuditLog::objects()
        .filter("entity_table", "sif_card")
        .count(pool)
        .await
        .unwrap();
    assert_eq!(after - before, 1, "one audit row, for the save that landed");
}

/// The stamp `save` keeps in memory is the one stored, so the same object
/// can guard on its `auto_now` column again without a reload.
async fn auto_now_guards_twice_without_reload(pool: &Pool) {
    let mut n = Note {
        id: Auto::Unset,
        body: "a".into(),
        updated_at: Auto::Unset,
    };
    n.insert(pool).await.unwrap();
    for body in ["b", "c"] {
        let read = n.updated_at;
        n.body = body.into();
        assert_eq!(
            n.save_if(Note::updated_at, read, pool).await.unwrap(),
            SaveIf::Saved,
            "{body}"
        );
        let stored = Note::objects()
            .filter("id", n.id.get().copied().unwrap())
            .fetch(pool)
            .await
            .unwrap();
        assert_eq!(stored[0].updated_at, n.updated_at, "{body}");
    }
}

/// A stamp written outside the ORM (another text shape or precision) still
/// guards: the row is read, then saved against the value read.
async fn an_externally_stamped_row_still_guards(pool: &Pool) {
    let mut d = Doc {
        id: Auto::Unset,
        title: "t".into(),
        pages: 1,
        updated_at: None,
    };
    d.insert(pool).await.unwrap();
    let id = d.id.get().copied().unwrap();
    let stamp = if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        "2026-01-01 10:00:00.5+00"
    } else {
        "2026-01-01 10:00:00"
    };
    rustango::sql::raw_execute_pool(
        &format!("UPDATE sif_doc SET updated_at = '{stamp}' WHERE id = {id}"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let mut a = doc(pool, id).await;
    let read = a.updated_at;
    assert!(read.is_some());
    a.pages = 5;
    assert_eq!(
        a.save_if(Doc::updated_at, read, pool).await.unwrap(),
        SaveIf::Saved
    );
    // A stale second writer is still refused.
    a.pages = 6;
    assert_eq!(
        a.save_if(Doc::updated_at, Some(now()), pool).await.unwrap(),
        SaveIf::Stale
    );
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        the_second_of_two_writers_is_refused,
        null_and_executor_forms,
        an_unsaved_row_is_not_found,
        an_audited_refusal_writes_no_audit_row,
        auto_now_guards_twice_without_reload,
        an_externally_stamped_row_still_guards,
    ],
}
