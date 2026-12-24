//! What the console costs a page that shows no runtime table: nothing until it
//! is installed, then one query.

#![cfg(feature = "console")]

#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::Site;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::Pool;
use rustango::testkit::matrix::{fresh_table, live_lock, Backend};
use rustango_dynmodels::{DynChange, DynTable};

const PAGES: [&str; 3] = ["/", "/__docs", "/dyn_change"];

async fn queries(pool: &Pool) -> [usize; 3] {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let site = Site::new(app, "", String::new());
    let mut n = [0; 3];
    for (n, page) in n.iter_mut().zip(PAGES) {
        *n = QueryCounter::scope(async {
            site.get(page).await;
            QueryCounter::current()
        })
        .await;
    }
    n
}

/// One test for all databases: the console of a process stays installed.
#[tokio::test]
async fn a_page_pays_one_query_for_the_side_menu() {
    let _g = live_lock().lock().await;
    let mut before = Vec::new();
    for b in [Backend::Postgres, Backend::MySql, Backend::Sqlite] {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_page_pays_one_query_for_the_side_menu");
            continue;
        };
        fresh_table::<DynTable>(&pool).await;
        fresh_table::<DynChange>(&pool).await;
        let n = queries(&pool).await;
        assert_eq!(n[1], 0, "{b:?}: the model reference reads nothing");
        before.push((b, pool, n));
    }
    fixture::console();
    for (b, pool, n) in before {
        assert_eq!(queries(&pool).await, n.map(|n| n + 1), "{b:?}");
    }
}
