//! Different rows, the last one, pages and row locks.

use super::aggregates::count_all;
use super::query_tests::{auto_pk, exec, id, insert, obj, BACKENDS};
use super::*;
use rustango::sql::{transaction_pool, DialectKind, Pool};
use rustango::testkit::matrix::{drop_table, live_lock, Backend};
use serde_json::json;

const PEOPLE: [(&str, i64); 5] = [
    ("Rome", 30),
    ("Oslo", 20),
    ("Rome", 30),
    ("Bern", 40),
    ("Oslo", 10),
];

/// People 1 to 5 with a city and an age.
async fn people(pool: &Pool) -> DynModel {
    let d = pool.dialect();
    drop_table(pool, "dyn_rows").await;
    let ddl = format!(
        "CREATE TABLE {} ({}, {} VARCHAR(20) NOT NULL, {} BIGINT NOT NULL)",
        d.quote_ident("dyn_rows"),
        auto_pk(d),
        d.quote_ident("city"),
        d.quote_ident("age"),
    );
    exec(pool, &ddl, Vec::new()).await;
    for (city, age) in PEOPLE {
        let binds = vec![city.into(), age.into()];
        insert(pool, "dyn_rows", &["city", "age"], binds).await;
    }
    DynModel::reflect(&id("dyn_rows"), pool).await.unwrap()
}

fn cities(rows: &[DynRow]) -> Vec<&str> {
    let all = rows.iter().map(|r| r.get("city").unwrap());
    all.map(|city| city.as_str().unwrap()).collect()
}

fn ids<'a>(rows: impl IntoIterator<Item = &'a DynRow>) -> Vec<i64> {
    let all = rows.into_iter().map(|r| r.get("id").unwrap());
    all.map(|id| id.as_i64().unwrap()).collect()
}

#[tokio::test]
async fn distinct_rows_differ_in_what_they_show() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("distinct_rows_differ_in_what_they_show");
            continue;
        };
        let pool = &pool;
        let m = people(pool).await;
        let some = || m.objects().columns(&["city"]).distinct();
        let rows = some().order_by_asc("city").fetch(pool).await.unwrap();
        assert_eq!(cities(&rows), ["Bern", "Oslo", "Rome"], "{b:?}");
        assert_eq!(some().count(pool).await.unwrap(), 3, "{b:?}");
        let n = m.objects().distinct().count(pool).await.unwrap();
        assert_eq!(n, 5, "{b:?}: the key is in every row");
        let n = m.objects().defer(&["id"]).distinct().count(pool).await;
        assert_eq!(n.unwrap(), 4, "{b:?}");

        // The order that a page and one row need does not bring equal rows back.
        let (page, total) = some().paginate(1, 2, pool).await.unwrap();
        assert_eq!((cities(&page), total), (vec!["Bern", "Oslo"], 3), "{b:?}");
        let (page, _) = some().paginate(2, 2, pool).await.unwrap();
        assert_eq!(cities(&page), ["Rome"], "{b:?}");
        let first = some().first(pool).await.unwrap().unwrap();
        assert_eq!(cities(&[first]), ["Bern"], "{b:?}");
        let last = some().limit(2).last(pool).await.unwrap().unwrap();
        assert_eq!(cities(&[last]), ["Oslo"], "{b:?}");

        // Totals count rows, so a `distinct` before them would be lost.
        let e = some().aggregate().annotate("n", count_all()).fetch(pool);
        let e = e.await.unwrap_err();
        let why = TotalsError::Distinct;
        let told = matches!(&e, DynModelError::Totals { why: w, .. } if *w == why);
        assert!(told, "{b:?}: {e:?}");

        #[cfg(feature = "tables")]
        {
            let mut file = Vec::new();
            let n = CsvExport::new().write(some(), &mut file, pool).await;
            assert_eq!(n.unwrap(), 3, "{b:?}: {file:?}");
        }
        drop_table(pool, "dyn_rows").await;
    }
}

#[tokio::test]
async fn the_last_row_is_at_the_end_of_the_order() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("the_last_row_is_at_the_end_of_the_order");
            continue;
        };
        let pool = &pool;
        let m = people(pool).await;
        let all = || m.objects();
        for (rows, want) in [
            (all(), Some(5)),
            (all().order_by_asc("age"), Some(4)),
            (all().order_by_desc("age"), Some(5)),
            (all().filter("city", "Rome"), Some(3)),
            (all().limit(2), Some(2)),
            (all().limit(2).offset(1), Some(3)),
            (all().offset(3), Some(5)),
            (all().offset(5), None),
            (all().filter("city", "Lima"), None),
        ] {
            let got = rows.clone().last(pool).await.unwrap();
            let want: Vec<i64> = want.into_iter().collect();
            assert_eq!(ids(&got), want, "{b:?}: {:?}", rows.compile());
        }
        let wrong = all().order_by_asc("none").last(pool).await;
        let wrong = wrong.unwrap_err();
        let unknown = matches!(wrong, DynModelError::UnknownField { .. });
        assert!(unknown, "{b:?}: {wrong:?}");

        // In a transaction it finds the row nobody else sees yet.
        let mut tx = transaction_pool(pool).await.unwrap();
        let new = obj(json!({"city": "Lima", "age": 1}));
        m.insert_on(&new, &mut tx).await.unwrap();
        for rows in [all(), all().offset(2)] {
            let last = rows.last_on(&mut tx).await.unwrap();
            assert_eq!(ids(&last), [6], "{b:?}");
        }
        tx.rollback().await.unwrap();
        let (rows, on) = (all(), pool.clone());
        let last = tokio::spawn(async move { rows.last_on(&on).await });
        assert_eq!(ids(&last.await.unwrap().unwrap()), [5], "{b:?}");
        drop_table(pool, "dyn_rows").await;
    }
}

#[tokio::test]
async fn a_page_comes_with_the_number_of_all_rows() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_page_comes_with_the_number_of_all_rows");
            continue;
        };
        let pool = &pool;
        let m = people(pool).await;
        let all = || m.objects();
        for (rows, page, want, total) in [
            (all(), 1, vec![1, 2], 5),
            (all(), 3, vec![5], 5),
            (all(), 4, vec![], 5),
            // A page before the first is the first.
            (all(), 0, vec![1, 2], 5),
            (all().order_by_desc("id"), 1, vec![5, 4], 5),
            (all().filter("age__gte", 20_i64), 2, vec![3, 4], 4),
            // A limit set before stays.
            (all().limit(3), 2, vec![3], 3),
            (all().offset(1), 1, vec![2, 3], 4),
        ] {
            let sql = format!("{b:?}: page {page} of {:?}", rows.clone().compile());
            let (rows, n) = rows.paginate(page, 2, pool).await.unwrap();
            assert_eq!((ids(&rows), n), (want, total), "{sql}");
        }
        let e = all().paginate(1, -1, pool).await.unwrap_err();
        assert!(matches!(e, DynModelError::Query(_)), "{b:?}: {e:?}");
        let other = b.pool().await.unwrap();
        let e = all().paginate(1, 2, &other).await.unwrap_err();
        assert!(matches!(e, DynModelError::WrongTarget { .. }), "{b:?}");
        drop_table(pool, "dyn_rows").await;
    }
}

/// The rows a transaction locked are skipped or refused in another; SQLite
/// has no row locks, so there the calls only read.
#[tokio::test]
async fn a_locked_row_waits_for_its_transaction() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_locked_row_waits_for_its_transaction");
            continue;
        };
        let pool = &pool;
        let m = people(pool).await;
        let all = || m.objects().order_by_asc("id");
        let mut one = transaction_pool(pool).await.unwrap();
        // By its key: a range also locks the row after it on MariaDB.
        let mine = all().filter("id", 1_i64).select_for_update();
        let mine = mine.fetch_on(&mut one).await.unwrap();
        assert_eq!(ids(&mine), [1], "{b:?}");
        if pool.dialect().kind() == DialectKind::Sqlite {
            let rows = all().skip_locked().nowait().fetch_on(&mut one).await;
            assert_eq!(rows.unwrap().len(), 5, "{b:?}");
            one.commit().await.unwrap();
            continue;
        }

        let mut two = transaction_pool(pool).await.unwrap();
        let free = all().skip_locked().limit(2).fetch_on(&mut two).await;
        assert_eq!(ids(&free.unwrap()), [2, 3], "{b:?}");
        let e = all().nowait().fetch_on(&mut two).await.unwrap_err();
        assert!(matches!(e, DynModelError::Exec(_)), "{b:?}: {e:?}");
        two.rollback().await.unwrap();
        one.commit().await.unwrap();

        let mut two = transaction_pool(pool).await.unwrap();
        let free = all().nowait().fetch_on(&mut two).await.unwrap();
        assert_eq!(ids(&free), [1, 2, 3, 4, 5], "{b:?}: free again");
        // PostgreSQL alone refuses a lock on rows that are not rows of the table.
        let both = m.objects().distinct().select_for_update();
        let both = both.fetch_on(&mut two).await;
        assert_eq!(both.is_err(), b == Backend::Postgres, "{both:?}");
        two.rollback().await.unwrap();
        drop_table(pool, "dyn_rows").await;
    }
}
