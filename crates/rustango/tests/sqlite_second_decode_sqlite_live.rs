//! sqlx-sqlite 0.9 refuses some second decodes of one cell after a read that
//! borrowed it as text or blob: numeric ones. The decoders pick a read by
//! `type_info()` first and only re-read a TEXT cell as a `String`, which is
//! never refused; this matrix keeps it so.
#![cfg(feature = "sqlite")]

use rustango::sql::sqlx::{self, sqlite::SqliteRow, Connection as _, Row as _};

const BORROWED: &str = "previously decoded as BLOB or TEXT";

/// One row per storage class met in practice, in columns of each affinity.
async fn rows() -> Vec<SqliteRow> {
    let mut c = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (label TEXT, n NUMERIC, d DATE, dt DATETIME, u BLOB, b BOOLEAN)")
        .execute(&mut c)
        .await
        .unwrap();
    for ins in [
        "INSERT INTO t VALUES ('int', 1, 20240101, 1700000000, 7, 1)",
        "INSERT INTO t VALUES ('real', 1.5, 1.5, 1.5, 1.5, 1.5)",
        "INSERT INTO t VALUES ('text', '1.25', '2024-01-01', '2024-01-01 10:00:00', \
         '67e55044-10b1-426f-9247-bb680e5fe0c8', 'true')",
        "INSERT INTO t VALUES ('bad', 'x', 'not a date', 'not a dt', 'nope', 'x')",
        "INSERT INTO t VALUES ('blob', x'01', x'01', x'01', \
         x'67e5504410b1426f9247bb680e5fe0c8', x'01')",
    ] {
        sqlx::query(ins).execute(&mut c).await.unwrap();
    }
    sqlx::query("SELECT * FROM t")
        .fetch_all(&mut c)
        .await
        .unwrap()
}

fn borrowed<T>(r: Result<T, sqlx::Error>) -> bool {
    r.is_err_and(|e| e.to_string().contains(BORROWED))
}

type FirstRead = fn(&SqliteRow, &str) -> bool;

/// Every first read that borrows the cell, then every second read: only
/// numeric ones may be refused, never a text or blob read.
#[tokio::test]
async fn only_numeric_reads_after_a_borrow_are_refused() {
    let firsts: [(&str, FirstRead); 5] = [
        ("NaiveDate", |r, c| {
            borrowed(r.try_get_unchecked::<chrono::NaiveDate, _>(c))
        }),
        ("DateTime", |r, c| {
            borrowed(r.try_get_unchecked::<chrono::DateTime<chrono::Utc>, _>(c))
        }),
        ("Uuid", |r, c| borrowed(r.try_get::<uuid::Uuid, _>(c))),
        ("&str", |r, c| borrowed(r.try_get::<&str, _>(c))),
        ("Vec<u8>", |r, c| borrowed(r.try_get::<Vec<u8>, _>(c))),
    ];
    let mut refused = Vec::new();
    for col in ["n", "d", "dt", "u", "b"] {
        for label in ["int", "real", "text", "bad", "blob"] {
            for (first, read) in &firsts {
                // A fresh row per pair: the borrow lives on the row's value.
                let fresh = rows().await;
                let r = fresh
                    .iter()
                    .find(|r| r.get::<String, _>("label") == label)
                    .unwrap();
                assert!(!read(r, col), "{col}/{label}: the first read {first}");
                let seconds = [
                    ("String", borrowed(r.try_get::<String, _>(col))),
                    (
                        "String unchecked",
                        borrowed(r.try_get_unchecked::<String, _>(col)),
                    ),
                    (
                        "Vec<u8> unchecked",
                        borrowed(r.try_get_unchecked::<Vec<u8>, _>(col)),
                    ),
                    ("i64", borrowed(r.try_get::<i64, _>(col))),
                    ("f64", borrowed(r.try_get::<f64, _>(col))),
                    ("bool", borrowed(r.try_get::<bool, _>(col))),
                    (
                        "i64 unchecked",
                        borrowed(r.try_get_unchecked::<i64, _>(col)),
                    ),
                ];
                for (second, hit) in seconds {
                    if hit {
                        refused.push(format!("{col}/{label}: {first} then {second}"));
                    }
                }
            }
        }
    }
    // The probe still sees what it guards against.
    assert!(!refused.is_empty(), "no second read was refused");
    let unexpected: Vec<&String> = refused
        .iter()
        .filter(|h| h.contains(" then String") || h.contains(" then Vec<u8>"))
        .collect();
    assert!(unexpected.is_empty(), "refused text reads: {unexpected:#?}");
}

/// The fallback chains `row_to_json` reads SQLite cells with.
#[tokio::test]
async fn the_row_to_json_fallback_chains_are_never_refused() {
    for row in &rows().await {
        let label: String = row.get("label");
        let dec = row
            .try_get::<String, _>("n")
            .or_else(|_| row.try_get::<i64, _>("n").map(|n| n.to_string()))
            .or_else(|_| row.try_get::<f64, _>("n").map(|n| n.to_string()));
        let d = row
            .try_get::<chrono::NaiveDate, _>("d")
            .map(|d| d.to_string())
            .or_else(|_| row.try_get::<String, _>("d"));
        let dt = row
            .try_get::<chrono::DateTime<chrono::Utc>, _>("dt")
            .map(|d| d.to_rfc3339())
            .or_else(|_| row.try_get::<String, _>("dt"));
        let u = row
            .try_get::<uuid::Uuid, _>("u")
            .map(|u| u.to_string())
            .or_else(|_| row.try_get::<String, _>("u"));
        for r in [dec, d, dt, u] {
            assert!(!borrowed(r), "{label}: a fallback read was refused");
        }
    }
}
