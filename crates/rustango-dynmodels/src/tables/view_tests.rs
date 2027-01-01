//! Views, summary tables and their refresh, in every place.

use rust_decimal::Decimal;
use rustango::core::Column as _;
use rustango::sql::{DialectKind, FetcherPool as _, UpdaterPool as _};
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::oneshot;

use super::tests::{col, crash, f, id, model, places, raw, refused, row, table, text, Place};
use super::*;
use crate::{DynCondition, DynIndex, DynJoin, DynOnDelete, DynStep, DynTotal, DynType};

/// Customers and their orders: Ada 10.00 and 2.50, Bo 4.00, one of nobody.
async fn shop(p: &Place) {
    let (e, at) = (&p.editor, p.label);
    let customers = vec![
        text("name", 20),
        text("city", 20).nullable(),
        text("api_key", 20).nullable(),
    ];
    let owner = col("customer_id", DynType::I64)
        .nullable()
        .references(id("ud_customers"), DynOnDelete::Restrict);
    let orders = vec![
        owner,
        col("total", DynType::Decimal).decimal(10, 2),
        col("qty", DynType::I32).default(1),
        col("paid", DynType::Bool).default(true),
    ];
    for spec in [table("ud_customers", customers), table("ud_orders", orders)] {
        e.create(&spec, "")
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
    }
    let ada = insert(p, "ud_customers", json!({"name": "Ada", "city": "Rome"})).await;
    let bo = insert(p, "ud_customers", json!({"name": "Bo"})).await;
    for (who, total) in [
        (json!(ada), "10"),
        (json!(ada), "2.50"),
        (json!(bo), "4"),
        (Value::Null, "7"),
    ] {
        insert(p, "ud_orders", json!({"customer_id": who, "total": total})).await;
    }
}

async fn insert(p: &Place, name: &str, values: Value) -> i64 {
    let saved = model(&p.editor, name).await;
    let saved = saved.insert(&row(values), p.editor.pool()).await;
    let saved = saved.unwrap_or_else(|x| panic!("{}: {x}", p.label));
    saved.get("id").unwrap().as_i64().unwrap()
}

fn cond(s: &str) -> DynCondition {
    DynCondition::parse(s).unwrap()
}

fn customer() -> DynJoin {
    DynJoin::new(id("customer"), id("customer_id"), id("ud_customers"))
}

/// What each customer bought, the most first.
fn by_customer() -> DynQuerySpec {
    DynQuerySpec::new(id("ud_orders"))
        .join(customer())
        .show(id("name"), f("customer.name"))
        .count(id("orders"))
        .total(id("sold"), DynTotal::Sum, f("total * qty"))
        .order_by(id("sold"), true)
}

async fn all(e: &TableEditor, name: &str) -> Vec<Value> {
    let rows = model(e, name).await.objects().fetch(e.pool()).await;
    let rows = rows.unwrap_or_else(|x| panic!("{name}: {x}")).into_iter();
    rows.map(|r| {
        let mut r = r.into_map();
        r.remove("id");
        Value::Object(r)
    })
    .collect()
}

fn sorted(mut rows: Vec<Value>) -> Vec<Value> {
    rows.sort_by_key(ToString::to_string);
    rows
}

/// A view, a summary table and a preview give one answer; the view follows
/// the rows at once, the summary table with its refresh.
#[tokio::test]
async fn a_view_and_a_summary_table_show_an_answer() {
    let _g = live_lock().lock().await;
    for p in places("a_view_and_a_summary_table_show_an_answer").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let q = by_customer();
        let line = |n: &str, o: i64, s: &str| json!({"name": n, "orders": o, "sold": s});
        let want = vec![line("Ada", 2, "12.50"), line("Bo", 1, "4.00")];

        let seen = e
            .preview(&q, &DynReader::app())
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        let rows: Vec<_> = seen.rows.into_iter().map(|r| r.into_map()).collect();
        assert_eq!(json!(rows), json!(want), "{at}");
        assert_eq!(seen.columns.len(), 3);

        let view = e
            .create_view(&id("ud_best"), &q, "Best", &DynReader::app())
            .await;
        let view = view.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!((view.kind.as_str(), view.state), ("view", DynState::Ready));
        assert_eq!(sorted(all(e, "ud_best").await), want, "{at}");
        let m = model(e, "ud_best").await;
        assert!(m.is_read_only() && m.pk().is_none(), "{at}");
        let big = m.objects().filter("sold__gte", Decimal::from(5));
        assert_eq!(big.count(e.pool()).await.unwrap(), 1, "{at}");

        let made = e
            .create_summary(&id("ud_totals"), &q, "Totals", &DynReader::app())
            .await;
        let made = made.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(made.kind, "summary", "{at}");
        assert_eq!(all(e, "ud_totals").await, Vec::<Value>::new(), "{at}");
        assert!(e.last_refresh(&id("ud_totals")).await.unwrap().is_none());
        let done = e.refresh(&id("ud_totals")).await;
        let done = done.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(done.row_count, Some(2), "{at}");
        assert!(done.finished_at.is_some() && done.failed_at.is_none());
        assert_eq!(sorted(all(e, "ud_totals").await), want, "{at}");

        insert(&p, "ud_orders", json!({"total": "1", "customer_id": 2})).await;
        let more = vec![line("Ada", 2, "12.50"), line("Bo", 2, "5.00")];
        assert_eq!(sorted(all(e, "ud_best").await), more, "{at}");
        assert_eq!(sorted(all(e, "ud_totals").await), want, "{at}");
        // Another server refreshes it; twice does no harm.
        let other = p.server.as_ref().unwrap_or(e);
        for _ in 0..2 {
            other.refresh(&id("ud_totals")).await.unwrap();
        }
        assert_eq!(sorted(all(e, "ud_totals").await), more, "{at}");

        // Both are only to read.
        for name in ["ud_best", "ud_totals"] {
            let m = model(e, name).await;
            let pool = e.pool();
            refused!(
                m.insert(&row(json!({"name": "x"})), pool).await,
                ReadOnly,
                at
            );
            refused!(m.insert_many(&[], pool).await, ReadOnly, at);
            refused!(m.objects().delete(pool).await, ReadOnly, at);
            refused!(m.restore(1_i64, pool).await, ReadOnly, at);
            refused!(m.force_delete(1_i64, pool).await, ReadOnly, at);
            refused!(
                m.objects().update(&row(json!({"name": "x"})), pool).await,
                ReadOnly,
                at
            );
            e.check(&id(name))
                .await
                .unwrap_or_else(|x| panic!("{at}: {x}"));
        }
        refused!(e.refresh(&id("ud_best")).await, InvalidSpec, at);
        refused!(e.refresh(&id("ud_orders")).await, InvalidSpec, at);

        e.drop_table(&id("ud_best"), DataLoss::Refuse)
            .await
            .unwrap();
        refused!(
            e.drop_table(&id("ud_totals"), DataLoss::Refuse).await,
            WouldLoseData,
            at
        );
        e.drop_table(&id("ud_totals"), DataLoss::Allow)
            .await
            .unwrap();
        let left = DynRefresh::objects().fetch(e.pool()).await.unwrap();
        assert!(left.is_empty(), "{at}: {left:?}");
        // Now nothing reads the orders.
        e.drop_table(&id("ud_orders"), DataLoss::Allow)
            .await
            .unwrap();
    }
}

/// Plain rows, a formula, a filter, an order with a limit, a left join and
/// groups that must match: each reads back in its own type.
#[tokio::test]
async fn a_view_holds_every_part_of_a_query() {
    let _g = live_lock().lock().await;
    for p in places("a_view_holds_every_part_of_a_query").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let rows = DynQuerySpec::new(id("ud_orders"))
            .join(customer().left())
            .show(id("id"), f("id"))
            .show(id("who"), f("coalesce(customer.name, 'nobody')"))
            .show(id("paid"), f("paid"))
            .show(id("qty"), f("qty"))
            .show(id("half"), f("round(total / 2, 2)"))
            .only(cond("total > 2.50 and paid = true"))
            .order_by(id("half"), true)
            .limit(2);
        let made = e
            .create_view(&id("ud_rows"), &rows, "", &DynReader::app())
            .await;
        made.unwrap_or_else(|x| panic!("{at}: {x}"));
        let m = model(e, "ud_rows").await;
        // It shows the key of its table, so one row can be read by it.
        assert!(m.pk().is_some(), "{at}");
        let got = m.objects().order_by_desc("half").fetch(e.pool()).await;
        let got: Vec<_> = got.unwrap().into_iter().map(|r| r.into_map()).collect();
        let want = json!([
            {"id": 1, "who": "Ada", "paid": true, "qty": 1, "half": "5.00"},
            {"id": 4, "who": "nobody", "paid": true, "qty": 1, "half": "3.50"}
        ]);
        assert_eq!(json!(got), want, "{at}");
        let one = m
            .objects()
            .filter("paid", true)
            .filter("half", Decimal::new(350, 2));
        assert_eq!(one.count(e.pool()).await.unwrap(), 1, "{at}");

        let groups = by_customer()
            .total(id("mean"), DynTotal::Avg, f("total"))
            .total(id("most"), DynTotal::Max, f("total"))
            .having(cond("orders > 1"));
        e.create_view(&id("ud_groups"), &groups, "", &DynReader::app())
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        let want =
            json!([{"name": "Ada", "orders": 2, "sold": "12.50", "mean": 6.25, "most": "10.00"}]);
        assert_eq!(json!(all(e, "ud_groups").await), want, "{at}");
    }
}

/// What a view or a summary table reads can be renamed, and cannot go.
#[tokio::test]
async fn what_a_query_reads_follows_or_stays() {
    let _g = live_lock().lock().await;
    for p in places("what_a_query_reads_follows_or_stays").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let (view, sum) = (id("ud_best"), id("ud_totals"));
        e.create_view(&view, &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        e.create_summary(&sum, &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        e.refresh(&sum).await.unwrap();
        let want = all(e, "ud_best").await;

        let ok = |x: Result<DynTable, DynModelError>| x.unwrap_or_else(|x| panic!("{at}: {x}"));
        let (orders, customers) = (id("ud_orders"), id("ud_customers"));
        ok(e.rename_column(&orders, &id("total"), &id("price")).await);
        ok(
            e.rename_column(&orders, &id("customer_id"), &id("buyer_id"))
                .await,
        );
        ok(e.rename_table(&customers, &id("ud_people")).await);
        ok(e.rename_table(&orders, &id("ud_buys")).await);
        let (orders, customers) = (id("ud_buys"), id("ud_people"));
        // A wider column is remade under the view.
        let old = e.get("ud_buys").await.unwrap().table_spec().unwrap();
        let mut wide = old.clone();
        wide.columns
            .iter_mut()
            .find(|c| c.name.as_str() == "qty")
            .unwrap()
            .ty = DynType::I64;
        ok(e.apply(&old, &wide, DataLoss::Refuse).await);
        ok(e.add_column(&orders, text("note", 10).nullable()).await);
        assert_eq!(all(e, "ud_best").await, want, "{at}");
        e.refresh(&sum)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(sorted(all(e, "ud_totals").await), sorted(want), "{at}");
        let spec = e.get("ud_best").await.unwrap().table_spec().unwrap();
        let q = spec.source.unwrap();
        assert_eq!(q.query().unwrap().from, orders, "{at}");
        assert_eq!(q.query().unwrap().joins[0].table, customers, "{at}");

        let col_gone = e.drop_column(&orders, &id("price"), DataLoss::Allow).await;
        let why = refused!(col_gone, StillUsed, at);
        assert!(
            why.contains("ud_best") || why.contains("ud_totals"),
            "{why}"
        );
        let gone = e.drop_table(&customers, DataLoss::Allow).await;
        let why = refused!(gone, StillUsed, at);
        assert!(
            why.contains("ud_best") && why.contains("ud_totals"),
            "{why}"
        );
        // Nothing reads this one.
        ok(e.drop_column(&orders, &id("note"), DataLoss::Allow).await);
        for name in [&view, &sum, &orders, &customers] {
            e.check(name).await.unwrap_or_else(|x| panic!("{at}: {x}"));
        }

        // The view and the summary table get other names and queries.
        ok(e.rename_table(&view, &id("ud_top")).await);
        assert_eq!(all(e, "ud_top").await.len(), 2, "{at}");
        assert!(e.get("ud_best").await.is_err(), "{at}");
        let few = DynQuerySpec::new(orders.clone()).count(id("n"));
        ok(e.change_query(&id("ud_top"), &few, &DynReader::app()).await);
        assert_eq!(json!(all(e, "ud_top").await), json!([{"n": 4}]), "{at}");
        ok(e.change_query(&sum, &few, &DynReader::app()).await);
        assert!(all(e, "ud_totals").await.is_empty(), "{at}");
        assert!(e.last_refresh(&sum).await.unwrap().is_none(), "{at}");
        e.refresh(&sum).await.unwrap();
        assert_eq!(json!(all(e, "ud_totals").await), json!([{"n": 4}]), "{at}");
        // The same columns: the old rows stay until the refresh.
        let less = few.clone().only(cond("price > 5"));
        ok(e.change_query(&sum, &less, &DynReader::app()).await);
        assert_eq!(json!(all(e, "ud_totals").await), json!([{"n": 4}]), "{at}");
        e.refresh(&sum).await.unwrap();
        assert_eq!(json!(all(e, "ud_totals").await), json!([{"n": 2}]), "{at}");

        // An index on a summary table is fine, another column is not.
        let index = DynIndex::new(id("ud_totals_n"), vec![id("n")]);
        ok(e.add_index(&sum, index).await);
        refused!(
            e.add_column(&sum, text("x", 5).nullable()).await,
            InvalidSpec,
            at
        );
        refused!(
            e.rename_column(&sum, &id("n"), &id("m")).await,
            InvalidSpec,
            at
        );
        refused!(
            e.change_query(&orders, &few, &DynReader::app()).await,
            InvalidSpec,
            at
        );
        let history = e.history("ud_totals", 50).await.unwrap();
        assert!(!history.is_empty(), "{at}");
    }
}

/// Queries that cannot work, or would tell a secret, are refused.
#[tokio::test]
async fn a_bad_query_is_refused() {
    let _g = live_lock().lock().await;
    for p in places("a_bad_query_is_refused").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        e.create_view(&id("ud_best"), &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        let orders = || DynQuerySpec::new(id("ud_orders"));
        let with = || orders().join(customer());
        for (why, q) in [
            ("no table", DynQuerySpec::new(id("ud_none")).count(id("n"))),
            ("a view", DynQuerySpec::new(id("ud_best")).count(id("n"))),
            ("no output", orders()),
            ("no column", orders().show(id("x"), f("none"))),
            ("no join", orders().show(id("x"), f("customer.name"))),
            ("no relation", {
                let j = DynJoin::new(id("c"), id("qty"), id("ud_customers"));
                orders().join(j).count(id("n"))
            }),
            ("another table", {
                let j = DynJoin::new(id("c"), id("customer_id"), id("ud_orders"));
                orders().join(j).count(id("n"))
            }),
            ("a secret", with().show(id("x"), f("customer.api_key"))),
            (
                "a secret filter",
                with().count(id("n")).only(cond("customer.api_key = 'a'")),
            ),
            (
                "two of a name",
                orders().show(id("x"), f("qty")).count(id("x")),
            ),
            ("no order", orders().show(id("x"), f("qty")).limit(3)),
            (
                "an unknown order",
                orders().show(id("x"), f("qty")).order_by(id("y"), false),
            ),
            (
                "a sum of texts",
                with().total(id("x"), DynTotal::Sum, f("customer.name")),
            ),
        ] {
            refused!(
                e.preview(&q, &DynReader::app()).await,
                InvalidSpec,
                format!("{at}, {why}")
            );
            let made = e
                .create_view(&id("ud_bad"), &q, "", &DynReader::app())
                .await;
            refused!(made, InvalidSpec, format!("{at}, {why}"));
            assert!(e.get("ud_bad").await.is_err(), "{at}, {why}");
        }
        let taken = orders().show(id("id"), f("qty"));
        refused!(
            e.create_summary(&id("ud_bad"), &taken, "", &DynReader::app())
                .await,
            InvalidSpec,
            at
        );
        refused!(
            e.create_view(&id("ud_orders"), &by_customer(), "", &DynReader::app())
                .await,
            Exists,
            at
        );
        // Its rows come and go, so nothing points to it.
        let points = table(
            "ud_points",
            vec![col("b", DynType::I64)
                .nullable()
                .references(id("ud_best"), DynOnDelete::Cascade)],
        );
        refused!(e.create(&points, "").await, InvalidSpec, at);
    }
}

/// Refreshes of one summary table at the same time do not mix their rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refreshes_at_once_do_not_mix() {
    let _g = live_lock().lock().await;
    for p in places("refreshes_at_once_do_not_mix").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let sum = id("ud_totals");
        let q = DynQuerySpec::new(id("ud_orders"))
            .show(id("nr"), f("id"))
            .show(id("total"), f("total"));
        e.create_summary(&sum, &q, "", &DynReader::app())
            .await
            .unwrap();
        for round in 0..5 {
            let other = p.server.as_ref().unwrap_or(e);
            let on = |e: &TableEditor| {
                let pool = e.pool().clone();
                tokio::spawn(async move { refresh_summary("ud_totals", &pool).await })
            };
            for r in [on(e), on(other), on(e), on(other)] {
                let done = r.await.unwrap();
                done.unwrap_or_else(|x| panic!("{at}, round {round}: {x}"));
            }
            let rows = all(e, "ud_totals").await;
            assert_eq!(rows.len(), 4, "{at}, round {round}: {rows:?}");
        }
        let notes = DynRefresh::objects().fetch(e.pool()).await.unwrap();
        assert_eq!(notes.len(), 1, "{at}");
    }
}

/// A refresh that fails leaves the old rows, says so, and works again later.
#[tokio::test]
async fn a_failed_refresh_keeps_the_old_rows() {
    let _g = live_lock().lock().await;
    for p in places("a_failed_refresh_keeps_the_old_rows").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let sum = id("ud_totals");
        // The sum of two fits no 64 bits: the database stops half way.
        let big = vec![col("n", DynType::I64)];
        e.create(&table("ud_big", big), "").await.unwrap();
        insert(&p, "ud_big", json!({"n": 1})).await;
        let q = DynQuerySpec::new(id("ud_big")).show(id("twice"), f("n * 2"));
        e.create_summary(&sum, &q, "", &DynReader::app())
            .await
            .unwrap();
        e.refresh(&sum).await.unwrap();
        let was = e.last_refresh(&sum).await.unwrap().unwrap();

        // Someone takes the column away behind our back.
        let quoted = |s: &str| p.ddl.dialect().quote_ident(s);
        let t = quoted("ud_big");
        let rename = |a: &str, b: &str| {
            format!(
                "ALTER TABLE {t} RENAME COLUMN {} TO {}",
                quoted(a),
                quoted(b)
            )
        };
        raw(&rename("n", "m"), &p.ddl).await;
        let failed = e.refresh(&sum).await;
        assert!(failed.is_err(), "{at}");
        assert_eq!(
            json!(all(e, "ud_totals").await),
            json!([{"twice": 2}]),
            "{at}"
        );
        let note = e.last_refresh(&sum).await.unwrap().unwrap();
        assert!(note.failed_at.is_some(), "{at}: {note:?}");
        assert!(note.error.is_some_and(|e| !e.is_empty()), "{at}");
        assert_eq!(note.finished_at, was.finished_at, "{at}");
        assert_eq!(note.row_count, Some(1), "{at}");

        raw(&rename("m", "n"), &p.ddl).await;
        insert(&p, "ud_big", json!({"n": 2})).await;
        let done = e.refresh(&sum).await;
        let done = done.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(
            (done.row_count, done.failed_at, done.error),
            (Some(2), None, None)
        );

        // An error after the DELETE takes the DELETE back too.
        insert(&p, "ud_big", json!({"n": i64::MAX})).await;
        let failed = e.refresh(&sum).await;
        // SQLite makes a float of it instead.
        if e.pool().dialect().kind() != DialectKind::Sqlite {
            assert!(failed.is_err(), "{at}");
            assert_eq!(all(e, "ud_totals").await.len(), 2, "{at}");
        }
    }
}

/// A refresh that takes too long stops, says so and keeps the old rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_refresh_ends() {
    let _g = live_lock().lock().await;
    for p in places("a_slow_refresh_ends").await {
        let (e, at) = (&p.editor, p.label);
        // SQLite has one writer, so nothing can hold the row meanwhile.
        if e.pool().dialect().kind() == DialectKind::Sqlite {
            continue;
        }
        shop(&p).await;
        let sum = id("ud_totals");
        e.create_summary(&sum, &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        e.refresh(&sum).await.unwrap();
        let (free, held) = oneshot::channel::<()>();
        let (has, had) = oneshot::channel::<()>();
        let pool = e.pool().clone();
        let other = tokio::spawn(async move {
            let on = pool.clone();
            let block = rustango::sql::atomic(&pool, move |_tx| {
                Box::pin(async move {
                    let row = DynTable::objects().where_(DynTable::name.eq("ud_totals".to_owned()));
                    row.select_for_update().fetch(&on).await?;
                    has.send(()).unwrap();
                    let _ = held.await;
                    Ok::<_, rustango::sql::ExecError>(())
                })
            });
            block.await.unwrap();
        });
        had.await.unwrap();
        let limit = Duration::from_millis(500);
        let slow = refresh::refresh_within(limit, "ud_totals", e.pool(), refresh::Shown::All).await;
        refused!(slow, TooSlow, at);
        free.send(()).unwrap();
        other.await.unwrap();
        let note = e.last_refresh(&sum).await.unwrap().unwrap();
        assert!(note.failed_at.is_some() && note.error.is_some(), "{at}");
        assert_eq!(all(e, "ud_totals").await.len(), 2, "{at}");
        e.refresh(&sum)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
    }
}

/// A crash between a rename and its views is finished or taken back: MySQL
/// commits each of them by itself.
#[tokio::test]
async fn views_are_made_again_after_a_crash() {
    let _g = live_lock().lock().await;
    for p in places("views_are_made_again_after_a_crash").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let orders = id("ud_orders");
        e.create_view(&id("ud_best"), &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        let want = all(e, "ud_best").await;
        let (from, to) = (id("total"), id("price"));
        let old = e.get("ud_orders").await.unwrap().table_spec().unwrap();
        let mut new = old.clone();
        new.columns[2].name = to.clone();
        for undo in [false, true] {
            // The column has its new name, and nobody told the view.
            if e.pool().dialect().kind() == DialectKind::Mysql {
                let q = |s: &str| p.ddl.dialect().quote_ident(s);
                let sql = format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {}",
                    q("ud_orders"),
                    q("total"),
                    q("price")
                );
                raw(&sql, &p.ddl).await;
            }
            let steps = vec![DynStep::RenameColumn {
                from: from.clone(),
                to: to.clone(),
            }];
            crash(e, "ud_orders", Some(&old), Some(&new), steps).await;
            let view = e.drop_column(&orders, &id("qty"), DataLoss::Allow).await;
            refused!(view, HalfDone, at);
            let done = match undo {
                true => e.undo(&orders).await,
                false => e.resume(&orders).await,
            };
            let done = done.unwrap_or_else(|x| panic!("{at}, undo {undo}: {x}"));
            let spec = if undo { &old } else { &new };
            assert_eq!(&done.table_spec().unwrap(), spec, "{at}, undo {undo}");
            assert_eq!(all(e, "ud_best").await, want, "{at}, undo {undo}");
            e.check(&id("ud_best")).await.unwrap();
            if !undo {
                e.rename_column(&orders, &to, &from).await.unwrap();
            }
        }
    }
}

/// A view may read a summary table, which then keeps the columns it reads.
#[tokio::test]
async fn a_view_reads_a_summary_table() {
    let _g = live_lock().lock().await;
    for p in places("a_view_reads_a_summary_table").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let (sum, view) = (id("ud_totals"), id("ud_rich"));
        e.create_summary(&sum, &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        e.refresh(&sum).await.unwrap();
        let rich = DynQuerySpec::new(sum.clone())
            .show(id("name"), f("name"))
            .only(cond("sold > 5"));
        e.create_view(&view, &rich, "", &DynReader::app())
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(json!(all(e, "ud_rich").await), json!([{"name": "Ada"}]));
        let few = DynQuerySpec::new(id("ud_orders")).count(id("n"));
        let why = refused!(
            e.change_query(&sum, &few, &DynReader::app()).await,
            StillUsed,
            at
        );
        assert!(why.contains("ud_rich"), "{at}: {why}");
        // One more column is fine: the view is made again over the new table.
        let more = by_customer().total(id("most"), DynTotal::Max, f("total"));
        e.change_query(&sum, &more, &DynReader::app())
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert!(all(e, "ud_rich").await.is_empty(), "{at}");
        e.refresh(&sum).await.unwrap();
        assert_eq!(all(e, "ud_rich").await.len(), 1, "{at}");
        refused!(e.drop_table(&sum, DataLoss::Allow).await, StillUsed, at);
        // A secret mark would leave the view with a secret.
        let old = e.get("ud_orders").await.unwrap().table_spec().unwrap();
        let mut hidden = old.clone();
        hidden.columns[2].secret = true;
        let marked = e.apply(&old, &hidden, DataLoss::Allow).await;
        assert!(marked.is_err(), "{at}");
    }
}

/// Another question makes the notes about the old rows wrong, but not the wish
/// to follow each import.
#[tokio::test]
async fn a_new_question_keeps_when_to_refresh() {
    let _g = live_lock().lock().await;
    for p in places("a_new_question_keeps_when_to_refresh").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let sum = id("ud_totals");
        let app = DynReader::app();
        let few = DynQuerySpec::new(id("ud_orders")).count(id("n"));
        e.create_summary(&sum, &few, "", &app).await.unwrap();
        e.refresh(&sum).await.unwrap();
        let wish = DynRefresh::objects().update().set("after_import", true);
        assert_eq!(wish.execute(e.pool()).await.unwrap(), 1, "{at}");
        // The same columns, and other ones.
        let same = few.clone().only(cond("total > 5"));
        for (q, rows) in [(&same, 1), (&by_customer(), 2)] {
            e.change_query(&sum, q, &app)
                .await
                .unwrap_or_else(|x| panic!("{at}: {x}"));
            assert!(e.last_refresh(&sum).await.unwrap().is_none(), "{at}");
            let notes = DynRefresh::objects().fetch(e.pool()).await.unwrap();
            assert!(notes.len() == 1 && notes[0].after_import, "{at}: {notes:?}");
            assert!(notes[0].row_count.is_none(), "{at}: {notes:?}");
            let done = e.refresh(&sum).await.unwrap();
            assert_eq!((done.row_count, done.after_import), (Some(rows), true));
        }
        e.drop_table(&sum, DataLoss::Allow).await.unwrap();
        let left = DynRefresh::objects().fetch(e.pool()).await.unwrap();
        assert!(left.is_empty(), "{at}: {left:?}");
    }
}

/// Over HTTP both are only to read; a view without a key is not there.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[tokio::test]
async fn rest_reads_views_and_summary_tables() {
    use axum::http::Request;
    let _g = live_lock().lock().await;
    for p in places("rest_reads_views_and_summary_tables").await {
        shop(&p).await;
        let (e, at) = (&p.editor, p.label);
        let rows = DynQuerySpec::new(id("ud_orders"))
            .show(id("id"), f("id"))
            .show(id("total"), f("total"));
        e.create_view(&id("ud_rows"), &rows, "", &DynReader::app())
            .await
            .unwrap();
        e.create_view(&id("ud_best"), &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        e.create_summary(&id("ud_totals"), &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        e.refresh(&id("ud_totals")).await.unwrap();
        let public = |v: crate::DynView| Ok(v.public_reads());
        let specs = crate::DynSpecs::new::<DynTable>("ud_").unwrap();
        let specs = specs.view(public);
        let app = crate::DynRouter::new(specs).access(crate::DynAccess::Public);
        let app = app.router("/api", e.pool().clone());
        let send = async |method: &str, uri: &str| {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"total": "1", "name": "x"}"#))
                .unwrap();
            let res = tower::ServiceExt::oneshot(app.clone(), req).await;
            res.unwrap().status().as_u16()
        };
        for uri in ["/api/ud_rows", "/api/ud_rows/1", "/api/ud_totals"] {
            assert_eq!(send("GET", uri).await, 200, "{at}: {uri}");
        }
        assert_eq!(send("GET", "/api/ud_best").await, 404, "{at}");
        // A plain table has the route, and asks who is there.
        assert_eq!(send("POST", "/api/ud_orders").await, 401, "{at}");
        for (method, uri) in [
            ("POST", "/api/ud_rows"),
            ("DELETE", "/api/ud_rows/1"),
            ("PATCH", "/api/ud_totals/1"),
        ] {
            assert_eq!(send(method, uri).await, 405, "{at}: {method} {uri}");
        }
    }
}

/// `length`, `ceil`, `floor`, `greatest` and `least` are the same everywhere,
/// also with nothing in them.
#[tokio::test]
async fn whole_numbers_and_the_largest_are_the_same_everywhere() {
    let _g = live_lock().lock().await;
    for p in places("whole_numbers_and_the_largest_are_the_same_everywhere").await {
        let (e, at) = (&p.editor, p.label);
        let mut spec = table(
            "ud_calc",
            vec![
                text("t", 20).nullable(),
                col("d", DynType::Decimal).decimal(10, 2).nullable(),
                col("x", DynType::F64).nullable(),
                col("n", DynType::I32).nullable(),
                col("a", DynType::Date).nullable(),
                col("b", DynType::Date).nullable(),
            ],
        );
        for (name, formula) in [
            ("len", "length(t)"),
            ("up", "ceil(d)"),
            ("down", "floor(d)"),
            ("fup", "ceil(x)"),
            ("fdown", "floor(x)"),
            ("most", "greatest(d, n)"),
            ("fewest", "least(d, n, 3)"),
            ("last", "greatest(a, b)"),
            ("first", "least(a, b)"),
        ] {
            spec = spec
                .calculated(id(name), f(formula))
                .unwrap_or_else(|x| panic!("{at}: {name}: {x}"));
        }
        e.create(&spec, "")
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        for (t, d, x, n) in [
            ("üñ漢", "-1.20", -1.5, 2),
            ("", "2.00", 2.0, -7),
            ("ab ", "2.01", 0.25, 9),
        ] {
            let r = json!({"t": t, "d": d, "x": x, "n": n, "a": "2026-01-02", "b": "2025-12-31"});
            insert(&p, "ud_calc", r).await;
        }
        // One empty value each.
        insert(&p, "ud_calc", json!({"n": 1, "a": "2026-01-02"})).await;
        let of = |r: &Value, names: &[&str]| -> Vec<Value> {
            names.iter().map(|n| r[*n].clone()).collect()
        };
        let number = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse().ok());
        let got = all(e, "ud_calc").await;
        let lens: Vec<_> = got.iter().map(|r| r["len"].clone()).collect();
        assert_eq!(json!(lens), json!([3, 0, 3, null]), "{at}");
        let names = ["up", "down", "fup", "fdown", "most", "fewest"];
        let want = [
            [-1.0, -2.0, -1.0, -2.0, 2.0, -1.2],
            [2.0, 2.0, 2.0, 2.0, 2.0, -7.0],
            [3.0, 2.0, 1.0, 0.0, 9.0, 2.01],
        ];
        for (r, want) in got.iter().zip(want) {
            let have: Vec<_> = of(r, &names).iter().map(number).collect();
            assert_eq!(have, want.map(Some), "{at}: {r}");
            assert_eq!(
                (&r["last"], &r["first"]),
                (&json!("2026-01-02"), &json!("2025-12-31"))
            );
        }
        for n in names.iter().chain(&["last", "first"]) {
            assert_eq!(got[3][*n], Value::Null, "{at}: {n}");
        }
    }
}

/// A formula changed outside is seen by the check and by the next change, and
/// `set_formula` puts ours back.
#[tokio::test]
async fn a_formula_changed_by_hand_is_seen() {
    let _g = live_lock().lock().await;
    for p in places("a_formula_changed_by_hand_is_seen").await {
        let (e, at) = (&p.editor, p.label);
        let t = id("ud_calc");
        let spec = table("ud_calc", vec![col("n", DynType::I32)])
            .calculated(id("twice"), f("n * 2"))
            .unwrap();
        e.create(&spec, "").await.unwrap();
        insert(&p, "ud_calc", json!({"n": 5})).await;
        e.check(&t).await.unwrap_or_else(|x| panic!("{at}: {x}"));

        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let (on, twice) = (q("ud_calc"), q("twice"));
        let kind = e.pool().dialect().kind();
        if kind == DialectKind::Sqlite {
            // It cannot add a stored column, so the note changes instead.
            let mut note = e.get("ud_calc").await.unwrap().formulas.unwrap();
            note["of"]["twice"] = json!("\"n\" * 3");
            DynTable::objects()
                .where_(DynTable::name.eq("ud_calc".to_owned()))
                .update()
                .set("formulas", Some(note))
                .execute(e.pool())
                .await
                .unwrap();
        } else {
            raw(&format!("ALTER TABLE {on} DROP COLUMN {twice}"), &p.ddl).await;
            let ty = if kind == DialectKind::Postgres {
                "bigint"
            } else {
                "BIGINT"
            };
            let add = format!(
                "ALTER TABLE {on} ADD COLUMN {twice} {ty} GENERATED ALWAYS AS ({} * 3) STORED",
                q("n")
            );
            raw(&add, &p.ddl).await;
        }
        let why = refused!(e.check(&t).await, Drifted, at);
        assert!(why.contains("twice"), "{at}: {why}");
        let more = text("note", 5).nullable();
        refused!(e.add_column(&t, more.clone()).await, Drifted, at);

        let fixed = e.set_formula(&t, &id("twice"), f("n * 2")).await;
        fixed.unwrap_or_else(|x| panic!("{at}: {x}"));
        e.check(&t).await.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(all(e, "ud_calc").await[0]["twice"], json!(10), "{at}");
        e.add_column(&t, more).await.unwrap();
    }
}

/// A query survives its JSON, and reads the same after it.
#[test]
fn a_query_is_data() {
    let q = by_customer()
        .only(cond("total > 1"))
        .having(cond("orders > 1"))
        .limit(3);
    let text = serde_json::to_string(&q).unwrap();
    assert_eq!(serde_json::from_str::<DynQuerySpec>(&text).unwrap(), q);
    // A misspelt part is an error, not ignored.
    let wrong = r#"{"from": "ud_a", "outputs": [], "wher": null}"#;
    assert!(serde_json::from_str::<DynQuerySpec>(wrong).is_err());
}

/// The ready job fills the table over a queue in the database.
#[cfg(feature = "jobs")]
#[tokio::test]
async fn the_job_refreshes() {
    use rustango::jobs::{
        DatabaseJobQueue, Job as _, JobQueue as _, JobRegistry as _, JobSink as _,
    };
    let _g = live_lock().lock().await;
    let job = RefreshSummary::new("ud_totals");
    assert!(job.run().await.is_err(), "it needs a database");
    for p in places("the_job_refreshes").await {
        shop(&p).await;
        let (e, at, sum) = (&p.editor, p.label, id("ud_totals"));
        e.create_summary(&sum, &by_customer(), "", &DynReader::app())
            .await
            .unwrap();
        DatabaseJobQueue::ensure_table(&p.ddl).await.unwrap();
        let queue = DatabaseJobQueue::with_workers(e.pool().clone(), 2)
            .poll_interval(Duration::from_millis(50));
        queue.register::<RefreshSummary>().await;
        queue.start().await;
        // The same job twice, as after a crash.
        for _ in 0..2 {
            queue.dispatch(&job).await.unwrap();
        }
        let mut done = None;
        for _ in 0..200 {
            done = e.last_refresh(&sum).await.unwrap();
            if done.as_ref().is_some_and(|d| d.finished_at.is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        queue.shutdown().await;
        let done = done.unwrap_or_else(|| panic!("{at}: it never ran"));
        assert_eq!(done.row_count, Some(2), "{at}: {done:?}");
        assert_eq!(all(e, "ud_totals").await.len(), 2, "{at}");
    }
}
