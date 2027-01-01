//! The audit log of rows that code writes, in every place.

use rustango::orm::audit::{self, AuditFilter};
use rustango::sql;
use rustango::sql::Pool;
use rustango::testkit::matrix::{drop_table, live_lock};
use serde_json::{json, Map, Value};

use super::tests::{col, f, id, places, row, table, text, Place};
use crate::{
    CsvImport, DynColumn, DynModel, DynModelError, DynOnDelete, DynSpecs, DynTable, DynType,
    ReflectOptions,
};

/// `(operation, key, changes)` of every entry on `table`, oldest first.
async fn log(pool: &Pool, table: &str) -> Vec<(String, String, Value)> {
    let of = AuditFilter::default().with_entity_table(Some(table.to_owned()));
    let mut found = audit::list(pool, &of, 5000, 0).await.unwrap();
    found.sort_by_key(|e| e.id);
    let one = |e: audit::AuditEntry| (e.operation, e.entity_pk, e.changes);
    found.into_iter().map(one).collect()
}

/// `operation key` of each entry, sorted: many rows are written in no set order.
async fn said(pool: &Pool, table: &str) -> Vec<String> {
    let mut all: Vec<_> = log(pool, table).await;
    all.sort_by(|a, b| (&a.0, a.1.len(), &a.1).cmp(&(&b.0, b.1.len(), &b.1)));
    let one = |(op, key, _): (String, String, Value)| format!("{op} {key}");
    all.into_iter().map(one).collect()
}

fn rows(all: &[Value]) -> Vec<Map<String, Value>> {
    all.iter().cloned().map(row).collect()
}

async fn model(p: &Place, name: &str, opts: ReflectOptions) -> DynModel {
    let model = p.editor.model(name, opts).await;
    model.unwrap_or_else(|e| panic!("{}: {name}: {e}", p.label))
}

async fn make(p: &Place, name: &str, columns: Vec<DynColumn>) {
    let made = p.editor.create(&table(name, columns), "").await;
    made.unwrap_or_else(|e| panic!("{}: {name}: {e}", p.label));
}

fn to(column: &str, table: &str, on_delete: DynOnDelete) -> DynColumn {
    let column = col(column, DynType::I64).nullable();
    column.references(id(table), on_delete)
}

/// A new place with an audit log.
async fn ready(test: &str) -> Vec<Place> {
    let all = places(test).await;
    for p in &all {
        audit::ensure_table(&p.ddl).await.unwrap();
    }
    all
}

/// Each write of one row or of many has its entry; without the option, none.
#[tokio::test]
async fn every_write_of_code_is_in_the_log() {
    let _g = live_lock().lock().await;
    for p in ready("every_write_of_code_is_in_the_log").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let parts = vec![
            text("sku", 20).unique(),
            col("qty", DynType::I64).default(0),
            text("note", 20).nullable(),
            text("api_key", 20).nullable(),
        ];
        make(&p, "ud_parts", parts).await;
        let plain = model(&p, "ud_parts", ReflectOptions::default()).await;
        plain.insert(&row(json!({"sku": "x"})), pool).await.unwrap();
        plain.objects().delete(pool).await.unwrap();
        assert_eq!(
            log(pool, "ud_parts").await,
            [],
            "{at}: it is off by default"
        );

        let opts = ReflectOptions::default()
            .not_secret(&["api_key"])
            .audit(&["qty", "api_key"]);
        // A name like a credential's is masked where the column counts as one.
        let secret = ReflectOptions::default().audit(&["qty", "api_key"]);
        let some = model(&p, "ud_parts", opts).await;
        let one = row(json!({"sku": "a", "qty": 1, "api_key": "hush"}));
        let one = some.insert(&one, pool).await.unwrap();
        let key = one.get("id").unwrap().as_i64().unwrap();
        let hidden = model(&p, "ud_parts", secret).await;
        hidden
            .update(key, &row(json!({"qty": 2})), pool)
            .await
            .unwrap();
        hidden
            .update(key, &row(json!({"note": "n"})), pool)
            .await
            .unwrap();
        hidden.delete(key, pool).await.unwrap();
        let got = log(pool, "ud_parts").await;
        let ops: Vec<_> = got
            .iter()
            .map(|(op, k, _)| (op.as_str(), k.clone()))
            .collect();
        let k = key.to_string();
        // A change of a column nobody asked for is no entry.
        let want = [("create", k.clone()), ("update", k.clone()), ("delete", k)];
        assert_eq!(ops, want, "{at}: {got:?}");
        assert_eq!(got[1].2, json!({"qty": {"before": 1, "after": 2}}), "{at}");
        let gone = got[2].2.to_string();
        assert!(!gone.contains("hush"), "{at}: {gone}");
        assert!(gone.contains("api_key"), "{at}: {gone}");
        assert!(!gone.contains("sku"), "{at}: {gone}");

        let all = model(&p, "ud_parts", ReflectOptions::default().audit_all()).await;
        let before = said(pool, "ud_parts").await.len();
        let many = rows(&[json!({"sku": "b"}), json!({"sku": "c", "qty": 5})]);
        all.insert_many(&many, pool).await.unwrap();
        let many = rows(&[json!({"sku": "c", "qty": 6}), json!({"sku": "d", "qty": 7})]);
        all.upsert_many(&many, &["sku"], pool).await.unwrap();
        // The same again changes nothing.
        all.upsert_many(&many, &["sku"], pool).await.unwrap();
        let few = all.objects().filter("qty__gte", 6_i64);
        let n = few.update(&[("qty", f("qty + 1"))], pool).await.unwrap();
        assert_eq!(n, 2, "{at}");
        assert_eq!(all.objects().delete(pool).await.unwrap(), 3, "{at}");
        let got = log(pool, "ud_parts").await.split_off(before);
        let mut ops: Vec<_> = got.iter().map(|(op, ..)| op.as_str()).collect();
        ops[4..].sort_unstable();
        let want = [
            "create", "create", "update", "create", "delete", "delete", "delete", "update",
            "update",
        ];
        let mut have = ops.clone();
        have[2..4].sort_unstable();
        let mut want = want.to_vec();
        want[2..4].sort_unstable();
        assert_eq!(have, want, "{at}: {got:?}");

        // Values of their own for many rows, on a connection of the caller.
        let one = all.insert(&row(json!({"sku": "e", "qty": 1})), pool).await;
        let two = all.insert(&row(json!({"sku": "f", "qty": 2})), pool).await;
        let key = |r: &crate::DynRow| r.get("id").unwrap().as_i64().unwrap();
        let (one, two) = (key(&one.unwrap()), key(&two.unwrap()));
        let before = log(pool, "ud_parts").await.len();
        // The second row stays as it is, and the third is not there.
        let many = rows(&[
            json!({"id": one, "qty": 9}),
            json!({"id": two, "qty": 2}),
            json!({"id": two + 1000, "qty": 3}),
        ]);
        all.update_many(&many, pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let new = row(json!({"qty": 10}));
        all.update_on(two, &new, &mut conn).await.unwrap();
        drop(conn);
        let got = log(pool, "ud_parts").await.split_off(before);
        let of = |k: i64, was: i64, now: i64| {
            let change = json!({"qty": {"before": was, "after": now}});
            ("update".to_owned(), k.to_string(), change)
        };
        assert_eq!(got, [of(one, 1, 9), of(two, 2, 10)], "{at}");
    }
}

/// Writers of new rows side by side all end, also on MySQL, where their first
/// looks lock the same gap.
#[tokio::test]
async fn audited_upserts_run_side_by_side() {
    let _g = live_lock().lock().await;
    for p in ready("audited_upserts_run_side_by_side").await {
        let (pool, at) = (p.editor.pool(), p.label);
        make(&p, "ud_parts", vec![text("sku", 20).unique()]).await;
        let parts = model(&p, "ud_parts", ReflectOptions::default().audit_all()).await;
        for round in 0..10 {
            let new = |who: &str| {
                let sku = |n: i32| json!({"sku": format!("{round} {n} {who}")});
                rows(&(0..40).map(sku).collect::<Vec<_>>())
            };
            let (a, b, c) = (new("a"), new("b"), new("c"));
            let (a, b, c) = tokio::join!(
                parts.upsert_many(&a, &["sku"], pool),
                parts.upsert_many(&b, &["sku"], pool),
                parts.upsert_many(&c, &["sku"], pool)
            );
            for done in [a, b, c] {
                assert_eq!(done.unwrap_or_else(|e| panic!("{at}: {round}: {e}")), 40);
            }
        }
        assert_eq!(log(pool, "ud_parts").await.len(), 1200, "{at}");
    }
}

/// A row that another writer adds while the upsert waits is an update in the
/// log, with its old values.
#[tokio::test]
async fn an_upsert_of_a_row_just_added_elsewhere_is_an_update() {
    let _g = live_lock().lock().await;
    for p in ready("an_upsert_of_a_row_just_added_elsewhere_is_an_update").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let columns = vec![text("sku", 20).unique(), col("qty", DynType::I64)];
        make(&p, "ud_parts", columns).await;
        let plain = model(&p, "ud_parts", ReflectOptions::default()).await;
        let parts = model(&p, "ud_parts", ReflectOptions::default().audit_all()).await;
        let mut other = sql::transaction_pool(pool).await.unwrap();
        let first = rows(&[json!({"sku": "a", "qty": 1})]);
        plain.insert_many_on(&first, &mut other).await.unwrap();
        let many = rows(&[json!({"sku": "a", "qty": 2}), json!({"sku": "b", "qty": 3})]);
        let ends = async {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            other.commit().await.unwrap();
        };
        let (done, ()) = tokio::join!(parts.upsert_many(&many, &["sku"], pool), ends);
        done.unwrap_or_else(|e| panic!("{at}: {e}"));
        let mut got: Vec<_> = log(pool, "ud_parts").await;
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let ops: Vec<_> = got.iter().map(|(op, ..)| op.as_str()).collect();
        assert_eq!(ops, ["create", "update"], "{at}: {got:?}");
        let change = json!({"qty": {"before": 1, "after": 2}});
        assert_eq!(got[1].2, change, "{at}");
    }
}

/// The entry and the write are one: neither is there without the other.
#[tokio::test]
async fn a_write_without_its_entry_is_undone() {
    let _g = live_lock().lock().await;
    for p in ready("a_write_without_its_entry_is_undone").await {
        let (pool, at) = (p.editor.pool(), p.label);
        make(&p, "ud_parts", vec![text("sku", 20).unique()]).await;
        let parts = model(&p, "ud_parts", ReflectOptions::default().audit_all()).await;
        let kept = parts.insert(&row(json!({"sku": "a"})), pool).await.unwrap();
        let key = kept.get("id").unwrap().as_i64().unwrap();
        drop_table(&p.ddl, "rustango_audit_log").await;
        let new = row(json!({"sku": "b"}));
        let many = [new.clone()];
        assert!(parts.insert(&new, pool).await.is_err(), "{at}");
        assert!(parts.insert_many(&many, pool).await.is_err(), "{at}");
        assert!(
            parts.upsert_many(&many, &["sku"], pool).await.is_err(),
            "{at}"
        );
        assert!(parts.update(key, &new, pool).await.is_err(), "{at}");
        assert!(parts.delete(key, pool).await.is_err(), "{at}");
        assert!(parts.objects().delete(pool).await.is_err(), "{at}");
        let left = parts.objects().fetch(pool).await.unwrap();
        assert_eq!(left.len(), 1, "{at}");
        assert_eq!(left[0].get("sku"), Some(&json!("a")), "{at}");
    }
}

/// Customers, their orders and the lines of those (gone with them), and notes
/// that lose their link; more orders than one part of a write.
async fn linked(p: &Place) -> i64 {
    let pool = p.editor.pool();
    make(p, "ud_customers", vec![text("name", 20)]).await;
    let gone = DynOnDelete::Cascade;
    let customer = || to("customer_id", "ud_customers", gone);
    make(p, "ud_orders", vec![customer()]).await;
    make(
        p,
        "ud_lines",
        vec![to("order_id", "ud_orders", gone), text("what", 20)],
    )
    .await;
    let loses = to("customer_id", "ud_customers", DynOnDelete::SetNull);
    make(p, "ud_notes", vec![loses, text("what", 20)]).await;
    let off = ReflectOptions::default;
    let customers = model(p, "ud_customers", off()).await;
    let mut keys = Vec::new();
    for name in ["Ada", "Bo"] {
        let saved = customers.insert(&row(json!({"name": name})), pool).await;
        keys.push(saved.unwrap().get("id").unwrap().as_i64().unwrap());
    }
    let orders = model(p, "ud_orders", off()).await;
    let many: Vec<_> = (0..502)
        .map(|n| row(json!({"customer_id": keys[usize::from(n == 501)]})))
        .collect();
    orders.insert_many(&many, pool).await.unwrap();
    let some = orders
        .objects()
        .order_by_asc("id")
        .fetch(pool)
        .await
        .unwrap();
    let (first, last) = (some[0].get("id").unwrap(), some[501].get("id").unwrap());
    let lines = model(p, "ud_lines", off()).await;
    for order in [first, last] {
        let line = row(json!({"order_id": order, "what": "bolt"}));
        lines.insert(&line, pool).await.unwrap();
    }
    let notes = model(p, "ud_notes", off()).await;
    for customer in &keys {
        let note = row(json!({"customer_id": customer, "what": "call"}));
        notes.insert(&note, pool).await.unwrap();
    }
    keys[0]
}

/// A row that goes, or loses its link, with another one has its own entry when
/// its table is audited; the tables between them need not be.
#[tokio::test]
async fn rows_behind_a_link_are_in_the_log() {
    let _g = live_lock().lock().await;
    for p in ready("rows_behind_a_link_are_in_the_log").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let ada = linked(&p).await;
        let customers = model(&p, "ud_customers", ReflectOptions::default()).await;
        model(&p, "ud_lines", ReflectOptions::default().audit_all()).await;
        model(
            &p,
            "ud_notes",
            ReflectOptions::default().audit(&["customer_id"]),
        )
        .await;
        assert!(customers.delete(ada, pool).await.unwrap(), "{at}");
        assert_eq!(log(pool, "ud_customers").await, [], "{at}");
        assert_eq!(log(pool, "ud_orders").await, [], "{at}");
        let lines = log(pool, "ud_lines").await;
        assert_eq!(lines.len(), 1, "{at}: {lines:?}");
        assert_eq!(lines[0].0, "delete", "{at}");
        assert!(lines[0].2.to_string().contains("bolt"), "{at}: {lines:?}");
        let notes = log(pool, "ud_notes").await;
        assert_eq!(notes.len(), 1, "{at}: {notes:?}");
        assert_eq!(notes[0].0, "update", "{at}");
        assert_eq!(notes[0].2, json!({"customer_id": null}), "{at}");
        // The queryset takes the same way.
        assert_eq!(customers.objects().delete(pool).await.unwrap(), 1, "{at}");
        assert_eq!(log(pool, "ud_lines").await.len(), 2, "{at}");
        assert_eq!(log(pool, "ud_notes").await.len(), 2, "{at}");
    }
}

/// `DynSpecs` with the audit on knows the tables its specs describe, also one
/// that nobody read before.
#[tokio::test]
async fn specs_audit_the_tables_behind_a_link() {
    let _g = live_lock().lock().await;
    for p in ready("specs_audit_the_tables_behind_a_link").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let ada = linked(&p).await;
        let specs = DynSpecs::new::<DynTable>("ud_").unwrap();
        let specs = specs.options(ReflectOptions::default().audit_all());
        let customers = specs.served("ud_customers", pool).await.unwrap().unwrap();
        assert!(customers.model().delete(ada, pool).await.unwrap(), "{at}");
        let k = ada.to_string();
        assert_eq!(
            said(pool, "ud_customers").await,
            [format!("delete {k}")],
            "{at}"
        );
        let orders = said(pool, "ud_orders").await;
        assert_eq!(orders.len(), 501, "{at}");
        assert!(orders.iter().all(|e| e.starts_with("delete ")), "{at}");
        assert_eq!(said(pool, "ud_lines").await.len(), 1, "{at}");
        assert_eq!(said(pool, "ud_notes").await.len(), 1, "{at}");
    }
}

/// A row that is only marked as deleted says so.
#[tokio::test]
async fn a_marked_row_is_a_soft_delete() {
    let _g = live_lock().lock().await;
    for p in ready("a_marked_row_is_a_soft_delete").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let gone = col("deleted_at", DynType::DateTime).nullable();
        make(&p, "ud_parts", vec![text("sku", 20), gone]).await;
        let opts = ReflectOptions::default()
            .soft_delete("deleted_at")
            .audit(&["sku"]);
        let parts = model(&p, "ud_parts", opts).await;
        let kept = parts.insert(&row(json!({"sku": "a"})), pool).await.unwrap();
        let key = kept.get("id").unwrap().as_i64().unwrap();
        assert!(parts.delete(key, pool).await.unwrap(), "{at}");
        assert!(!parts.delete(key, pool).await.unwrap(), "{at}: it is gone");
        let want = [format!("create {key}"), format!("soft_delete {key}")];
        assert_eq!(said(pool, "ud_parts").await, want, "{at}");
    }
}

/// A row that comes back from the trash says so, and one that goes for good
/// is a delete.
#[tokio::test]
async fn the_way_out_of_the_trash_is_in_the_log() {
    let _g = live_lock().lock().await;
    for p in ready("the_way_out_of_the_trash_is_in_the_log").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let gone = col("deleted_at", DynType::DateTime).nullable();
        make(&p, "ud_parts", vec![text("sku", 20), gone]).await;
        let opts = ReflectOptions::default()
            .soft_delete("deleted_at")
            .audit(&["sku"]);
        let parts = model(&p, "ud_parts", opts).await;
        let kept = parts.insert(&row(json!({"sku": "a"})), pool).await.unwrap();
        let key = kept.get("id").unwrap().as_i64().unwrap();
        assert!(!parts.restore(key, pool).await.unwrap(), "{at}: it is live");
        assert!(parts.delete(key, pool).await.unwrap(), "{at}");
        assert!(parts.restore(key, pool).await.unwrap(), "{at}");
        assert!(parts.delete(key, pool).await.unwrap(), "{at}");
        assert!(parts.force_delete(key, pool).await.unwrap(), "{at}");
        assert!(!parts.force_delete(key, pool).await.unwrap(), "{at}");
        let ops: Vec<_> = log(pool, "ud_parts").await;
        let ops: Vec<_> = ops.iter().map(|(op, ..)| op.as_str()).collect();
        let want = ["create", "soft_delete", "restore", "soft_delete", "delete"];
        assert_eq!(ops, want, "{at}");
    }
}

/// An import writes an entry for each row when the table's audit is on, also
/// for a row it updates; else none of its own.
#[tokio::test]
async fn an_import_is_audited_like_other_writes() {
    let _g = live_lock().lock().await;
    for p in ready("an_import_is_audited_like_other_writes").await {
        let (pool, at) = (p.editor.pool(), p.label);
        make(
            &p,
            "ud_parts",
            vec![text("sku", 20).unique(), text("note", 20)],
        )
        .await;
        let file = |text: &str| std::io::Cursor::new(text.to_owned());
        let plain = model(&p, "ud_parts", ReflectOptions::default()).await;
        let new = CsvImport::new();
        let first = new.run(&plain, file("sku,note\na,x\n"), pool);
        first.await.unwrap();
        assert_eq!(log(pool, "ud_parts").await, [], "{at}");
        let parts = model(&p, "ud_parts", ReflectOptions::default().audit_all()).await;
        let by = CsvImport::new().update_by(&["sku"]);
        let next = by.run(&parts, file("sku,note\na,y\nb,z\n"), pool);
        next.await.unwrap();
        let got = log(pool, "ud_parts").await;
        let mut ops: Vec<_> = got.iter().map(|(op, ..)| op.as_str()).collect();
        ops.sort_unstable();
        assert_eq!(ops, ["create", "update"], "{at}: {got:?}");
        // Nothing saved, nothing told.
        let wrong = new.run(&parts, file("sku,note\nc,z\na,z\n"), pool);
        assert!(wrong.await.is_err(), "{at}");
        assert_eq!(log(pool, "ud_parts").await.len(), 2, "{at}");
    }
}

/// An entry names its row by the key, so a table without one has no log.
#[tokio::test]
async fn the_audit_needs_a_key() {
    let _g = live_lock().lock().await;
    for p in ready("the_audit_needs_a_key").await {
        let name = p.ddl.dialect().quote_ident("ud_no_key");
        super::tests::raw(&format!("CREATE TABLE {name} (n INTEGER)"), &p.ddl).await;
        let opts = ReflectOptions::default().audit_all();
        let read = DynModel::reflect_with(&id("ud_no_key"), opts, p.editor.pool()).await;
        let refused = matches!(read, Err(DynModelError::NoSinglePrimaryKey { .. }));
        assert!(refused, "{}: {read:?}", p.label);
        let opts = ReflectOptions::default().audit(&["nope"]);
        let read = DynModel::reflect_with(&id("ud_no_key"), opts, p.editor.pool()).await;
        let refused = matches!(read, Err(DynModelError::UnknownField { .. }));
        assert!(refused, "{}: {read:?}", p.label);
    }
}

/// The writes by schema that apps and the admin use leave entries too, a soft
/// delete under its own name.
#[tokio::test]
async fn a_write_by_schema_is_in_the_log() {
    use rustango::core::{DeleteQuery, SqlValue, WhereExpr};
    use rustango::orm::soft_delete;
    let _g = live_lock().lock().await;
    for p in ready("a_write_by_schema_is_in_the_log").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let parts = vec![
            text("sku", 20),
            col("gone_at", DynType::DateTime).nullable(),
        ];
        make(&p, "ud_marked", parts).await;
        let opts = ReflectOptions::default()
            .audit(&["sku"])
            .soft_delete("gone_at");
        let m = model(&p, "ud_marked", opts).await;
        let new = m.insert(&row(json!({"sku": "a"})), pool).await.unwrap();
        let key = new.get("id").unwrap().as_i64().unwrap();
        let (schema, pk) = (m.schema(), || SqlValue::I64(key));
        let n = soft_delete::soft_delete(pool, schema, "id", pk()).await;
        assert_eq!(n.unwrap(), 1, "{at}");
        let n = soft_delete::restore(pool, schema, "id", pk()).await;
        assert_eq!(n.unwrap(), 1, "{at}");
        let mut tx = sql::transaction_pool(pool).await.unwrap();
        let n = soft_delete::soft_delete_tx(&mut tx, schema, "id", pk()).await;
        tx.commit().await.unwrap();
        assert_eq!(n.unwrap(), 1, "{at}");
        let all = DeleteQuery::new(schema, WhereExpr::And(vec![]));
        assert_eq!(audit::delete(pool, &all).await.unwrap(), 1, "{at}");
        let ops: Vec<_> = log(pool, "ud_marked").await;
        let ops: Vec<_> = ops.iter().map(|(op, ..)| op.as_str()).collect();
        let want = ["create", "soft_delete", "restore", "soft_delete", "delete"];
        assert_eq!(ops, want, "{at}");
        drop_table(&p.ddl, "ud_marked").await;
    }
}
