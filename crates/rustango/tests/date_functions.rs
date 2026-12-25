//! Tri-dialect emission tests for the date/time function DSL (issue
//! #3). Each backend spells these functions very differently — PG
//! uses the SQL-standard `EXTRACT(field FROM x)` + `DATE_TRUNC()`,
//! MySQL has per-field `YEAR()/MONTH()/...` + `DATE_FORMAT()`, and
//! SQLite has only `strftime()` + `date()`. The writer normalizes
//! the return type to integer for `Extract*` so cross-dialect code
//! gets the same value type back.

use rustango::core::funcs::{
    bucket, extract_day, extract_hour, extract_minute, extract_month, extract_quarter,
    extract_second, extract_week, extract_weekday, extract_year, now,
};
use rustango::core::{
    Assignment, DateKind, Expr, Filter, Model as _, Op, SqlValue, UpdateQuery, WhereExpr, F,
};
use rustango::sql::{Dialect, MySql, Postgres, SqlError, Sqlite};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "evt")]
#[allow(dead_code)]
pub struct Evt {
    #[rustango(primary_key)]
    id: i64,
    created_at: chrono::DateTime<chrono::Utc>,
    year_out: i64,
}

fn update_set(value: Expr) -> UpdateQuery {
    UpdateQuery::new(
        Evt::SCHEMA,
        vec![Assignment::new("year_out", value)],
        WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(1))),
    )
}

// ---------- NOW() ----------

#[test]
fn now_emits_a_utc_instant_on_every_dialect() {
    // NOW assigned to a timestamp column — use a fresh model where
    // the column is timestamp-typed. For dialect-emit testing the
    // column doesn't matter, only the SQL string.
    let q = update_set(now());
    let pg = Postgres.compile_update(&q).unwrap();
    // The statement's time, not the transaction's (`NOW()`), as MySQL's.
    assert!(
        pg.sql.contains("= statement_timestamp() WHERE"),
        "PG: {}",
        pg.sql
    );

    // `NOW(6)` follows the session time zone; bound datetimes are UTC.
    let my = MySql.compile_update(&q).unwrap();
    assert!(
        my.sql.contains("= UTC_TIMESTAMP(6) WHERE"),
        "MySQL: {}",
        my.sql
    );
    for d in [&Postgres as &dyn Dialect, &MySql, &Sqlite] {
        let sql = d.compile_update(&q).unwrap().sql;
        assert!(
            sql.contains(&format!("= {} WHERE", d.utc_now_sql())),
            "{sql}"
        );
    }

    // SQLite must NOT emit bare `CURRENT_TIMESTAMP`. It did until
    // #1464: a SQLite datetime column is TEXT compared
    // lexicographically, so `CURRENT_TIMESTAMP`'s
    // `YYYY-MM-DD HH:MM:SS` and the RFC3339 every other write path
    // produces are two shapes in one column, and comparisons across
    // them are wrong. `now()` reaches that through `SET col = now()`
    // and `WHERE col < now()`.
    //
    // Asserted as "writes the same shape as everything else" rather
    // than against a literal, so the one place that owns the format
    // stays the one place that owns it.
    let sq = Sqlite.compile_update(&q).unwrap();
    assert!(
        !sq.sql.contains("= CURRENT_TIMESTAMP"),
        "SQLite must not write the legacy space-separated shape: {}",
        sq.sql
    );
    assert!(
        sq.sql.contains("strftime("),
        "SQLite should emit a strftime in the canonical shape: {}",
        sq.sql
    );
    // The canonical marks: `T` separator, six fractional digits, an
    // explicit `+00:00`. Same shape the DDL default and the bind path
    // produce, which is the property that matters.
    assert!(
        sq.sql.contains("%Y-%m-%dT%H:%M:%f000+00:00"),
        "SQLite's now() must use the canonical format: {}",
        sq.sql
    );
    assert!(
        sq.sql
            .contains("= strftime('%Y-%m-%dT%H:%M:%f000+00:00','now') WHERE"),
        "SQLite: {}",
        sq.sql
    );
}

#[test]
fn now_with_args_returns_arity_error() {
    let bad = Expr::Function {
        kind: rustango::core::ScalarFn::Now,
        args: vec![SqlValue::I64(0).into()],
    };
    let q = update_set(bad);
    let err = Postgres.compile_update(&q).unwrap_err();
    assert!(matches!(
        err,
        SqlError::FunctionArityMismatch {
            func: "NOW",
            expected: "0",
            got: 1,
            ..
        }
    ));
}

// ---------- EXTRACT family (universal mapping) ----------

#[test]
fn pg_extract_year_emits_extract_from_with_int_cast() {
    let q = update_set(extract_year(F("created_at")));
    let stmt = Postgres.compile_update(&q).unwrap();
    assert!(
        stmt.sql
            .contains(r#"CAST(EXTRACT(YEAR FROM ("created_at" AT TIME ZONE 'UTC')) AS INTEGER)"#),
        "got: {}",
        stmt.sql
    );
}

#[test]
fn mysql_extract_year_uses_direct_function() {
    let q = update_set(extract_year(F("created_at")));
    let stmt = MySql.compile_update(&q).unwrap();
    assert!(stmt.sql.contains("YEAR(`created_at`)"), "got: {}", stmt.sql);
}

#[test]
fn sqlite_extract_year_uses_strftime_with_int_cast() {
    let q = update_set(extract_year(F("created_at")));
    let stmt = Sqlite.compile_update(&q).unwrap();
    assert!(
        stmt.sql
            .contains(r#"CAST(strftime('%Y', "created_at") AS INTEGER)"#),
        "got: {}",
        stmt.sql
    );
}

#[test]
fn extract_month_day_hour_minute_second_all_dialects() {
    // Spot-check the table maps each field correctly. Walk the 5
    // straight-shot variants in one test so the file stays terse.
    for (builder, pg_field, mysql_fn, sqlite_token) in [
        (extract_month as fn(_) -> Expr, "MONTH", "MONTH", "%m"),
        (extract_day, "DAY", "DAY", "%d"),
        (extract_hour, "HOUR", "HOUR", "%H"),
        (extract_minute, "MINUTE", "MINUTE", "%M"),
        (extract_second, "SECOND", "SECOND", "%S"),
    ] {
        let q = update_set(builder(F("created_at")));
        assert!(Postgres
            .compile_update(&q)
            .unwrap()
            .sql
            .contains(&format!("EXTRACT({pg_field} FROM")));
        assert!(MySql
            .compile_update(&q)
            .unwrap()
            .sql
            .contains(&format!("{mysql_fn}(`created_at`)")));
        assert!(Sqlite
            .compile_update(&q)
            .unwrap()
            .sql
            .contains(&format!("strftime('{sqlite_token}'")));
    }
}

/// The ISO week everywhere: MySQL mode 3, SQLite via the week's Thursday.
#[test]
fn extract_week_is_iso_on_every_dialect() {
    let q = update_set(extract_week(F("created_at")));
    assert!(Postgres
        .compile_update(&q)
        .unwrap()
        .sql
        .contains("EXTRACT(WEEK FROM"));
    assert!(MySql
        .compile_update(&q)
        .unwrap()
        .sql
        .contains("WEEK(`created_at`, 3)"));
    let sqlite = Sqlite.compile_update(&q).unwrap().sql;
    assert!(
        sqlite.contains("strftime('%j', date(\"created_at\", '-3 days', 'weekday 4'))"),
        "{sqlite}"
    );
}

// ---------- ExtractWeekDay — normalized to 0 = Sunday everywhere ----------

#[test]
fn pg_extract_weekday_uses_dow_with_int_cast() {
    let q = update_set(extract_weekday(F("created_at")));
    let stmt = Postgres.compile_update(&q).unwrap();
    assert!(
        stmt.sql
            .contains(r#"CAST(EXTRACT(DOW FROM ("created_at" AT TIME ZONE 'UTC')) AS INTEGER)"#),
        "got: {}",
        stmt.sql
    );
}

#[test]
fn mysql_extract_weekday_subtracts_one_from_dayofweek() {
    // MySQL DAYOFWEEK() is 1=Sun..7=Sat. We normalize to PG's 0=Sun
    // convention by subtracting 1.
    let q = update_set(extract_weekday(F("created_at")));
    let stmt = MySql.compile_update(&q).unwrap();
    assert!(
        stmt.sql.contains("(DAYOFWEEK(`created_at`) - 1)"),
        "got: {}",
        stmt.sql
    );
}

#[test]
fn sqlite_extract_weekday_uses_strftime_w() {
    // SQLite strftime('%w') already returns 0=Sun..6=Sat.
    let q = update_set(extract_weekday(F("created_at")));
    let stmt = Sqlite.compile_update(&q).unwrap();
    assert!(
        stmt.sql
            .contains(r#"CAST(strftime('%w', "created_at") AS INTEGER)"#),
        "got: {}",
        stmt.sql
    );
}

// ---------- ExtractQuarter — PG/MySQL work, SQLite errors ----------

#[test]
fn pg_mysql_extract_quarter_works() {
    let q = update_set(extract_quarter(F("created_at")));
    assert!(Postgres
        .compile_update(&q)
        .unwrap()
        .sql
        .contains("EXTRACT(QUARTER FROM"));
    assert!(MySql
        .compile_update(&q)
        .unwrap()
        .sql
        .contains("QUARTER(`created_at`)"));
}

#[test]
fn sqlite_extract_quarter_synthesizes_from_month() {
    // #1037 — SQLite has no quarter token in strftime, so quarter is
    // synthesized from the month: ((month + 2) / 3).
    let q = update_set(extract_quarter(F("created_at")));
    let sql = Sqlite.compile_update(&q).unwrap().sql;
    assert!(
        sql.contains("strftime('%m'") && sql.contains("+ 2) / 3"),
        "expected month-synthesis for quarter, got {sql}",
    );
}

// ---------- Buckets: a DATE on every dialect ----------

#[test]
fn a_bucket_can_be_stored_in_a_date_column() {
    let q = update_set(bucket(F("created_at"), DateKind::Month).into());
    for (sql, want) in [
        (
            Postgres.compile_update(&q).unwrap().sql,
            r#"DATE_TRUNC('month', ("created_at" AT TIME ZONE 'UTC'))::date"#,
        ),
        (
            MySql.compile_update(&q).unwrap().sql,
            "DATE(CONCAT(LPAD(YEAR(`created_at`), 4, '0'), '-', LPAD(MONTH(`created_at`), 2, '0'), '-01'))",
        ),
        (
            Sqlite.compile_update(&q).unwrap().sql,
            r#"date(strftime('%Y-%m-01', "created_at"))"#,
        ),
    ] {
        assert!(sql.contains(want), "{sql}");
    }
}

// ---------- Composition with F() arithmetic ----------

#[test]
#[allow(non_snake_case)] // `F` preserved in test name to mirror the builder it tests (`F("created_at")`).
fn extract_year_of_F_column_composes_with_other_funcs() {
    use rustango::core::funcs::{abs, greatest};
    // greatest(extract_year(F("created_at")), 2020)
    let nested = greatest([extract_year(F("created_at")), 2020_i64.into()]);
    let q = update_set(nested);
    let stmt = Postgres.compile_update(&q).unwrap();
    assert!(
        stmt.sql.contains(
            r#"GREATEST(CAST(EXTRACT(YEAR FROM ("created_at" AT TIME ZONE 'UTC')) AS INTEGER), $1)"#
        ),
        "got: {}",
        stmt.sql
    );

    // Smoke check: abs(extract_year(F("created_at"))) — should also
    // emit cleanly (abs takes any expr, extract returns int).
    let _q = update_set(abs(extract_year(F("created_at"))));
    let _stmt = Postgres.compile_update(&_q).unwrap();
}
