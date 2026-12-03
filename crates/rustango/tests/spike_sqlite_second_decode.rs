//! SPIKE (sqlx 0.9): does a second `try_get` of one SQLite cell as another
//! type fail after a borrowing decode? Prints a matrix; asserts the chains
//! `row_to_json_sqlite` uses.
#![cfg(feature = "sqlite")]

use rustango::sql::sqlx::{self, sqlite::SqliteRow, Connection as _, Row as _};

const BORROWED: &str = "previously decoded as BLOB or TEXT";

async fn rows() -> Vec<SqliteRow> {
    let mut c = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (label TEXT, n NUMERIC, d DATE, dt DATETIME, u BLOB, b BOOLEAN)")
        .execute(&mut c)
        .await
        .unwrap();
    // One row per storage class we meet in practice.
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

fn tag<T>(r: Result<T, sqlx::Error>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) if e.to_string().contains(BORROWED) => "BORROWED",
        Err(_) => "err",
    }
}

macro_rules! first {
    ($row:expr, $col:expr, $t:ty) => {
        tag($row.try_get::<$t, _>($col))
    };
}

#[tokio::test]
async fn second_decode_matrix() {
    let all = rows().await;
    let mut borrowed_hits = Vec::new();
    for col in ["n", "d", "dt", "u", "b"] {
        for row in &all {
            let label: String = row.try_get("label").unwrap();
            // First decodes that borrow text/blob in sqlx-sqlite 0.9.
            let firsts: [(&str, Box<dyn Fn(&SqliteRow) -> &'static str>); 5] = [
                (
                    "NaiveDate",
                    Box::new(move |r| first!(r, col, chrono::NaiveDate)),
                ),
                (
                    "DateTime",
                    Box::new(move |r| first!(r, col, chrono::DateTime<chrono::Utc>)),
                ),
                ("Uuid", Box::new(move |r| first!(r, col, uuid::Uuid))),
                ("&str", Box::new(move |r| first!(r, col, &str))),
                ("Vec<u8>", Box::new(move |r| first!(r, col, Vec<u8>))),
            ];
            for (fname, f) in &firsts {
                // Fresh row copy per pair: borrow state lives on the row's value.
                let fresh = rows().await;
                let r = fresh
                    .iter()
                    .find(|r| r.get::<String, _>("label") == label)
                    .unwrap();
                let a = f(r);
                let seconds = [
                    ("String", tag(r.try_get::<String, _>(col))),
                    ("i64", tag(r.try_get::<i64, _>(col))),
                    ("f64", tag(r.try_get::<f64, _>(col))),
                    ("bool", tag(r.try_get::<bool, _>(col))),
                    ("i64 unchecked", tag(r.try_get_unchecked::<i64, _>(col))),
                ];
                for (sname, s) in seconds {
                    if s == "BORROWED" {
                        borrowed_hits.push(format!("{col}/{label}: {fname}={a} then {sname}"));
                    }
                }
            }
        }
    }
    eprintln!("BORROWED second decodes ({}):", borrowed_hits.len());
    for h in &borrowed_hits {
        eprintln!("  {h}");
    }
}

/// The exact fallbacks in `row_to_json_sqlite_with`.
#[tokio::test]
async fn row_to_json_chains_still_work() {
    for row in &rows().await {
        let label: String = row.get("label");
        // Decimal: String -> i64 -> f64.
        let dec = row
            .try_get::<String, _>("n")
            .or_else(|_| row.try_get::<i64, _>("n").map(|n| n.to_string()))
            .or_else(|_| row.try_get::<f64, _>("n").map(|n| n.to_string()));
        // Date / DateTime / Uuid: typed, then the text that is there.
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
        eprintln!(
            "{label}: decimal={:?} date={:?} dt={:?} uuid={:?}",
            dec.as_ref().map_err(|e| e.to_string()),
            d.as_ref().map_err(|e| e.to_string()),
            dt.as_ref().map_err(|e| e.to_string()),
            u.as_ref().map_err(|e| e.to_string()),
        );
        for r in [&dec, &d, &dt, &u] {
            if let Err(e) = r {
                assert!(!e.to_string().contains(BORROWED), "{label}: {e}");
            }
        }
    }
}
