#![cfg(feature = "sqlite")]
//! Live SQLite regression for the DB log, random and time functions.
//!
//! Runs each SQLite-compatible function against an in-memory database
//! and checks the value it gives. Functions that require
//! `SQLITE_ENABLE_MATH_FUNCTIONS` (Log, LogWithBase, Exp) are skipped
//! because sqlx-sqlite's default build does not enable the flag — the
//! emission tests in `funcs_log_random_time.rs` pin the `OpNotSupportedInDialect`
//! error path for those.

use rustango::core::funcs;
use rustango::core::{Expr, Op, SqlValue, WhereExpr, F};
use rustango::query::QuerySet;
use rustango::sql::{sqlx, Auto, CounterPool, Pool};
use rustango::Model;
use std::f64::consts::PI;

#[derive(Model, Debug, Clone)]
#[rustango(table = "funcs_b2_demo")]
#[rustango(app = "funcs_log_random_time_sqlite_live")]
#[allow(dead_code)]
pub struct Demo {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub ts: chrono::DateTime<chrono::Utc>,
    pub amount: i64,
}

async fn pool() -> Pool {
    let p = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    sqlx::query(
        "CREATE TABLE funcs_b2_demo (
            id     INTEGER PRIMARY KEY AUTOINCREMENT,
            ts     TEXT NOT NULL,
            amount INTEGER NOT NULL
        )",
    )
    .execute(&p)
    .await
    .unwrap();
    sqlx::query("INSERT INTO funcs_b2_demo (ts, amount) VALUES ('2024-06-15 12:30:45', 1)")
        .execute(&p)
        .await
        .unwrap();
    Pool::Sqlite(p)
}

/// How many rows `lhs <op> rhs` keeps: 1 when it is true for the seeded one.
async fn rows_where(p: &Pool, lhs: Expr, op: Op, rhs: impl Into<Expr>) -> i64 {
    let qs = QuerySet::<Demo>::default().where_raw(WhereExpr::ExprCompare {
        lhs,
        op,
        rhs: rhs.into(),
    });
    qs.count(p).await.expect("the query runs")
}

#[tokio::test]
async fn pi_inlined_literal_executes_on_sqlite() {
    let p = pool().await;
    assert_eq!(rows_where(&p, funcs::pi(), Op::Eq, PI).await, 1);
}

/// Each call draws again, so two are not equal.
#[tokio::test]
async fn random_executes_on_sqlite() {
    let p = pool().await;
    for (op, rows) in [(Op::Ne, 1), (Op::Eq, 0)] {
        let found = rows_where(&p, funcs::random(), op, funcs::random()).await;
        assert_eq!(found, rows, "{op:?}");
    }
}

/// Seconds, positive when the first time is the later one.
#[tokio::test]
async fn age_julianday_expansion_executes_on_sqlite() {
    let p = pool().await;
    let hour_before = "2024-06-15 11:30:45";
    for (age, seconds) in [
        (funcs::age(F("ts"), F("ts")), 0.0_f64),
        (funcs::age(F("ts"), hour_before), 3600.0),
        (funcs::age(hour_before, F("ts")), -3600.0),
    ] {
        // A julian day is a float: a millisecond of room.
        let near = SqlValue::List(vec![(seconds - 0.001).into(), (seconds + 0.001).into()]);
        assert_eq!(rows_where(&p, age, Op::Between, near).await, 1, "{seconds}");
    }
}

/// The zone is applied before the cut, so it can change the day.
#[tokio::test]
async fn trunc_with_tz_strftime_form_executes_on_sqlite() {
    let p = pool().await;
    for (unit, tz, want) in [
        ("day", "+00:00", "2024-06-15 00:00:00"),
        ("day", "+12:00", "2024-06-16 00:00:00"),
        ("month", "-05:00", "2024-06-01 00:00:00"),
        ("minute", "+00:00", "2024-06-15 12:30:00"),
    ] {
        let cut = funcs::trunc_with_tz(F("ts"), unit, tz);
        assert_eq!(rows_where(&p, cut, Op::Eq, want).await, 1, "{unit} {tz}");
    }
}

// Log / LogWithBase / Exp / MakeInterval are intentionally not
// exercised here — Log/LogWithBase/Exp need SQLITE_ENABLE_MATH_FUNCTIONS
// (not enabled in sqlx-sqlite's default build); MakeInterval is PG-only.
// The emission tests in `funcs_log_random_time.rs` cover the
// `OpNotSupportedInDialect` error path for all four.
