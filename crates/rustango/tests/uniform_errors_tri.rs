//! `RustangoError` answers a database error by what it means, on every backend.
//!
//! Backing test for `docs/api-conventions.md`, "Database errors in a handler".

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin",
    feature = "testkit"
))]

use axum::response::IntoResponse as _;
use rustango::sql::{raw_execute_tx, transaction_pool, DialectKind, FetcherTx as _, Pool};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::{tri_dialect_test, Model, RustangoError};
use serde_json::Value;

#[derive(Model, Debug, Clone)]
#[rustango(table = "uerr_team")]
pub struct Team {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20, unique)]
    pub name: String,
}

async fn setup(pool: &Pool) {
    drop_table(pool, "uerr_team").await;
    fresh_table::<Team>(pool).await;
    team(1, "red").insert(pool).await.expect("seed");
}

fn team(id: i64, name: &str) -> Team {
    Team {
        id,
        name: name.into(),
    }
}

/// `(status, code, Retry-After)` a handler's `?` sends; never driver text.
async fn answer(e: impl Into<RustangoError>) -> (u16, String, Option<String>) {
    let r = e.into().into_response();
    let status = r.status().as_u16();
    let retry = r
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    let text = v.to_string();
    assert!(!text.contains("uerr_"), "driver text sent: {text}");
    assert_eq!(v["status"], status);
    (status, v["error"].as_str().unwrap().to_owned(), retry)
}

async fn each_error_has_its_status(pool: &Pool) {
    let gone = team(9, "gone").save(pool).await.unwrap_err();
    assert_eq!(answer(gone).await, (404, "not_found".into(), None));

    let twice = team(2, "red").insert(pool).await.unwrap_err();
    assert_eq!(answer(twice).await, (409, "conflict".into(), None));

    // The handler's own query is wrong: the server's fault.
    let mut tx = transaction_pool(pool).await.unwrap();
    let bad = raw_execute_tx("SELECT nope FROM uerr_team", vec![], &mut tx)
        .await
        .unwrap_err();
    assert_eq!(answer(bad).await, (500, "internal_error".into(), None));
}

/// A lock another session holds: try again. SQLite has no row locks; its
/// `SQLITE_BUSY` is checked in `atomic_request_tri`.
async fn a_lock_timeout_is_a_503(pool: &Pool) {
    let wait = match pool.dialect().kind() {
        DialectKind::Postgres => "SET LOCAL lock_timeout = '300ms'",
        DialectKind::Mysql => "SET SESSION innodb_lock_wait_timeout = 1",
        _ => return,
    };
    let row = || Team::objects().filter("id", 1_i64).select_for_update();
    let mut held = transaction_pool(pool).await.unwrap();
    assert_eq!(row().fetch_tx(&mut held).await.unwrap().len(), 1);
    let mut late = transaction_pool(pool).await.unwrap();
    raw_execute_tx(wait, vec![], &mut late).await.unwrap();
    let e = row().fetch_tx(&mut late).await.unwrap_err();
    let _ = late.rollback().await;
    held.rollback().await.unwrap();
    assert_eq!(
        answer(e).await,
        (503, "service_unavailable".into(), Some("1".into()))
    );
}

tri_dialect_test! {
    setup: setup,
    scenarios: [each_error_has_its_status, a_lock_timeout_is_a_503]
}
