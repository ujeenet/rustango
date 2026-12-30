//! `default_uuid_v7` PKs on audited inserts and bulk writes.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::prelude::*;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model};
use uuid::Uuid;

#[derive(Model, Debug, Clone)]
#[rustango(table = "v71934_item", app = "v71934")]
pub struct Item {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(max_length = 32, unique)]
    pub name: String,
    pub score: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "v71934_note", app = "v71934", audit(track = "name"))]
pub struct Note {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// Audited, with an upsert target that is not the PK.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "v71934_seat",
    app = "v71934",
    audit(track = "guest"),
    unique_together = "room, place"
)]
pub struct Seat {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    pub room: i64,
    pub place: i64,
    #[rustango(max_length = 32)]
    pub guest: String,
}

/// A Rust-filled `Auto` declared before the DB-filled PK: MySQL's
/// `LAST_INSERT_ID()` belongs to the PK, not to the first `Auto` field.
#[derive(Model, Debug, Clone)]
#[rustango(table = "v71934_ticket", app = "v71934")]
pub struct Ticket {
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// A Rust-filled PK beside another Rust-filled `Auto`: nothing to read back.
#[derive(Model, Debug, Clone)]
#[rustango(table = "v71934_stamp", app = "v71934")]
pub struct Stamp {
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
}

/// DB-filled PK beside a Rust-filled timestamp: the RETURNING `insert_or_ignore`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "v71934_badge", app = "v71934")]
pub struct Badge {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32, unique)]
    pub name: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
    #[rustango(auto_now)]
    pub updated_at: Auto<chrono::DateTime<chrono::Utc>>,
}

/// Never created, so every insert fails.
#[derive(Model, Debug, Clone)]
#[rustango(table = "v71934_missing", app = "v71934")]
pub struct Missing {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Badge>(pool).await;
    rustango::testkit::matrix::fresh_table::<Ticket>(pool).await;
    rustango::testkit::matrix::fresh_table::<Stamp>(pool).await;
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
}

fn item(name: &str, score: i64) -> Item {
    Item {
        id: Auto::Unset,
        name: name.into(),
        score,
    }
}

async fn distinct_ids(pool: &Pool) -> usize {
    let mut ids: Vec<Uuid> = Item::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|i| *i.id.get().expect("stored id"))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.len()
}

async fn audited_insert_fills_the_pk(pool: &Pool) {
    let mut n = Note {
        id: Auto::Unset,
        name: "a".into(),
    };
    n.insert(pool).await.expect("audited insert_pool");
    let id = *n.id.get().expect("id filled");
    let mut m = Note {
        id: Auto::Unset,
        name: "b".into(),
    };
    m.save(pool).await.expect("audited save_pool");
    let entries = rustango::orm::audit::fetch_for_entity(pool, "v71934_note", &id.to_string())
        .await
        .expect("audit rows");
    assert_eq!(entries.len(), 1, "one audit row for the insert");
    assert_eq!(Note::objects().fetch(pool).await.expect("fetch").len(), 2);
}

/// An audited upsert keeps the stored row's key, in the struct and in the log.
async fn audited_upsert_reads_the_stored_pk_back(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Seat>(pool).await;
    let seat = |guest: &str| Seat {
        id: Auto::Unset,
        room: 1,
        place: 2,
        guest: guest.into(),
    };
    let mut first = seat("ann");
    if pool.dialect().kind() == rustango::sql::DialectKind::Mysql {
        first.upsert(pool).await.expect_err("nothing to read back");
        return;
    }
    first.upsert(pool).await.expect("insert");
    let mut second = seat("bob");
    second.upsert(pool).await.expect("update");
    assert_eq!(second.id.get(), first.id.get());
    let stored = Seat::objects().fetch(pool).await.expect("fetch");
    assert_eq!((stored.len(), stored[0].guest.as_str()), (1, "bob"));
    assert_eq!(stored[0].id.get(), first.id.get());
    let key = first.id.get().expect("id filled").to_string();
    let log = rustango::orm::audit::fetch_for_entity(pool, "v71934_seat", &key)
        .await
        .expect("audit rows");
    let mut ops: Vec<_> = log.iter().map(|e| e.operation.as_str()).collect();
    ops.sort_unstable();
    assert_eq!(ops, ["create", "update"]);
}

/// A skipped `insert_or_ignore` leaves no unsaved id behind.
async fn skipped_insert_or_ignore_keeps_the_pk_unset(pool: &Pool) {
    let mut first = item("dup", 1);
    assert!(first.insert_or_ignore(pool).await.expect("first insert"));
    assert!(first.id.get().is_some(), "inserted row keeps its id");
    let mut second = item("dup", 2);
    assert!(!second.insert_or_ignore(pool).await.expect("skip"));
    assert!(matches!(second.id, Auto::Unset), "{:?}", second.id);
}

/// The RETURNING variant and a failed insert reset the Rust-filled fields too.
async fn unsaved_insert_or_ignore_resets_rust_filled_fields(pool: &Pool) {
    let badge = |name: &str| Badge {
        id: Auto::Unset,
        name: name.into(),
        created_at: Auto::Unset,
        updated_at: Auto::Unset,
    };
    let mut first = badge("dup");
    assert!(first.insert_or_ignore(pool).await.expect("first insert"));
    assert!(
        first.created_at.get().is_some(),
        "inserted row keeps its stamp"
    );
    let mut second = badge("dup");
    assert!(!second.insert_or_ignore(pool).await.expect("skip"));
    assert!(
        matches!(second.created_at, Auto::Unset),
        "{:?}",
        second.created_at
    );
    assert!(
        matches!(second.updated_at, Auto::Unset),
        "{:?}",
        second.updated_at
    );

    let mut ghost = Missing {
        id: Auto::Unset,
        created_at: Auto::Unset,
    };
    assert!(ghost.insert_or_ignore(pool).await.is_err());
    assert!(matches!(ghost.id, Auto::Unset), "{:?}", ghost.id);
    assert!(
        matches!(ghost.created_at, Auto::Unset),
        "{:?}",
        ghost.created_at
    );
}

async fn bulk_writes_fill_the_pk(pool: &Pool) {
    Item::bulk_insert_or_ignore(&[item("a", 1), item("b", 2)], pool)
        .await
        .expect("bulk_insert_or_ignore");
    Item::bulk_upsert(&[item("b", 3), item("c", 4)], &["name"], &["score"], pool)
        .await
        .expect("bulk_upsert");
    assert_eq!(distinct_ids(pool).await, 3);
}

/// A caller-set id that exists clashes on the PK, not the target: no backend may update that row.
async fn bulk_upsert_of_a_set_existing_id_updates_no_row(pool: &Pool) {
    let mut a = item("a", 1);
    a.insert(pool).await.expect("insert");
    let clash = Item {
        id: a.id.clone(),
        name: "b".into(),
        score: 9,
    };
    let res = Item::bulk_upsert(&[clash], &["name"], &["score"], pool).await;
    assert!(res.is_err(), "a PK clash must not be an update: {res:?}");
    let stored = Item::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored.len(), 1);
    assert_eq!((stored[0].name.as_str(), stored[0].score), ("a", 1));
}

/// The PG-only `bulk_insert_on` also writes the ids back into the rows.
async fn pg_bulk_insert_writes_ids_back(pool: &Pool) {
    #[cfg(feature = "postgres")]
    if let Some(pg) = pool.as_postgres() {
        let mut rows = vec![item("x", 1), item("y", 2)];
        Item::bulk_insert(&mut rows, &pg.clone().into())
            .await
            .expect("bulk_insert");
        let mut stored: Vec<Uuid> = Item::objects()
            .fetch(pool)
            .await
            .expect("fetch")
            .into_iter()
            .map(|i| *i.id.get().expect("id"))
            .collect();
        let mut local: Vec<Uuid> = rows.iter().map(|r| *r.id.get().expect("filled")).collect();
        stored.sort_unstable();
        local.sort_unstable();
        assert_eq!(stored, local);

        let mut notes = vec![Note {
            id: Auto::Unset,
            name: "n".into(),
        }];
        Note::bulk_insert(&mut notes, &pg.clone().into())
            .await
            .expect("audited bulk_insert");
        assert!(notes[0].id.get().is_some());
    }
    let _ = pool;
}

async fn db_pk_is_read_back_beside_a_rust_filled_auto(pool: &Pool) {
    let mut t = Ticket {
        created_at: Auto::Unset,
        id: Auto::Unset,
        name: "a".into(),
    };
    t.insert(pool).await.expect("insert_pool");
    let stored = Ticket::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored.len(), 1);
    assert_eq!(t.id.get(), stored[0].id.get(), "PK read back");
    assert!(t.created_at.get().is_some());

    let mut s = Stamp {
        created_at: Auto::Unset,
        id: Auto::Unset,
    };
    s.insert(pool).await.expect("insert_pool");
    let id = *s.id.get().expect("id filled");
    let stored = Stamp::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored[0].id.get(), Some(&id));
}

/// A set PK beside an unset `auto_now_add` stamps the clock, not NULL.
async fn pg_bulk_insert_set_pk_fills_unset_timestamps(pool: &Pool) {
    #[cfg(feature = "postgres")]
    if let Some(pg) = pool.as_postgres() {
        let ticket = |id: i64| Ticket {
            created_at: Auto::Unset,
            id: Auto::Set(id),
            name: format!("t{id}"),
        };
        // One row sets its own stamp: a mixed set/unset batch keeps it.
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("ts");
        let mut rows = vec![ticket(10), ticket(11), ticket(12)];
        rows[2].created_at = Auto::Set(at);
        Ticket::bulk_insert(&mut rows, &pg.clone().into())
            .await
            .expect("bulk_insert");
        let mut stored = Ticket::objects().fetch(pool).await.expect("fetch");
        stored.sort_by_key(|t| *t.id.get().expect("id"));
        let ids: Vec<i64> = stored.iter().map(|t| *t.id.get().unwrap()).collect();
        assert_eq!(ids, [10, 11, 12], "the given ids are stored");
        assert!(stored.iter().all(|t| t.created_at.get().is_some()));
        assert_eq!(stored[2].created_at.get(), Some(&at));
    }
    let _ = pool;
}

/// `save_pool` writes the `auto_now` stamp back into `self`; a
/// `save_partial` that leaves it out stamps neither.
async fn save_writes_the_auto_now_stamp_back(pool: &Pool) {
    let mut b = Badge {
        id: Auto::Unset,
        name: "b".into(),
        created_at: Auto::Unset,
        updated_at: Auto::Unset,
    };
    b.insert(pool).await.expect("insert");
    let old = chrono::DateTime::from_timestamp(1_600_000_000, 0).expect("ts");
    let id = *b.id.get().expect("id");
    let stored = |pool: &Pool| {
        let qs = Badge::objects().filter("id", id);
        let pool = pool.clone();
        async move {
            *qs.fetch(&pool).await.expect("fetch")[0]
                .updated_at
                .get()
                .expect("stored stamp")
        }
    };
    // The row keeps microseconds; memory keeps the clock's nanoseconds.
    let same = |a: chrono::DateTime<chrono::Utc>, b: chrono::DateTime<chrono::Utc>| {
        a.timestamp_micros() == b.timestamp_micros()
    };

    b.updated_at = Auto::Set(old);
    b.save(pool).await.expect("save_pool");
    let mem = *b.updated_at.get().expect("stamp");
    assert_ne!(mem, old, "save_pool left the stale stamp in memory");
    assert!(same(mem, stored(pool).await), "memory {mem} vs row");

    b.updated_at = Auto::Set(old);
    b.name = "c".into();
    b.save_partial(&["name"], pool).await.expect("save_partial");
    assert_eq!(
        b.updated_at.get(),
        Some(&old),
        "unnamed auto_now was stamped"
    );
    assert!(same(mem, stored(pool).await), "the row's stamp moved");

    // A refused UPDATE (unique name) and one that hits no row keep the old stamp.
    let mut other = Badge {
        id: Auto::Unset,
        name: "taken".into(),
        created_at: Auto::Unset,
        updated_at: Auto::Unset,
    };
    other.insert(pool).await.expect("insert other");
    b.name = "taken".into();
    b.save(pool).await.expect_err("duplicate name");
    assert_eq!(b.updated_at.get(), Some(&old), "a failed save stamped");
    b.save_partial(&["name", "updated_at"], pool)
        .await
        .expect_err("duplicate name");
    assert_eq!(
        b.updated_at.get(),
        Some(&old),
        "a failed save_partial stamped"
    );
    b.name = "c".into();
    b.delete(pool).await.expect("delete");
    assert!(
        matches!(
            b.save(pool).await,
            Err(rustango::sql::ExecError::Driver(
                rustango::sql::sqlx::Error::RowNotFound
            ))
        ),
        "a save of no row is RowNotFound"
    );
    assert_eq!(b.updated_at.get(), Some(&old), "a save of no row stamped");
}

/// `upsert` on a saved row stamps `auto_now` instead of sending the old value.
async fn pg_upsert_stamps_auto_now(pool: &Pool) {
    #[cfg(feature = "postgres")]
    if let Some(pg) = pool.as_postgres() {
        let mut b = Badge {
            id: Auto::Unset,
            name: "u".into(),
            created_at: Auto::Unset,
            updated_at: Auto::Unset,
        };
        b.insert(pool).await.expect("insert");
        let old = chrono::DateTime::from_timestamp(1_600_000_000, 0).expect("ts");
        b.updated_at = Auto::Set(old);
        b.upsert(&pg.clone().into()).await.expect("upsert");
        let mem = *b.updated_at.get().expect("stamp");
        assert_ne!(mem, old, "upsert sent the stale stamp");
        let id = *b.id.get().expect("id");
        let row = Badge::objects()
            .filter("id", id)
            .fetch(pool)
            .await
            .expect("fetch");
        let stored = *row[0].updated_at.get().expect("stored stamp");
        assert_eq!(
            stored.timestamp_micros(),
            mem.timestamp_micros(),
            "{stored} vs {mem}"
        );

        // A refused upsert (unique name) keeps the old stamp.
        let mut other = Badge {
            id: Auto::Unset,
            name: "v".into(),
            created_at: Auto::Unset,
            updated_at: Auto::Unset,
        };
        other.insert(pool).await.expect("insert other");
        b.updated_at = Auto::Set(old);
        b.name = "v".into();
        b.upsert(&pg.clone().into())
            .await
            .expect_err("duplicate name");
        assert_eq!(b.updated_at.get(), Some(&old), "a failed upsert stamped");
    }
    let _ = pool;
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        audited_insert_fills_the_pk,
        audited_upsert_reads_the_stored_pk_back,
        skipped_insert_or_ignore_keeps_the_pk_unset,
        unsaved_insert_or_ignore_resets_rust_filled_fields,
        bulk_writes_fill_the_pk,
        bulk_upsert_of_a_set_existing_id_updates_no_row,
        pg_bulk_insert_writes_ids_back,
        db_pk_is_read_back_beside_a_rust_filled_auto,
        pg_bulk_insert_set_pk_fills_unset_timestamps,
        save_writes_the_auto_now_stamp_back,
        pg_upsert_stamps_auto_now,
    ],
}
