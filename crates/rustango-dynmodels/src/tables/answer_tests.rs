//! What an answer may show, how long it may take, and what it gives way to.

#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::{DynAccess, DynRouter, DynSpecs};
#[cfg(any(feature = "admin", feature = "tenancy"))]
use axum::body;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use axum::body::Body;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use axum::http::Request;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

use rustango::core::Column as _;
use rustango::sql::{raw_query_pool, DialectKind, FetcherPool as _, Pool};
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};

use super::tests::{col, crash, f, id, model, places, raw, refused, row, table, text, Place};
use super::*;
use crate::{DynCondition, DynJoin, DynOnDelete, DynStep, DynTotal, DynType};

fn app() -> DynReader {
    DynReader::app()
}

fn cond(s: &str) -> DynCondition {
    DynCondition::parse(s).unwrap()
}

async fn insert(p: &Place, name: &str, values: Value) -> i64 {
    let saved = model(&p.editor, name).await;
    let saved = saved.insert(&row(values), p.editor.pool()).await;
    let saved = saved.unwrap_or_else(|x| panic!("{}: {x}", p.label));
    saved.get("id").unwrap().as_i64().unwrap()
}

fn rows_of(rows: Vec<DynRow>) -> Vec<Value> {
    let bare = |r: DynRow| {
        let mut r = r.into_map();
        r.remove("id");
        Value::Object(r)
    };
    let mut rows: Vec<Value> = rows.into_iter().map(bare).collect();
    rows.sort_by_key(ToString::to_string);
    rows
}

async fn all(e: &TableEditor, name: &str) -> Vec<Value> {
    let rows = model(e, name).await.objects().fetch(e.pool()).await;
    rows_of(rows.unwrap_or_else(|x| panic!("{name}: {x}")))
}

/// The answer of `q` as a preview, a view and a summary table give it.
async fn thrice(p: &Place, q: &DynQuerySpec) -> Vec<Value> {
    let (e, at) = (&p.editor, p.label);
    let seen = e.preview(q, &app()).await;
    let seen = rows_of(seen.unwrap_or_else(|x| panic!("{at}: {x}")).rows);
    let (view, sum) = (id("ud_v"), id("ud_s"));
    let made = e.create_view(&view, q, "", &app()).await;
    made.unwrap_or_else(|x| panic!("{at}: {x}"));
    let made = e.create_summary(&sum, q, "", &app()).await;
    made.unwrap_or_else(|x| panic!("{at}: {x}"));
    let done = e.refresh(&sum).await;
    done.unwrap_or_else(|x| panic!("{at}: {x}"));
    assert_eq!(all(e, "ud_v").await, seen, "{at}: the view");
    assert_eq!(all(e, "ud_s").await, seen, "{at}: the summary table");
    for name in [view, sum] {
        e.drop_table(&name, DataLoss::Allow).await.unwrap();
    }
    seen
}

/// A total of a time and a date reads as they are stored.
#[tokio::test]
async fn a_total_keeps_the_microseconds_of_a_time() {
    let _g = live_lock().lock().await;
    for p in places("a_total_keeps_the_microseconds_of_a_time").await {
        let cols = vec![col("clock", DynType::Time), col("day", DynType::Date)];
        p.editor.create(&table("ud_run", cols), "").await.unwrap();
        let one = json!({"clock": "10:00:00.123456", "day": "2024-01-06"});
        insert(&p, "ud_run", one.clone()).await;
        let q = DynQuerySpec::new(id("ud_run"))
            .total(id("clock"), DynTotal::Max, f("clock"))
            .total(id("day"), DynTotal::Min, f("day"));
        assert_eq!(thrice(&p, &q).await, [one], "{}", p.label);
    }
}

/// Deleted rows are not counted, not joined and not shown, unless the query
/// asks for them; a table marks them in its spec.
#[tokio::test]
async fn an_answer_leaves_deleted_rows_out() {
    let _g = live_lock().lock().await;
    for p in places("an_answer_leaves_deleted_rows_out").await {
        let (e, at) = (&p.editor, p.label);
        let mark = || col("deleted_at", DynType::DateTime).nullable();
        let people = table("ud_people", vec![text("name", 20), mark()]);
        e.create(&people.soft_delete(id("deleted_at")), "")
            .await
            .unwrap();
        let to = col("person_id", DynType::I64)
            .nullable()
            .references(id("ud_people"), DynOnDelete::Restrict);
        let buys = table("ud_buys", vec![to, col("n", DynType::I32), mark()]);
        e.create(&buys, "").await.unwrap();
        let ada = insert(&p, "ud_people", json!({"name": "Ada"})).await;
        let bo = insert(&p, "ud_people", json!({"name": "Bo"})).await;
        for (who, n) in [(ada, 1), (ada, 2), (bo, 4)] {
            insert(&p, "ud_buys", json!({"person_id": who, "n": n})).await;
        }
        let who = || DynJoin::new(id("who"), id("person_id"), id("ud_people"));
        let sold = |j: DynJoin| {
            DynQuerySpec::new(id("ud_buys"))
                .join(j)
                .show(id("name"), f("who.name"))
                .total(id("sold"), DynTotal::Sum, f("n"))
        };
        let line = |n: Value, s: i64| json!({"name": n, "sold": s});
        let view = id("ud_sold");
        e.create_view(&view, &sold(who()), "", &app())
            .await
            .unwrap();
        // The mark comes later here: the view of the table is made again.
        let spec = e.get("ud_buys").await.unwrap().table_spec().unwrap();
        let marked = spec.clone().soft_delete(id("deleted_at"));
        let plan = plan(&spec, &marked).unwrap();
        assert_eq!(plan.steps, [DynStep::ChangeSoftDelete]);
        e.apply(&spec, &marked, DataLoss::Refuse)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));

        // A delete only marks the row.
        for (name, key) in [("ud_buys", 2), ("ud_people", bo)] {
            let gone = model(e, name).await;
            assert!(gone.delete(key, e.pool()).await.unwrap(), "{at}");
            assert!(gone.get(key, e.pool()).await.unwrap().is_none(), "{at}");
        }
        let one = vec![line(json!("Ada"), 1)];
        assert_eq!(all(e, "ud_sold").await, one, "{at}");
        assert_eq!(thrice(&p, &sold(who())).await, one, "{at}");
        // The buy stays with an outer join, and does not tell the name.
        let left = vec![line(json!("Ada"), 1), line(Value::Null, 4)];
        assert_eq!(thrice(&p, &sold(who().left())).await, left, "{at}");
        let both = vec![line(json!("Ada"), 1), line(json!("Bo"), 4)];
        assert_eq!(thrice(&p, &sold(who().with_deleted())).await, both, "{at}");
        let every = vec![line(json!("Ada"), 3), line(json!("Bo"), 4)];
        let q = sold(who().with_deleted()).with_deleted();
        assert_eq!(thrice(&p, &q).await, every, "{at}");
        let q = DynQuerySpec::new(id("ud_buys")).count(id("n"));
        assert_eq!(thrice(&p, &q).await, [json!({"n": 2})], "{at}");
        let few = q.only(cond("n > 1"));
        assert_eq!(thrice(&p, &few).await, [json!({"n": 1})], "{at}");

        // The mark follows a new name, and keeps its column.
        let (from, to) = (id("deleted_at"), id("gone_at"));
        let renamed = e.rename_column(&id("ud_buys"), &from, &to).await;
        renamed.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(all(e, "ud_sold").await, one, "{at}");
        let drop = e.drop_column(&id("ud_buys"), &to, DataLoss::Allow).await;
        refused!(drop, StillUsed, at);
        let old = e.get("ud_buys").await.unwrap().table_spec().unwrap();
        let bad = old.clone().soft_delete(id("n"));
        refused!(e.apply(&old, &bad, DataLoss::Refuse).await, InvalidSpec, at);
    }
}

/// An output may have the name of another column: order, limit and `having`
/// still mean the output.
#[tokio::test]
async fn an_output_may_take_the_name_of_a_column() {
    let _g = live_lock().lock().await;
    for p in places("an_output_may_take_the_name_of_a_column").await {
        let (e, at) = (&p.editor, p.label);
        let n = |c| col(c, DynType::I64);
        let spec = table("ud_t", vec![n("a"), n("b"), n("c")]);
        e.create(&spec, "").await.unwrap();
        for (a, b, c) in [(1, 9, 5), (2, 8, 5), (3, 7, 6)] {
            insert(&p, "ud_t", json!({"a": a, "b": b, "c": c})).await;
        }
        let from = || DynQuerySpec::new(id("ud_t"));
        // `a` shows b: the smallest is 7.
        let q = from().show(id("a"), f("b")).show(id("b"), f("a"));
        let q = q.order_by(id("a"), false).limit(1);
        let want = [json!({"a": 7, "b": 3})];
        assert_eq!(thrice(&p, &q).await, want, "{at}");
        // Groups of c, called a, with their own totals called c and b.
        let groups = from()
            .show(id("a"), f("c + 1"))
            .total(id("c"), DynTotal::Sum, f("a"))
            .total(id("b"), DynTotal::Max, f("b"));
        let q = groups.clone().having(cond("a > 6"));
        let want = [json!({"a": 7, "c": 3, "b": 7})];
        assert_eq!(thrice(&p, &q).await, want, "{at}");
        let q = groups.clone().having(cond("b > 7 and c = 3 and a < 7"));
        let want = [json!({"a": 6, "c": 3, "b": 9})];
        assert_eq!(thrice(&p, &q).await, want, "{at}");
        let q = groups.order_by(id("b"), true).limit(1);
        assert_eq!(thrice(&p, &q).await, want, "{at}");
    }
}

/// Too much to ask is refused before the database sees it.
#[tokio::test]
async fn a_query_has_a_size() {
    let _g = live_lock().lock().await;
    let p = places("a_query_has_a_size").await.swap_remove(0);
    let (e, at) = (&p.editor, p.label);
    let spec = table("ud_t", vec![text("a", 20), col("day", DynType::Date)]);
    e.create(&spec, "").await.unwrap();
    let from = || DynQuerySpec::new(id("ud_t"));
    let wide = (0..51).fold(from(), |q, i| q.show(id(&format!("c{i}")), f("a")));
    let twice = from().show(id("a"), f("a"));
    let twice = twice.order_by(id("a"), true).order_by(id("a"), false);
    let grown = (0..400).fold(from().show(id("a"), f("a")), |q, _| {
        q.only(cond(
            "concat(a, a, a, a, a, a, a, a) != 'a text that takes room'",
        ))
    });
    for (q, why) in [
        (wide, "more than 50 columns"),
        (twice, "twice"),
        (grown, "too long"),
    ] {
        let said = refused!(e.preview(&q, &app()).await, InvalidSpec, at);
        assert!(said.contains(why), "{said}");
        refused!(
            e.create_view(&id("ud_v"), &q, "", &app()).await,
            InvalidSpec,
            at
        );
        refused!(
            e.create_summary(&id("ud_s"), &q, "", &app()).await,
            InvalidSpec,
            at
        );
    }
}

/// How many statements over `ud_slow` the server runs now, not counting this.
async fn running(pool: &Pool) -> i64 {
    let sql = match pool.dialect().kind() {
        DialectKind::Postgres => {
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
             AND pid <> pg_backend_pid() AND query LIKE '%ud_slow%'"
        }
        DialectKind::Mysql => {
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.PROCESSLIST \
             WHERE COMMAND = 'Query' AND ID <> CONNECTION_ID() AND INFO LIKE '%ud_slow%'"
        }
        // The write lock tells it.
        _ => return 0,
    };
    let rows: Vec<(i64,)> = raw_query_pool(sql, Vec::new(), pool).await.unwrap();
    rows[0].0
}

/// Wait until nothing slow runs, at most `most`.
async fn ended(pool: &Pool, most: Duration, what: &str) {
    let start = Instant::now();
    while running(pool).await > 0 {
        assert!(start.elapsed() < most, "{what}: it still runs");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The database itself stops a slow preview and a slow refresh, also when the
/// caller is gone; the old rows stay and the next one works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_answer_ends_on_the_server() {
    let _g = live_lock().lock().await;
    for p in places("a_slow_answer_ends_on_the_server").await {
        let (e, at) = (&p.editor, p.label);
        let spec = table("ud_slow", vec![text("a", 200), col("n", DynType::I64)]);
        e.create(&spec, "").await.unwrap();
        insert(&p, "ud_slow", json!({"a": "ab".repeat(100), "n": 1})).await;
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        for _ in 0..17 {
            let (t, a, n) = (q("ud_slow"), q("a"), q("n"));
            let more = format!("INSERT INTO {t} ({a}, {n}) SELECT {a}, {n} FROM {t}");
            raw(&more, &p.ddl).await;
        }
        // Each step makes the text of a row `times` as long, and forgets it.
        let grown = |times: usize| {
            let (a, b) = ("a".repeat(times), "b".repeat(times));
            let more = |x, _| format!("replace(replace({x}, 'a', '{b}'), 'b', '{a}')");
            let long = f(&format!("length({})", (0..2).fold("a".to_owned(), more)));
            DynQuerySpec::new(id("ud_slow")).total(id("most"), DynTotal::Sum, long)
        };
        let slow = grown(10);
        let quick = DynQuerySpec::new(id("ud_slow")).total(id("most"), DynTotal::Sum, f("n"));
        let sum = id("ud_sum");
        e.create_summary(&sum, &quick, "", &app()).await.unwrap();
        e.refresh(&sum).await.unwrap();
        let mut row = e.get("ud_sum").await.unwrap();
        let mut spec = row.table_spec().unwrap();
        spec.source = Some(DynSource::Summary(slow.clone()));
        row.spec = change::json(&spec);
        row.save(e.pool()).await.unwrap();

        let limit = Duration::from_millis(300);
        let soon = Duration::from_secs(2);
        // The client itself gives up only 5 seconds after the limit.
        let quickly = |start: Instant, what: &str| {
            let took = start.elapsed();
            assert!(took < Duration::from_secs(4), "{at}, {what}: {took:?}");
        };
        let start = Instant::now();
        let seen = e.preview_within(limit, &slow, &app()).await;
        refused!(seen, TooSlow, at);
        quickly(start, "preview");
        ended(&p.ddl, soon, at).await;
        let start = Instant::now();
        let done = refresh::refresh_within(limit, "ud_sum", e.pool(), refresh::Shown::All).await;
        refused!(done, TooSlow, at);
        quickly(start, "refresh");
        ended(&p.ddl, soon, at).await;
        assert_eq!(all(e, "ud_sum").await, [json!({"most": 131072})], "{at}");

        // A page reads the rows of a view in one go, under the same limit.
        #[cfg(feature = "console")]
        {
            let view = e.create_view(&id("ud_slow_view"), &slow, "", &app()).await;
            view.unwrap_or_else(|x| panic!("{at}: {x}"));
            let rows = model(e, "ud_slow_view").await.objects();
            let start = Instant::now();
            let file = crate::CsvExport::new().parts(rows).unwrap();
            let read = file.at_most(10, limit).next(e.pool()).await;
            refused!(read, TooSlow, at);
            quickly(start, "export");
            ended(&p.ddl, soon, at).await;
        }

        // The caller goes away before the limit.
        let gone = Duration::from_millis(100);
        let limit = Duration::from_secs(1);
        let left = refresh::refresh_within(limit, "ud_sum", e.pool(), refresh::Shown::All);
        assert!(tokio::time::timeout(gone, left).await.is_err(), "{at}");
        let app = app();
        let left = e.preview_within(limit, &slow, &app);
        assert!(tokio::time::timeout(gone, left).await.is_err(), "{at}");
        ended(&p.ddl, limit + soon, at).await;

        // No lock and no limit is left behind on the connections.
        tokio::time::sleep(limit).await;
        row.spec = change::json(&{
            spec.source = Some(DynSource::Summary(quick));
            spec
        });
        row.save(e.pool()).await.unwrap();
        for _ in 0..12 {
            let done = e.refresh(&sum).await;
            done.unwrap_or_else(|x| panic!("{at}: {x}"));
        }
        // Longer than the first limit, on a connection that was stopped before.
        let seen = e
            .preview_within(Duration::from_secs(60), &grown(2), &app)
            .await;
        seen.unwrap_or_else(|x| panic!("{at}: {x}"));
    }
}

/// Hold the row of `name` in `dyn_table` as a refresh does, while `then` runs.
async fn while_refreshing<T>(
    e: &TableEditor,
    name: &'static str,
    then: impl AsyncFnOnce() -> T,
) -> T {
    let (free, held) = oneshot::channel::<()>();
    let (has, had) = oneshot::channel::<()>();
    let pool = e.pool().clone();
    let other = tokio::spawn(async move {
        let on = pool.clone();
        let block = rustango::sql::atomic(&pool, move |_tx| {
            Box::pin(async move {
                let row = DynTable::objects().where_(DynTable::name.eq(name.to_owned()));
                row.select_for_update().fetch(&on).await?;
                has.send(()).unwrap();
                let _ = held.await;
                Ok::<_, rustango::sql::ExecError>(())
            })
        });
        block.await.unwrap();
    });
    had.await.unwrap();
    let out = then().await;
    free.send(()).unwrap();
    other.await.unwrap();
    out
}

/// A change of a summary table, or of what it reads, does not wait for a
/// refresh with the migrate lock in its hand.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_gives_way_to_a_refresh() {
    let _g = live_lock().lock().await;
    for p in places("a_change_gives_way_to_a_refresh").await {
        let (e, at) = (&p.editor, p.label);
        // SQLite has one writer and no lock on a row.
        if e.pool().dialect().kind() == DialectKind::Sqlite {
            continue;
        }
        for name in ["ud_t", "ud_other"] {
            let spec = table(name, vec![col("n", DynType::I64)]);
            e.create(&spec, "").await.unwrap();
        }
        let sum = id("ud_sum");
        let q = DynQuerySpec::new(id("ud_t")).count(id("c"));
        e.create_summary(&sum, &q, "", &app()).await.unwrap();
        let more = q.clone().total(id("most"), DynTotal::Max, f("n"));
        let extra = |n: &str| col(n, DynType::I64).nullable();
        while_refreshing(e, "ud_sum", async || {
            let start = Instant::now();
            let app = app();
            let own = async { e.change_query(&sum, &more, &app).await };
            // Another table is changed meanwhile: the migrate lock is free.
            let other = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let start = Instant::now();
                let done = e.add_column(&id("ud_other"), extra("x")).await;
                done.unwrap_or_else(|x| panic!("{at}: {x}"));
                assert!(start.elapsed() < Duration::from_secs(4), "{at}");
            };
            let (own, ()) = tokio::join!(own, other);
            refused!(own, Busy, at);
            refused!(e.add_column(&id("ud_t"), extra("y")).await, Busy, at);
            assert!(start.elapsed() < Duration::from_secs(15), "{at}");
        })
        .await;
        // It waits for a short one.
        let mut late = None;
        while_refreshing(e, "ud_sum", async || {
            let (e, sum, q) = (e.clone(), sum.clone(), q.clone());
            late = Some(tokio::spawn(async move {
                e.change_query(&sum, &q, &app()).await
            }));
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await;
        let done = late.unwrap().await.unwrap();
        done.unwrap_or_else(|x| panic!("{at}: {x}"));
        // Nothing is half done.
        for name in ["ud_sum", "ud_t"] {
            assert_eq!(e.get(name).await.unwrap().state, DynState::Ready, "{at}");
        }
        e.add_column(&id("ud_t"), extra("y")).await.unwrap();
        e.change_query(&sum, &more, &app()).await.unwrap();
    }
}

/// No catalog tells the query of a view, so a second try that fails keeps the
/// change half done, both ways.
#[tokio::test]
async fn a_failed_second_try_does_not_take_the_old_query_back() {
    let _g = live_lock().lock().await;
    for p in places("a_failed_second_try_does_not_take_the_old_query_back").await {
        let (e, at) = (&p.editor, p.label);
        // SQLite makes a view over a table that is not there.
        if e.pool().dialect().kind() == DialectKind::Sqlite {
            continue;
        }
        let spec = table("ud_t", vec![col("n", DynType::I64)]);
        e.create(&spec, "").await.unwrap();
        insert(&p, "ud_t", json!({"n": 3})).await;
        let view = id("ud_v");
        let q = |s: &str| DynQuerySpec::new(id("ud_t")).show(id("n"), f(s));
        e.create_view(&view, &q("n"), "", &app()).await.unwrap();
        let rename = |a: &str, b: &str| {
            let q = |s: &str| p.ddl.dialect().quote_ident(s);
            format!("ALTER TABLE {} RENAME TO {}", q(a), q(b))
        };
        for undo in [false, true] {
            let at = format!("{at}, undo {undo}");
            let old = e.get("ud_v").await.unwrap().table_spec().unwrap();
            let next = if undo { "n * 100" } else { "n * 10" };
            let row = e.change_query(&view, &q(next), &app()).await.unwrap();
            let new = row.table_spec().unwrap();
            // The server went away after the view was made, before the note.
            let mut row = e.get("ud_v").await.unwrap();
            row.spec = change::json(&old);
            row.save(e.pool()).await.unwrap();
            let steps = vec![DynStep::ChangeQuery];
            crash(e, "ud_v", Some(&old), Some(&new), steps).await;
            // Then `resume` goes on, whichever way it was.
            let again = async |first: bool| match undo && first {
                true => e.undo(&view).await,
                false => e.resume(&view).await,
            };
            raw(&rename("ud_t", "ud_away"), &p.ddl).await;
            refused!(again(true).await, HalfDone, at);
            let row = e.get("ud_v").await.unwrap();
            assert_eq!(row.state, DynState::Pending, "{at}");
            raw(&rename("ud_away", "ud_t"), &p.ddl).await;
            let row = again(false).await.unwrap_or_else(|x| panic!("{at}: {x}"));
            let want = if undo { (&old, 30) } else { (&new, 30) };
            assert_eq!(row.table_spec().unwrap(), *want.0, "{at}");
            assert_eq!(all(e, "ud_v").await, [json!({"n": want.1})], "{at}");
        }
    }
}

/// A person asks only for tables and columns they may read, as the app serves
/// them with its options and its hook.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[tokio::test]
async fn a_person_reads_no_more_than_they_may() {
    let _g = live_lock().lock().await;
    let p = places("a_person_reads_no_more_than_they_may")
        .await
        .swap_remove(0);
    let (e, at) = (&p.editor, p.label);
    let to = col("shop_id", DynType::I64).references(id("ud_shop"), DynOnDelete::Restrict);
    let gone = || col("deleted_at", DynType::DateTime).nullable();
    let shop = table("ud_shop", vec![text("town", 20), text("owner", 20), gone()]);
    let shop = shop.soft_delete(id("deleted_at"));
    e.create(&shop, "").await.unwrap();
    let sale = table("ud_sale", vec![to, col("n", DynType::I64)]);
    e.create(&sale, "").await.unwrap();

    let specs = |o: ReflectOptions| DynSpecs::new::<DynTable>("ud_").unwrap().options(o);
    let plain = specs(ReflectOptions::default());
    let served = async |s: &DynSpecs, t: &str| s.served(t, e.pool()).await.unwrap().unwrap();
    let join = || DynJoin::new(id("shop"), id("shop_id"), id("ud_shop"));
    let towns = DynQuerySpec::new(id("ud_sale"))
        .join(join())
        .show(id("town"), f("shop.town"))
        .count(id("n"));
    let owners = towns.clone().only(cond("shop.owner = 'x'"));
    let sales = DynReader::person().may_view(&served(&plain, "ud_sale").await);
    let both = sales.clone().may_view(&served(&plain, "ud_shop").await);

    // All four ways ask the same.
    let every = async |q: &DynQuerySpec, r: &DynReader| {
        let (view, sum) = (id("ud_v"), id("ud_s"));
        let one = DynQuerySpec::new(id("ud_sale")).count(id("n"));
        let mut out = vec![e.preview(q, r).await.map(drop)];
        out.push(e.create_view(&view, q, "", r).await.map(drop));
        if out[1].is_ok() {
            e.drop_table(&view, DataLoss::Allow).await.unwrap();
        }
        out.push(e.create_summary(&sum, q, "", r).await.map(drop));
        if out[2].is_ok() {
            e.drop_table(&sum, DataLoss::Allow).await.unwrap();
        }
        e.create_view(&view, &one, "", &app()).await.unwrap();
        out.push(e.change_query(&view, q, r).await.map(drop));
        e.drop_table(&view, DataLoss::Allow).await.unwrap();
        out
    };
    let refused = async |q: &DynQuerySpec, r: &DynReader, says: &str| {
        for done in every(q, r).await {
            let why = refused!(done, Forbidden, at);
            assert!(why.contains(says), "{why}");
        }
    };
    refused(&towns, &DynReader::person(), "`ud_sale`").await;
    refused(&towns, &sales, "`ud_shop`").await;
    for done in every(&towns, &both).await {
        done.unwrap();
    }
    for done in every(&owners, &both).await {
        done.unwrap();
    }
    // Options of the app hide a column.
    for o in [
        ReflectOptions::default().secret(&["owner"]),
        ReflectOptions::default().skip(&["owner"]),
    ] {
        let hides = sales.clone().may_view(&served(&specs(o), "ud_shop").await);
        for done in every(&towns, &hides).await {
            done.unwrap();
        }
        refused(&owners, &hides, "column `owner`").await;
    }
    // Rows that only some callers see.
    fn mine(
        _: &std::collections::HashMap<String, String>,
        _: &'static rustango::core::ModelSchema,
    ) -> Vec<rustango::core::WhereExpr> {
        Vec::new()
    }
    let some = specs(ReflectOptions::default());
    let some = some.view(|v| v.customize(|t| t.filter_backend(mine)));
    let some = sales.clone().may_view(&served(&some, "ud_shop").await);
    refused(&towns, &some, "other rows").await;
    // Deleted rows, and a mark that only an option of the app knows.
    let deleted = DynQuerySpec::new(id("ud_shop"))
        .count(id("n"))
        .with_deleted();
    refused(&deleted, &both, "deleted").await;
    for done in every(&deleted, &both.clone().may_view_deleted()).await {
        done.unwrap();
    }
    let old = e.get("ud_shop").await.unwrap().table_spec().unwrap();
    let mut unmarked = old.clone();
    unmarked.soft_delete = None;
    e.apply(&old, &unmarked, DataLoss::Refuse).await.unwrap();
    let marks = specs(ReflectOptions::default().soft_delete("deleted_at"));
    let marks = sales.clone().may_view(&served(&marks, "ud_shop").await);
    refused(&towns, &marks, "its spec").await;
}

/// Options for every table do not close the answers that lack the column.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[tokio::test]
async fn options_for_every_table_fit_an_answer() {
    let _g = live_lock().lock().await;
    for p in places("options_for_every_table_fit_an_answer").await {
        let (e, at) = (&p.editor, p.label);
        let gone = col("deleted_at", DynType::DateTime).nullable();
        let spec = table("ud_t", vec![text("a", 20), text("pin", 20), gone]);
        e.create(&spec, "").await.unwrap();
        insert(&p, "ud_t", json!({"a": "x", "pin": "1"})).await;
        let q = DynQuerySpec::new(id("ud_t"))
            .show(id("id"), f("id"))
            .show(id("a"), f("a"));
        e.create_view(&id("ud_v"), &q, "", &app()).await.unwrap();
        let q = DynQuerySpec::new(id("ud_t")).show(id("a"), f("a"));
        e.create_summary(&id("ud_s"), &q, "", &app()).await.unwrap();
        e.refresh(&id("ud_s")).await.unwrap();
        let opts = ReflectOptions::default()
            .soft_delete("deleted_at")
            .secret(&["pin"]);
        let specs = DynSpecs::new::<DynTable>("ud_")
            .unwrap()
            .options(opts)
            .view(|v| Ok(v.public_reads()));
        let app = DynRouter::new(specs).access(DynAccess::Public);
        let app = app.router("/api", e.pool().clone());
        for uri in ["/api/ud_t", "/api/ud_v", "/api/ud_v/1", "/api/ud_s"] {
            let req = Request::get(uri).body(Body::empty()).unwrap();
            let res = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
            assert_eq!(res.status().as_u16(), 200, "{at}: {uri}");
        }
    }
}

/// What the options hide stays hidden behind the question of an answer made
/// before, whatever its columns are called there.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[tokio::test]
async fn options_reach_through_an_older_question() {
    let _g = live_lock().lock().await;
    for p in places("options_reach_through_an_older_question").await {
        let (e, at) = (&p.editor, p.label);
        let spec = table("ud_t", vec![text("a", 20), text("pin", 20)]);
        e.create(&spec, "").await.unwrap();
        insert(&p, "ud_t", json!({"a": "open", "pin": "hidden-pin"})).await;
        let q = DynQuerySpec::new(id("ud_t"))
            .show(id("a"), f("a"))
            .show(id("code"), f("upper(pin)"));
        e.create_summary(&id("ud_s"), &q, "", &app()).await.unwrap();
        e.refresh(&id("ud_s")).await.unwrap();
        let q = DynQuerySpec::new(id("ud_s"))
            .show(id("id"), f("id"))
            .show(id("a"), f("a"))
            .show(id("again"), f("concat(code, '!')"))
            .order_by(id("again"), false);
        e.create_view(&id("ud_v"), &q, "", &app()).await.unwrap();
        let opts = ReflectOptions::default().secret(&["pin"]);
        let specs = DynSpecs::new::<DynTable>("ud_")
            .unwrap()
            .options(opts)
            .view(|v| Ok(v.public_reads()));
        let api = DynRouter::new(specs).access(DynAccess::Public);
        let api = api.router("/api", e.pool().clone());
        for uri in ["/api/ud_t", "/api/ud_s", "/api/ud_v", "/api/ud_v/1"] {
            let req = Request::get(uri).body(Body::empty()).unwrap();
            let res = tower::ServiceExt::oneshot(api.clone(), req).await.unwrap();
            assert_eq!(res.status().as_u16(), 200, "{at}: {uri}");
            let body = body::to_bytes(res.into_body(), 1 << 20).await;
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            assert!(body.contains("open"), "{at}: {uri}: {body}");
            for word in ["hidden", "HIDDEN", "code", "again"] {
                assert!(!body.contains(word), "{at}: {uri}: {body}");
            }
        }
        // Asked by its name it is like a column that is not there.
        for (table, column) in [("ud_s", "code"), ("ud_v", "again")] {
            let mut answers = Vec::new();
            for column in [column, "nothing"] {
                let uri = format!("/api/{table}?{column}=x&ordering=-{column}");
                let req = Request::get(&uri).body(Body::empty()).unwrap();
                let res = tower::ServiceExt::oneshot(api.clone(), req).await.unwrap();
                let status = res.status();
                let body = body::to_bytes(res.into_body(), 1 << 20).await;
                let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
                answers.push((status, body.replace(column, "")));
            }
            assert_eq!(answers[0], answers[1], "{at}: {table}");
        }
    }
}

/// A tenant that makes shape after shape is stopped at its share: its known
/// tables and the other tenant go on.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn one_tenant_does_not_take_the_memory_of_the_others() {
    let _g = live_lock().lock().await;
    let test = "one_tenant_does_not_take_the_memory_of_the_others";
    for p in places(test).await {
        let (e, at) = (&p.editor, p.label);
        let Some(other) = &p.other else { continue };
        let spec = table("ud_t", vec![text("a", 2000)]);
        for e in [e, other] {
            e.create(&spec, "").await.unwrap();
        }
        // Each limit on `a` is a shape of its own.
        let shape = async |e: &TableEditor, n: u32| {
            let mut spec = spec.clone();
            spec.columns[1].max_length = Some(n);
            DynModel::from_spec(&spec, ReflectOptions::default(), e.pool()).await
        };
        let store = crate::model::interner();
        let cap = store.set_cap(store.used() + 100_000);
        let mut why = None;
        for n in 1..1000 {
            if let Err(e) = shape(e, n).await {
                why = Some((n, e));
                break;
            }
        }
        let (n, stopped) = why.expect("it took all of it");
        let known = shape(e, 1).await;
        let neighbour = shape(other, 1500).await;
        let next = e.add_column(&id("ud_t"), text("b", 5).nullable()).await;
        let theirs = other.add_column(&id("ud_t"), text("b", 5).nullable()).await;
        store.set_cap(cap);
        let said = refused!(Err::<(), _>(stopped), TenantLimit, at);
        assert!(n > 5 && said.contains("restart"), "{at}: {n} {said}");
        known.unwrap_or_else(|x| panic!("{at}: {x}"));
        neighbour.unwrap_or_else(|x| panic!("{at}: {x}"));
        refused!(next, TenantLimit, at);
        theirs.unwrap_or_else(|x| panic!("{at}: {x}"));
    }
}
