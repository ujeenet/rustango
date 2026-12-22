//! A model whose table is `__jobs` would lose its list to the Jobs page:
//! the admin refuses to build instead.

#![cfg(all(feature = "sqlite", feature = "admin", feature = "jobs-postgres"))]

use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "__jobs")]
#[allow(dead_code)]
pub struct Clash {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
}

#[tokio::test]
#[should_panic(expected = "which is the path of the Jobs page")]
async fn a_served_table_named_like_the_jobs_page_refuses_the_build() {
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let _ = rustango::admin::Builder::new(pool).build();
}

#[tokio::test]
async fn an_unserved_one_builds() {
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let _ = rustango::admin::Builder::new(pool)
        .show_only(["other"])
        .build();
}
