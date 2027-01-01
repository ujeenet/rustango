//! The trash of a soft-delete table: read it, take a row out, empty it.

use super::aggregates::count_all;
use super::query_tests::{auto_pk, exec, id, live_type, obj, BACKENDS};
use super::*;
use rustango::core::{FieldType, SqlValue};
use rustango::sql::{transaction_pool, Pool};
use rustango::testkit::matrix::{drop_table, live_lock};
use serde_json::json;

/// Shops in towns, both with a `gone_at`.
async fn make(pool: &Pool) -> (DynModel, DynModel) {
    let d = pool.dialect();
    let q = |s: &str| d.quote_ident(s);
    clear(pool).await;
    let link = format!(
        ", {} BIGINT NULL, FOREIGN KEY ({0}) REFERENCES {} ({})",
        q("town_id"),
        q("dyn_tr_town"),
        q("id")
    );
    for (table, more) in [("dyn_tr_town", ""), ("dyn_tr_shop", &link)] {
        let ddl = format!(
            "CREATE TABLE {} ({}, {} VARCHAR(20) NOT NULL, {} {} NULL{more})",
            q(table),
            auto_pk(d),
            q("name"),
            q("gone_at"),
            live_type(d, FieldType::DateTime),
        );
        exec(pool, &ddl, Vec::new()).await;
    }
    let read = |table| async move {
        let opts = ReflectOptions::default().soft_delete("gone_at");
        DynModel::reflect_with(&id(table), opts, pool)
            .await
            .unwrap()
    };
    (read("dyn_tr_town").await, read("dyn_tr_shop").await)
}

async fn clear(pool: &Pool) {
    for table in ["dyn_tr_shop", "dyn_tr_town"] {
        drop_table(pool, table).await;
    }
}

async fn add(m: &DynModel, values: serde_json::Value, pool: &Pool) -> i64 {
    let row = m.insert(&obj(values), pool).await.unwrap();
    row.get("id").unwrap().as_i64().unwrap()
}

fn names(rows: &[DynRow]) -> Vec<&str> {
    let all = rows.iter().map(|r| r.get("name").unwrap());
    all.map(|name| name.as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_row_goes_to_the_trash_and_comes_back() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_row_goes_to_the_trash_and_comes_back");
            continue;
        };
        let pool = &pool;
        let (towns, _) = make(pool).await;
        let rome = add(&towns, json!({"name": "Rome"}), pool).await;
        let oslo = add(&towns, json!({"name": "Oslo"}), pool).await;
        add(&towns, json!({"name": "Bern"}), pool).await;
        let all = || towns.objects().order_by_asc("id");
        assert!(towns.delete(oslo, pool).await.unwrap(), "{b:?}");

        let read = all().fetch(pool).await.unwrap();
        assert_eq!(names(&read), ["Rome", "Bern"], "{b:?}");
        let read = all().with_trashed().fetch(pool).await.unwrap();
        assert_eq!(names(&read), ["Rome", "Oslo", "Bern"], "{b:?}");
        let read = all().only_trashed().fetch(pool).await.unwrap();
        assert_eq!(names(&read), ["Oslo"], "{b:?}");
        assert!(!read[0].get("gone_at").unwrap().is_null(), "{b:?}");
        // The last call wins; counts and totals follow it too.
        let n = all().only_trashed().with_trashed().count(pool).await;
        assert_eq!(n.unwrap(), 3, "{b:?}");
        let total = towns.objects().only_trashed().aggregate();
        let total = total.annotate("n", count_all());
        let total = total.fetch(pool).await.unwrap();
        assert_eq!(total[0]["n"], SqlValue::I64(1), "{b:?}");

        assert!(!towns.restore(rome, pool).await.unwrap(), "{b:?}: live");
        assert!(!towns.restore(-1_i64, pool).await.unwrap(), "{b:?}: none");
        assert!(towns.restore(oslo, pool).await.unwrap(), "{b:?}");
        assert!(!towns.restore(oslo, pool).await.unwrap(), "{b:?}: again");
        let back = towns.get(oslo, pool).await.unwrap().unwrap();
        assert!(back.get("gone_at").unwrap().is_null(), "{b:?}");
        assert!(!all().only_trashed().exists(pool).await.unwrap(), "{b:?}");

        // For good: from the trash, and a live one.
        assert!(towns.delete(oslo, pool).await.unwrap(), "{b:?}");
        assert!(towns.force_delete(oslo, pool).await.unwrap(), "{b:?}");
        assert!(!towns.force_delete(oslo, pool).await.unwrap(), "{b:?}");
        assert!(towns.force_delete(rome, pool).await.unwrap(), "{b:?}");
        let read = all().with_trashed().fetch(pool).await.unwrap();
        assert_eq!(names(&read), ["Bern"], "{b:?}");

        // Empty the trash, and only that.
        let lima = add(&towns, json!({"name": "Lima"}), pool).await;
        towns.delete(lima, pool).await.unwrap();
        let n = towns.objects().only_trashed().delete(pool).await.unwrap();
        assert_eq!(n, 1, "{b:?}");
        let read = all().with_trashed().fetch(pool).await.unwrap();
        assert_eq!(names(&read), ["Bern"], "{b:?}");
        clear(pool).await;
    }
}

/// The `_on` forms belong to the caller's transaction: a rollback takes them back.
#[tokio::test]
async fn the_trash_is_part_of_a_transaction() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("the_trash_is_part_of_a_transaction");
            continue;
        };
        let pool = &pool;
        let (towns, _) = make(pool).await;
        let oslo = add(&towns, json!({"name": "Oslo"}), pool).await;
        let rome = add(&towns, json!({"name": "Rome"}), pool).await;
        towns.delete(oslo, pool).await.unwrap();

        for keep in [false, true] {
            let mut tx = transaction_pool(pool).await.unwrap();
            assert!(towns.restore_on(oslo, &mut tx).await.unwrap(), "{b:?}");
            assert!(towns.force_delete_on(rome, &mut tx).await.unwrap());
            let inside = towns.objects().with_trashed().fetch_on(&mut tx).await;
            assert_eq!(names(&inside.unwrap()), ["Oslo"], "{b:?}");
            if keep {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
            }
            let live = towns.objects().fetch(pool).await.unwrap();
            let want = if keep { "Oslo" } else { "Rome" };
            assert_eq!(names(&live), [want], "{b:?}: kept: {keep}");
        }
        clear(pool).await;
    }
}

#[tokio::test]
async fn a_call_on_the_trash_that_cannot_work_says_why() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_call_on_the_trash_that_cannot_work_says_why");
            continue;
        };
        let pool = &pool;
        let (towns, shops) = make(pool).await;
        let rome = add(&towns, json!({"name": "Rome"}), pool).await;
        let shop = json!({"name": "Bar", "town_id": rome});
        let shop = add(&shops, shop, pool).await;

        // Its trash keeps the link, a real delete breaks it.
        assert!(towns.delete(rome, pool).await.unwrap(), "{b:?}");
        let e = towns.force_delete(rome, pool).await.unwrap_err();
        let linked = matches!(e, DynModelError::StillReferenced { .. });
        assert!(linked, "{b:?}: {e:?}");
        assert!(shops.force_delete(shop, pool).await.unwrap(), "{b:?}");
        assert!(towns.force_delete(rome, pool).await.unwrap(), "{b:?}");

        let other = b.pool().await.unwrap();
        for e in [
            towns.restore(1_i64, &other).await.unwrap_err(),
            towns.force_delete(1_i64, &other).await.unwrap_err(),
        ] {
            let elsewhere = matches!(e, DynModelError::WrongTarget { .. });
            assert!(elsewhere, "{b:?}: {e:?}");
        }

        // Without the option the table has no trash: reads go on, and nothing
        // is deleted by a call that expected one.
        let plain = DynModel::reflect(&id("dyn_tr_town"), pool).await.unwrap();
        let key = add(&plain, json!({"name": "Bern"}), pool).await;
        for e in [
            plain.restore(key, pool).await.unwrap_err(),
            plain.force_delete(key, pool).await.unwrap_err(),
        ] {
            let none = matches!(e, DynModelError::NoSoftDelete { .. });
            assert!(none, "{b:?}: {e:?}");
        }
        for rows in [
            plain.objects().with_trashed(),
            plain.objects().only_trashed(),
        ] {
            assert_eq!(rows.count(pool).await.unwrap(), 1, "{b:?}");
        }
        clear(pool).await;
    }
}

/// The choice is about the table itself: a deleted row of a joined one stays
/// out, and its column of the same name is not mixed up.
#[tokio::test]
async fn the_trash_of_a_joined_table_stays_hidden() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("the_trash_of_a_joined_table_stays_hidden");
            continue;
        };
        let pool = &pool;
        let (towns, shops) = make(pool).await;
        let rome = add(&towns, json!({"name": "Rome"}), pool).await;
        let oslo = add(&towns, json!({"name": "Oslo"}), pool).await;
        for (name, town) in [("Bar", rome), ("Zoo", rome), ("Inn", oslo)] {
            add(&shops, json!({"name": name, "town_id": town}), pool).await;
        }
        let zoo = shops.objects().filter("name", "Zoo").first(pool).await;
        let zoo = zoo.unwrap().unwrap().get("id").unwrap().as_i64().unwrap();
        shops.delete(zoo, pool).await.unwrap();
        towns.delete(oslo, pool).await.unwrap();

        let joined = || {
            let rows = shops.objects().join("town_id", &towns);
            rows.columns(&["name", "town.name"]).order_by_asc("id")
        };
        let rows = joined().only_trashed().fetch(pool).await.unwrap();
        assert_eq!(names(&rows), ["Zoo"], "{b:?}");
        assert_eq!(rows[0].get("town.name").unwrap(), "Rome", "{b:?}");
        let rows = joined().with_trashed().fetch(pool).await.unwrap();
        assert_eq!(names(&rows), ["Bar", "Zoo"], "{b:?}: Oslo is deleted");
        clear(pool).await;
    }
}
