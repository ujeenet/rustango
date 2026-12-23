//! `RustangoError` answers a database error by what it means, on every backend.
//!
//! Backing test for `docs/api-conventions.md`, "Database errors in a handler".

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin",
    feature = "testkit"
))]

use axum::body::Body;
use axum::http::Request;
use axum::response::IntoResponse as _;
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::{
    raw_execute_pool, raw_execute_tx, transaction_pool, DialectKind, FetcherTx as _, Pool,
};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::{tri_dialect_test, Model, RustangoError};
use serde_json::{json, Value};
use tower::ServiceExt as _;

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
    if pool.dialect().kind() == DialectKind::Mysql {
        // A session setting outlives the transaction and goes back to the pool.
        let reset = "SET SESSION innodb_lock_wait_timeout = DEFAULT";
        raw_execute_tx(reset, vec![], &mut late).await.unwrap();
    }
    let _ = late.rollback().await;
    // `NOWAIT` on the same row says the same at once.
    let mut now = transaction_pool(pool).await.unwrap();
    let missed = row().nowait().fetch_tx(&mut now).await.unwrap_err();
    let _ = now.rollback().await;
    held.rollback().await.unwrap();
    for e in [e, missed] {
        assert_eq!(
            answer(e).await,
            (503, "service_unavailable".into(), Some("1".into()))
        );
    }
}

/// The status of a ViewSet's create.
async fn create(pool: &Pool, id: i64, name: &str) -> u16 {
    let req = Request::post("/teams")
        .header("content-type", "application/json")
        .body(Body::from(json!({"id": id, "name": name}).to_string()))
        .unwrap();
    let app = ViewSet::for_model(Team::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .router("/teams", pool.clone());
    app.oneshot(req).await.unwrap().status().as_u16()
}

/// Run `sql` as text: MySQL cannot prepare `CREATE TRIGGER`.
async fn exec_text(pool: &Pool, sql: &str) {
    use rustango::testkit::sql::raw_sql;
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => drop(raw_sql(sql).execute(p).await.expect(sql)),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => drop(raw_sql(sql).execute(p).await.expect(sql)),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => drop(raw_sql(sql).execute(p).await.expect(sql)),
        _ => unreachable!("unhandled variant"),
    }
}

/// A trigger's own error refuses the value, on every backend.
async fn a_triggers_refusal_is_a_400(pool: &Pool) {
    let sql: &[&str] = match pool.dialect().kind() {
        DialectKind::Postgres => &[
            "CREATE OR REPLACE FUNCTION uerr_refuse() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'no more teams'; END $$",
            "CREATE TRIGGER uerr_refuse BEFORE INSERT ON uerr_team \
             FOR EACH ROW EXECUTE FUNCTION uerr_refuse()",
        ],
        DialectKind::Mysql => &["CREATE TRIGGER uerr_refuse BEFORE INSERT ON uerr_team \
             FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'no more teams'"],
        _ => &["CREATE TRIGGER uerr_refuse BEFORE INSERT ON uerr_team \
             BEGIN SELECT RAISE(ABORT, 'no more teams'); END"],
    };
    for s in sql {
        exec_text(pool, s).await;
    }
    assert_eq!(create(pool, 2, "blue").await, 400);
}

/// A ViewSet write: a value the database refuses is a 400, a server that is
/// set up wrong (here a column that is gone) a 500.
async fn only_a_refused_value_is_a_400(pool: &Pool) {
    let create = |id, name| create(pool, id, name);
    let gone = "ALTER TABLE uerr_team DROP COLUMN note";
    let check = "ALTER TABLE uerr_team ADD COLUMN note INT NOT NULL";
    if pool.dialect().kind() != DialectKind::Sqlite {
        // A NOT NULL column the model does not know.
        raw_execute_pool("DELETE FROM uerr_team", vec![], pool)
            .await
            .unwrap();
        raw_execute_pool(check, vec![], pool).await.unwrap();
        assert_eq!(create(2, "blue").await, 400);
        raw_execute_pool(gone, vec![], pool).await.unwrap();
    }
    let renamed = "ALTER TABLE uerr_team RENAME COLUMN name TO title";
    raw_execute_pool(renamed, vec![], pool).await.unwrap();
    assert_eq!(create(3, "green").await, 500);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        each_error_has_its_status,
        a_lock_timeout_is_a_503,
        only_a_refused_value_is_a_400,
        a_triggers_refusal_is_a_400,
    ]
}
