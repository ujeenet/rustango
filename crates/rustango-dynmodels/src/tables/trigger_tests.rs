//! What the database does by itself at each write.

use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};

use super::tests::{col, crash, id, model, places, raw, refused, row, table, text, Place};
use super::*;
use crate::{DynOldRows, DynOnDelete, DynStep, DynType};

fn stamp(name: &str) -> DynColumn {
    col(name, DynType::DateTime).nullable()
}

async fn put(e: &TableEditor, table: &str, v: Value) -> Value {
    let made = model(e, table).await.insert(&row(v), e.pool()).await;
    let made = made.unwrap_or_else(|x| panic!("{table}: {x}"));
    Value::Object(made.into_map())
}

async fn all(e: &TableEditor, table: &str, by: &str) -> Vec<Value> {
    let rows = model(e, table).await.objects().order_by_asc(by);
    let rows = rows.fetch(e.pool()).await;
    let rows = rows.unwrap_or_else(|x| panic!("{table}: {x}")).into_iter();
    rows.map(|r| Value::Object(r.into_map())).collect()
}

/// `(what, columns…)` of each old row, in the order they came.
async fn kept(e: &TableEditor, table: &str, columns: &[&str]) -> Vec<Value> {
    let rows = all(e, table, "old_id").await;
    let one = |r: Value| {
        assert!(r["old_at"].is_string(), "{r}");
        let rest = columns.iter().map(|c| r[*c].clone());
        Value::Array(std::iter::once(r["old_what"].clone()).chain(rest).collect())
    };
    rows.into_iter().map(one).collect()
}

fn prices() -> DynModelSpec {
    table(
        "ud_prices",
        vec![text("name", 20), col("price", DynType::I64), stamp("seen")],
    )
}

/// `ud_prices` with both, as `ok` for each step.
async fn both(p: &Place) {
    let (e, at) = (&p.editor, p.label);
    let made = e.create(&prices().touched(id("seen")), "Prices").await;
    made.unwrap_or_else(|x| panic!("{at}: {x}"));
    let keeps = e.keep_old_rows(&id("ud_prices")).await;
    keeps.unwrap_or_else(|x| panic!("{at}: {x}"));
}

#[tokio::test]
async fn the_database_notes_the_time_and_keeps_old_rows() {
    let _g = live_lock().lock().await;
    for p in places("the_database_notes_the_time_and_keeps_old_rows").await {
        let (e, at) = (&p.editor, p.label);
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        both(&p).await;
        let prices = model(e, "ud_prices").await;
        for (name, price) in [("pen", 1), ("cup", 5), ("bag", 9)] {
            put(e, "ud_prices", json!({"name": name, "price": price})).await;
        }
        let first = all(e, "ud_prices", "id").await;
        assert!(
            first.iter().all(|r| r["seen"].is_string()),
            "{at}: {first:?}"
        );
        assert_eq!(
            kept(e, "ud_prices_old", &["name"]).await,
            [] as [Value; 0],
            "{at}"
        );
        // Nobody writes the time.
        let mine = row(json!({"name": "x", "price": 1, "seen": "2001-01-01T00:00:00Z"}));
        assert!(
            prices.insert(&mine, e.pool()).await.is_err(),
            "{at}: a time of my own"
        );

        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let set = [("price", DynExpr::parse("price + 1").unwrap())];
        let some = prices.objects().filter("price__gte", 5_i64);
        assert_eq!(some.update(&set, e.pool()).await.unwrap(), 2, "{at}");
        let now = all(e, "ud_prices", "id").await;
        assert_eq!(now[0]["seen"], first[0]["seen"], "{at}: not changed");
        assert_ne!(now[1]["seen"], first[1]["seen"], "{at}: changed");
        let mut old = kept(e, "ud_prices_old", &["name", "price", "seen"]).await;
        old.sort_by_key(|r| r[2].as_i64());
        let was = |r: &Value| json!(["update", r["name"], r["price"], r["seen"]]);
        assert_eq!(
            old,
            [was(&first[1]), was(&first[2])],
            "{at}: one row for each"
        );

        // Another tool of the tenant, which knows nothing of it.
        let (t, name) = (q("ud_prices"), q("name"));
        raw(
            &format!("UPDATE {t} SET {name} = 'pot' WHERE {name} = 'cup'"),
            e.pool(),
        )
        .await;
        raw(&format!("DELETE FROM {t} WHERE {name} = 'pot'"), e.pool()).await;
        let old = kept(e, "ud_prices_old", &["name", "price"]).await;
        let last = [json!(["update", "cup", 6]), json!(["delete", "pot", 6])];
        assert_eq!(old[2..], last, "{at}");

        // Nobody writes to the old rows, and the table is read by its own right.
        let there = model(e, "ud_prices_old").await;
        let new = row(json!({"name": "x"}));
        assert!(there.insert(&new, e.pool()).await.is_err(), "{at}");
        assert_eq!(
            e.get("ud_prices_old").await.unwrap().kind,
            "old_rows",
            "{at}"
        );
        if let Some(other) = &p.other {
            refused!(other.get("ud_prices_old").await, NotFound, at);
        }
        let there = id("ud_prices_old");
        let hour = chrono::TimeDelta::hours(1);
        let now = chrono::Utc::now();
        assert_eq!(
            e.forget_old_rows(&there, now - hour).await.unwrap(),
            0,
            "{at}"
        );
        assert_eq!(
            e.forget_old_rows(&there, now + hour).await.unwrap(),
            4,
            "{at}"
        );
        assert_eq!(kept(e, "ud_prices_old", &[]).await.len(), 0, "{at}");
        refused!(
            e.forget_old_rows(&id("ud_prices"), now).await,
            InvalidSpec,
            at
        );
        for t in ["ud_prices", "ud_prices_old"] {
            e.check(&id(t))
                .await
                .unwrap_or_else(|x| panic!("{at}: {t}: {x}"));
        }
    }
}

#[tokio::test]
async fn old_rows_follow_every_change_of_the_table() {
    let _g = live_lock().lock().await;
    for p in places("old_rows_follow_every_change_of_the_table").await {
        let (e, t) = (&p.editor, id("ud_prices"));
        let at = p.label;
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        let touch = async |set: &str, to: Value| {
            let m = model(e, "ud_prices").await;
            let done = m.update(1_i64, &row(json!({set: to})), e.pool()).await;
            done.unwrap_or_else(|x| panic!("{at}: {set}: {x}"));
        };
        both(&p).await;
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;

        // A new column, a new name, and a type its old values do not fit.
        e.add_column(&t, text("shop", 5).nullable())
            .await
            .map_err(ok)
            .unwrap();
        touch("shop", json!("north")).await;
        e.rename_column(&t, &id("shop"), &id("store"))
            .await
            .map_err(ok)
            .unwrap();
        touch("store", json!("south")).await;
        // The first name comes back as another column.
        e.add_column(&t, col("shop", DynType::I64).nullable())
            .await
            .map_err(ok)
            .unwrap();
        touch("shop", json!(7)).await;
        e.change_column(&t, text("store", 40).nullable(), DataLoss::Refuse)
            .await
            .map_err(ok)
            .unwrap();
        touch("store", json!("a store with a longer name")).await;
        touch("price", json!(2)).await;
        e.drop_column(&t, &id("store"), DataLoss::Allow)
            .await
            .map_err(ok)
            .unwrap();
        touch("price", json!(3)).await;
        let old = kept(e, "ud_prices_old", &["price", "shop", "shop_2"]).await;
        let want = [
            json!(["update", 1, null, null]),
            json!(["update", 1, "north", null]),
            json!(["update", 1, "south", null]),
            json!(["update", 1, "south", 7]),
            json!(["update", 1, "a store with a longer name", 7]),
            json!(["update", 2, null, 7]),
        ];
        assert_eq!(old, want, "{at}");

        // An index changes no trigger; a new table name keeps the old rows.
        let index = crate::DynIndex::new(id("ud_prices_i"), vec![id("price")]);
        e.add_index(&t, index).await.map_err(ok).unwrap();
        let shop = id("ud_costs");
        e.rename_table(&t, &shop).await.map_err(ok).unwrap();
        model(e, "ud_costs")
            .await
            .delete(1_i64, e.pool())
            .await
            .unwrap();
        let old = kept(e, "ud_prices_old", &["price"]).await;
        assert_eq!(old.last(), Some(&json!(["delete", 3])), "{at}");
        for t in ["ud_costs", "ud_prices_old"] {
            e.check(&id(t))
                .await
                .unwrap_or_else(|x| panic!("{at}: {t}: {x}"));
        }

        // The old rows stay as long as they are used, and after the table.
        let there = id("ud_prices_old");
        let why = refused!(e.drop_table(&there, DataLoss::Allow).await, StillUsed, at);
        assert!(why.contains("the old rows of ud_costs"), "{at}: {why}");
        refused!(e.rename_table(&there, &id("ud_z")).await, StillUsed, at);
        refused!(e.add_column(&there, stamp("x")).await, InvalidSpec, at);
        e.drop_table(&shop, DataLoss::Allow)
            .await
            .map_err(ok)
            .unwrap();
        assert_eq!(kept(e, "ud_prices_old", &[]).await.len(), 7, "{at}");
        e.drop_table(&there, DataLoss::Allow)
            .await
            .map_err(ok)
            .unwrap();
    }
}

#[tokio::test]
async fn keeping_ends_and_begins_again() {
    let _g = live_lock().lock().await;
    for p in places("keeping_ends_and_begins_again").await {
        let (e, t) = (&p.editor, id("ud_prices"));
        let at = p.label;
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        both(&p).await;
        let set = async |price: i64| {
            let m = model(e, "ud_prices").await;
            let new = row(json!({"price": price}));
            m.update(1_i64, &new, e.pool()).await.unwrap();
        };
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        set(2).await;
        e.stop_keeping(&t).await.map_err(ok).unwrap();
        set(3).await;
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        set(4).await;
        let old = kept(e, "ud_prices_old", &["price"]).await;
        assert_eq!(old, [json!(["update", 1]), json!(["update", 3])], "{at}");

        // The time goes, and may be written by hand then.
        e.set_touched(&t, None).await.map_err(ok).unwrap();
        let seen = "2001-01-01T00:00:00Z";
        let by_hand = json!({"name": "cup", "price": 1, "seen": seen});
        let made = put(e, "ud_prices", by_hand).await;
        assert!(
            made["seen"].as_str().unwrap().starts_with("2001"),
            "{at}: {made}"
        );
        e.set_touched(&t, Some(&id("seen")))
            .await
            .map_err(ok)
            .unwrap();
        refused!(e.set_touched(&t, Some(&id("price"))).await, InvalidSpec, at);

        // Only the two calls change where old rows go.
        let old = e.get("ud_prices").await.unwrap().table_spec().unwrap();
        let mut new = old.clone();
        new.old_rows = None;
        refused!(e.apply(&old, &new, DataLoss::Allow).await, InvalidSpec, at);
        let mut own = table("ud_own", vec![]);
        own.old_rows = Some(DynOldRows::new(id("ud_prices_old")));
        refused!(e.create(&own, "").await, InvalidSpec, at);
        // A spec from before someone else's change.
        e.add_column(&t, stamp("later")).await.map_err(ok).unwrap();
        new = old.clone();
        new.columns.push(stamp("mine"));
        refused!(e.apply(&old, &new, DataLoss::Allow).await, Stale, at);
    }
}

/// A renamed column goes on in its first place after a pause, and a new column
/// never gets the place of another one.
#[tokio::test]
async fn a_pause_mixes_no_columns() {
    let _g = live_lock().lock().await;
    for p in places("a_pause_mixes_no_columns").await {
        let (e, t) = (&p.editor, id("ud_prices"));
        let at = p.label;
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        let touch = async |new: Value| {
            let m = model(e, "ud_prices").await;
            let done = m.update(1_i64, &row(new), e.pool()).await;
            done.unwrap_or_else(|x| panic!("{at}: {x}"));
        };
        both(&p).await;
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        touch(json!({"price": 2})).await;
        e.rename_column(&t, &id("price"), &id("cost"))
            .await
            .map_err(ok)
            .unwrap();
        e.add_column(&t, col("price", DynType::I64).nullable())
            .await
            .map_err(ok)
            .unwrap();
        touch(json!({"price": 100})).await;
        e.stop_keeping(&t).await.map_err(ok).unwrap();
        // A name in use before the pause is another column after it.
        e.drop_column(&t, &id("name"), DataLoss::Allow)
            .await
            .map_err(ok)
            .unwrap();
        e.add_column(&t, text("name", 20).nullable())
            .await
            .map_err(ok)
            .unwrap();
        e.rename_column(&t, &id("cost"), &id("paid"))
            .await
            .map_err(ok)
            .unwrap();
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        touch(json!({"paid": 3, "name": "new"})).await;
        touch(json!({"paid": 4})).await;
        let old = kept(e, "ud_prices_old", &["price", "price_2", "name", "name_2"]).await;
        let want = [
            json!(["update", 1, null, "pen", null]),
            json!(["update", 2, null, "pen", null]),
            json!(["update", 2, 100, null, null]),
            json!(["update", 3, 100, null, "new"]),
        ];
        assert_eq!(old, want, "{at}");

        // Without a pause too, a column that comes back is a new one.
        e.drop_column(&t, &id("price"), DataLoss::Allow)
            .await
            .map_err(ok)
            .unwrap();
        e.add_column(&t, col("price", DynType::I64).nullable())
            .await
            .map_err(ok)
            .unwrap();
        touch(json!({"price": 7})).await;
        touch(json!({"price": 8})).await;
        let old = kept(e, "ud_prices_old", &["price", "price_2", "price_3"]).await;
        assert_eq!(old[5], json!(["update", 4, null, 7]), "{at}");
        e.check(&t).await.map_err(ok).unwrap();
        e.check(&id("ud_prices_old")).await.map_err(ok).unwrap();
        // Paused, its old rows may go.
        e.stop_keeping(&t).await.map_err(ok).unwrap();
        e.drop_table(&id("ud_prices_old"), DataLoss::Allow)
            .await
            .map_err(ok)
            .unwrap();
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        touch(json!({"price": 9})).await;
        assert_eq!(
            kept(e, "ud_prices_old", &["price"]).await,
            [json!(["update", 8])],
            "{at}"
        );
    }
}

#[tokio::test]
async fn a_new_table_does_not_go_on_with_old_rows_of_another() {
    let _g = live_lock().lock().await;
    for p in places("a_new_table_does_not_go_on_with_old_rows_of_another").await {
        let (e, t) = (&p.editor, id("ud_prices"));
        let at = p.label;
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        both(&p).await;
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        model(e, "ud_prices")
            .await
            .delete(1_i64, e.pool())
            .await
            .unwrap();
        e.drop_table(&t, DataLoss::Allow).await.map_err(ok).unwrap();
        e.create(&prices(), "").await.map_err(ok).unwrap();
        refused!(e.keep_old_rows(&t).await, Exists, at);
        assert!(
            e.get("ud_prices")
                .await
                .unwrap()
                .table_spec()
                .unwrap()
                .old_rows
                .is_none(),
            "{at}"
        );
        // Under another name they stay, and the new table has its own.
        e.rename_table(&id("ud_prices_old"), &id("ud_prices_2025"))
            .await
            .map_err(ok)
            .unwrap();
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        put(e, "ud_prices", json!({"name": "cup", "price": 5})).await;
        model(e, "ud_prices")
            .await
            .delete(1_i64, e.pool())
            .await
            .unwrap();
        for (table, name) in [("ud_prices_old", "cup"), ("ud_prices_2025", "pen")] {
            assert_eq!(
                kept(e, table, &["name"]).await,
                [json!(["delete", name])],
                "{at}"
            );
        }
    }
}

/// Two writes of one transaction have two times.
#[tokio::test]
async fn an_old_row_has_the_time_of_its_write() {
    let _g = live_lock().lock().await;
    for p in places("an_old_row_has_the_time_of_its_write").await {
        let (e, at) = (&p.editor, p.label);
        both(&p).await;
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        let m = model(e, "ud_prices").await;
        let mut tx = rustango::sql::transaction_pool(e.pool()).await.unwrap();
        for price in [2, 3] {
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            m.update_on(1_i64, &row(json!({"price": price})), &mut tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        let old = all(e, "ud_prices_old", "old_id").await;
        assert_ne!(old[0]["old_at"], old[1]["old_at"], "{at}: {old:?}");
        assert_ne!(old[0]["seen"], old[1]["seen"], "{at}: {old:?}");
    }
}

/// The table of old rows has more room than the table, and says when it is full.
#[tokio::test]
async fn a_wide_table_keeps_its_old_rows() {
    let _g = live_lock().lock().await;
    for p in places("a_wide_table_keeps_its_old_rows").await {
        let (e, t) = (&p.editor, id("ud_wide"));
        let at = p.label;
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        let cells =
            |from: i32, to: i32| (from..to).map(|n| col(&format!("c{n}"), DynType::I64).nullable());
        e.create(&table("ud_wide", cells(1, 50).collect()), "")
            .await
            .map_err(ok)
            .unwrap();
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        // 3 of its own and 50: there are 64 places.
        for (from, n) in [(50, 11), (61, 1)] {
            let old = e.get("ud_wide").await.unwrap().table_spec().unwrap();
            let mut new = old.clone();
            new.columns.truncate(50 - n);
            new.columns
                .extend(cells(from, from + i32::try_from(n).unwrap()));
            let done = e.apply(&old, &new, DataLoss::Allow).await;
            if n == 11 {
                done.map_err(ok).unwrap();
                continue;
            }
            let why = refused!(done, InvalidSpec, at);
            assert!(
                why.contains("ud_wide_old") && why.contains("64"),
                "{at}: {why}"
            );
        }
        // Every other change still goes.
        let index = crate::DynIndex::new(id("ud_wide_i"), vec![id("c1")]);
        e.add_index(&t, index).await.map_err(ok).unwrap();
        e.rename_column(&t, &id("c1"), &id("first"))
            .await
            .map_err(ok)
            .unwrap();
        put(e, "ud_wide", json!({"first": 1, "c60": 60})).await;
        model(e, "ud_wide")
            .await
            .delete(1_i64, e.pool())
            .await
            .unwrap();
        let old = kept(e, "ud_wide_old", &["c1", "c60"]).await;
        assert_eq!(old, [json!(["delete", 1, 60])], "{at}");
    }
}

/// Drop the trigger that keeps an updated row, as another tool would.
async fn lose(p: &Place) {
    let name = p.ddl.dialect().quote_ident("ud_prices_old_u");
    match &p.ddl {
        // MySQL prepares no such statement.
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let drop = rustango::testkit::sql::raw_sql(format!("DROP TRIGGER {name}"));
            drop.execute(my).await.unwrap();
        }
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => raw(&format!("DROP TRIGGER {name} ON ud_prices"), &p.ddl).await,
        _ => raw(&format!("DROP TRIGGER {name}"), &p.ddl).await,
    }
}

/// A trigger that another tool dropped is found, and any change makes it again.
#[tokio::test]
async fn a_missing_trigger_is_found_and_made_again() {
    let _g = live_lock().lock().await;
    for p in places("a_missing_trigger_is_found_and_made_again").await {
        let (e, t) = (&p.editor, id("ud_prices"));
        let at = p.label;
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        both(&p).await;
        lose(&p).await;
        let why = refused!(e.check(&t).await, Drifted, at);
        assert!(why.contains("ud_prices_old_u"), "{at}: {why}");
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        e.check(&t).await.map_err(ok).unwrap();
        lose(&p).await;
        let index = crate::DynIndex::new(id("ud_prices_i"), vec![id("price")]);
        e.add_index(&t, index).await.map_err(ok).unwrap();
        e.check(&t).await.map_err(ok).unwrap();

        // A crash after the triggers were dropped.
        let old = e.get("ud_prices").await.unwrap().table_spec().unwrap();
        let mut new = old.clone();
        new.touched = None;
        for undo in [true, false] {
            lose(&p).await;
            crash(
                e,
                "ud_prices",
                Some(&old),
                Some(&new),
                vec![DynStep::ChangeTriggers],
            )
            .await;
            let done = match undo {
                true => e.undo(&t).await,
                false => e.resume(&t).await,
            };
            let spec = done.map_err(ok).unwrap().table_spec().unwrap();
            assert_eq!(spec, if undo { old.clone() } else { new.clone() }, "{at}");
            e.check(&t).await.map_err(ok).unwrap();
        }
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        assert_eq!(
            all(e, "ud_prices", "id").await[0]["seen"],
            Value::Null,
            "{at}"
        );
        let m = model(e, "ud_prices").await;
        m.delete(1_i64, e.pool()).await.unwrap();
        assert_eq!(
            kept(e, "ud_prices_old", &["price"]).await,
            [json!(["delete", 1])],
            "{at}"
        );
    }
}

#[tokio::test]
async fn a_delete_elsewhere_keeps_the_old_row_or_is_refused() {
    let _g = live_lock().lock().await;
    for p in places("a_delete_elsewhere_keeps_the_old_row_or_is_refused").await {
        let (e, at) = (&p.editor, p.label);
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        e.create(&table("ud_shops", vec![]), "").await.unwrap();
        let shop = col("shop", DynType::I64).references(id("ud_shops"), DynOnDelete::Cascade);
        let secret = text("api_key", 20).nullable().secret();
        e.create(&table("ud_goods", vec![shop, secret]), "")
            .await
            .unwrap();
        let keeps = e.keep_old_rows(&id("ud_goods")).await;
        if at.contains("mysql") {
            let why = refused!(keeps, InvalidSpec, at);
            assert!(why.contains("`shop` must refuse"), "{at}: {why}");
            refused!(e.get("ud_goods_old").await, NotFound, at);
            continue;
        }
        keeps.unwrap_or_else(|x| panic!("{at}: {x}"));
        put(e, "ud_shops", json!({})).await;
        put(e, "ud_goods", json!({"shop": 1})).await;
        let (t, key) = (q("ud_goods"), q("api_key"));
        raw(&format!("UPDATE {t} SET {key} = 's3cret'"), e.pool()).await;
        model(e, "ud_shops")
            .await
            .delete(1_i64, e.pool())
            .await
            .unwrap();
        let old = all(e, "ud_goods_old", "old_id").await;
        assert_eq!(
            (&old[1]["old_what"], &old[1]["shop"]),
            (&json!("delete"), &json!(1)),
            "{at}"
        );
        assert!(!json!(old).to_string().contains("s3cret"), "{at}: {old:?}");
    }
}

/// A login that may make tables but no triggers. MySQL's binary log is asked
/// before anything runs; a missing right shows only after the table is there.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_table_without_its_triggers_is_not_ready() {
    use rustango::testkit::matrix::{Backend, ScratchDb};
    let _g = live_lock().lock().await;
    let Some(url) = Backend::MySql.admin_url("a_table_without_its_triggers_is_not_ready") else {
        return;
    };
    let db = ScratchDb::create(&url, "tapi_dyn").await;
    let root = Pool::connect(db.url()).await.unwrap();
    let place = super::tests::own("mysql", root.clone(), Box::new(())).await;
    let login = format!("tapi_w_{}", std::process::id());
    let rights = "SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX, REFERENCES";
    let all = format!("`{}`.*", db.name());
    raw(
        &format!("CREATE USER '{login}'@'%' IDENTIFIED BY 'w-Pass_1'"),
        &root,
    )
    .await;
    raw(&format!("GRANT {rights} ON {all} TO '{login}'@'%'"), &root).await;
    let (_, host) = db.url().rsplit_once('@').unwrap();
    let url = format!("mysql://{login}:w-Pass_1@{host}");
    let weak = Pool::connect(&url).await.unwrap();
    let e = &TableEditor::new(&place.editor.rules, &weak).unwrap();

    let t = id("ud_prices");
    let asked_first = match e.create(&prices().touched(id("seen")), "").await {
        Err(DynModelError::Ddl { why, .. }) => {
            assert!(why.contains("log_bin_trust_function_creators"), "{why}");
            refused!(e.get("ud_prices").await, NotFound, "nothing is left");
            true
        }
        Err(DynModelError::HalfDone { why, .. }) => {
            assert!(why.to_lowercase().contains("trigger"), "{why}");
            refused!(
                e.model("ud_prices", ReflectOptions::default()).await,
                HalfDone,
                "not ready"
            );
            false
        }
        other => panic!("{other:?}"),
    };
    if !asked_first {
        raw(&format!("GRANT TRIGGER ON {all} TO '{login}'@'%'"), &root).await;
        // The server reads the rights of a login when it connects.
        weak.close().await;
        let strong = Pool::connect(&url).await.unwrap();
        let e = &TableEditor::new(&place.editor.rules, &strong).unwrap();
        e.resume(&t).await.unwrap();
        e.check(&t).await.unwrap();
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        assert!(all_seen(e).await);
        strong.close().await;
    }
    weak.close().await;
    raw(&format!("DROP USER '{login}'@'%'"), &root).await;
}

#[cfg(feature = "mysql")]
async fn all_seen(e: &TableEditor) -> bool {
    let rows = all(e, "ud_prices", "id").await;
    !rows.is_empty() && rows.iter().all(|r| r["seen"].is_string())
}

/// A login of another tool writes with the grants of the guide, not without.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn another_login_needs_two_grants_for_old_rows() {
    use rustango::sql::{raw_execute_on, transaction_pool};
    let _g = live_lock().lock().await;
    for p in places("another_login_needs_two_grants_for_old_rows").await {
        let e = &p.editor;
        if p.label != "postgres" {
            continue;
        }
        both(&p).await;
        put(e, "ud_prices", json!({"name": "pen", "price": 1})).await;
        let tool = format!("tapi_tool_{}", std::process::id());
        raw(&format!("CREATE ROLE {tool}"), e.pool()).await;
        raw(&format!("GRANT USAGE ON SCHEMA public TO {tool}"), e.pool()).await;
        raw(
            &format!("GRANT SELECT, UPDATE ON ud_prices TO {tool}"),
            e.pool(),
        )
        .await;
        let write = async || {
            let mut tx = transaction_pool(e.pool()).await.unwrap();
            let role = format!("SET LOCAL ROLE {tool}");
            raw_execute_on(&role, Vec::new(), &mut tx).await.unwrap();
            let sql = "UPDATE ud_prices SET price = price + 1";
            let done = raw_execute_on(sql, Vec::new(), &mut tx).await;
            tx.commit().await.unwrap();
            done
        };
        let without = write().await.unwrap_err().to_string();
        raw(
            &format!("GRANT INSERT ON ud_prices_old TO {tool}"),
            e.pool(),
        )
        .await;
        let sequence = "ud_prices_old_old_id_seq";
        raw(
            &format!("GRANT USAGE ON SEQUENCE {sequence} TO {tool}"),
            e.pool(),
        )
        .await;
        let with = write().await;
        raw(&format!("DROP OWNED BY {tool}"), e.pool()).await;
        raw(&format!("DROP ROLE {tool}"), e.pool()).await;
        assert!(without.contains("ud_prices_old"), "{without}");
        assert_eq!(with.unwrap(), 1);
        assert_eq!(
            kept(e, "ud_prices_old", &["price"]).await,
            [json!(["update", 1])]
        );
    }
}

/// What the options hide in a table is hidden in its old rows, which may keep
/// it under an earlier name or a number.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[tokio::test]
async fn options_reach_into_old_rows() {
    use axum::http::Request;
    let _g = live_lock().lock().await;
    for p in places("options_reach_into_old_rows").await {
        let (e, t, at) = (&p.editor, id("ud_staff"), p.label);
        let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
        let spec = table(
            "ud_staff",
            vec![text("name", 20), text("pay", 20), text("grade", 20)],
        );
        e.create(&spec, "").await.map_err(ok).unwrap();
        e.keep_old_rows(&t).await.map_err(ok).unwrap();
        e.rename_column(&t, &id("pay"), &id("salary"))
            .await
            .map_err(ok)
            .unwrap();
        let first = json!({"name": "open", "salary": "secret-1", "grade": "secret-0"});
        put(e, "ud_staff", first).await;
        let new = async |v: Value| {
            let m = model(e, "ud_staff").await;
            m.update(1_i64, &row(v), e.pool()).await.unwrap();
        };
        new(json!({"name": "open 2"})).await;
        // `grade` comes back in the place `grade_2`, which has no column after it.
        let back = text("grade", 20).nullable();
        let drop = async || e.drop_column(&t, &id("grade"), DataLoss::Allow).await;
        drop().await.map_err(ok).unwrap();
        e.add_column(&t, back).await.map_err(ok).unwrap();
        new(json!({"grade": "secret-2"})).await;
        new(json!({"name": "new"})).await;
        drop().await.map_err(ok).unwrap();
        assert_eq!(
            kept(e, "ud_staff_old", &["pay", "grade", "grade_2"]).await,
            [
                json!(["update", "secret-1", "secret-0", null]),
                json!(["update", "secret-1", null, null]),
                json!(["update", "secret-1", null, "secret-2"]),
            ],
            "{at}"
        );

        let specs = crate::DynSpecs::new::<DynTable>("ud_")
            .unwrap()
            .options(crate::ReflectOptions::default().secret(&["salary", "grade"]))
            .view(|v| Ok(v.public_reads()));
        let api = crate::DynRouter::new(specs).access(crate::DynAccess::Public);
        let api = api.router("/api", e.pool().clone());
        let req = Request::get("/api/ud_staff_old");
        let req = req.body(axum::body::Body::empty()).unwrap();
        let res = tower::ServiceExt::oneshot(api, req).await.unwrap();
        assert_eq!(res.status().as_u16(), 200, "{at}");
        let body = axum::body::to_bytes(res.into_body(), 1 << 20).await;
        let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
        assert!(body.contains("open"), "{at}: {body}");
        for word in ["secret", "pay", "grade"] {
            assert!(!body.contains(word), "{at}: {body}");
        }
    }
}
