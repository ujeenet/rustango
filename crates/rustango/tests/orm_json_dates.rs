//! ORM JSON + date behaviour — execution-based verification.
//! Scenario groups G (JSON-column lookups) + H (date transforms,
//! `.dates()` / `.datetimes()`).
//!
//! Scenarios covered:
//! - `data__meta__kind` nested key traversal
//! - `data__items__0__name` key + array-index traversal
//! - JSON array length lookup (`tags__len__gte` shape)
//! - negative array indexing — PG (native) + SQLite (`$[#-1]` anchor,
//!   #1027); MySQL's `$[N]` path syntax genuinely can't express it
//!   (documented rejection)
//! - `created__year__gte` / `__month` / `__quarter`
//!   date-transform chains
//! - `.dates("created", "month")` / `.datetimes("created", "hour")`
//!   truncation querysets

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mysql"))]
mod scenarios {
    use rustango::core::funcs::{json_array_length, json_path, json_path_indexed};
    use rustango::core::{Expr, JsonAs, JsonPathStep, Op, SqlValue, WhereExpr, F};
    use rustango::query::{DateKind, DateTimeKind};
    use rustango::sql::{
        fetch_dates_pool, fetch_datetimes_pool, raw_execute_pool, ExecError, FetcherPool as _,
        Pool, SqlError,
    };
    use rustango::Model;

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "d6jd_doc")]
    #[allow(dead_code)]
    pub struct Doc {
        #[rustango(primary_key)]
        pub id: i64,
        pub data: serde_json::Value,
        pub created: chrono::DateTime<chrono::Utc>,
    }

    pub async fn seed(pool: &Pool) {
        for sql in [
            r#"INSERT INTO d6jd_doc (id, data, created) VALUES (1, '{"meta":{"kind":"post"},"items":[{"name":"x"},{"name":"y"}],"tags":["a","b","c"]}', '2024-03-15 10:30:00')"#,
            r#"INSERT INTO d6jd_doc (id, data, created) VALUES (2, '{"meta":{"kind":"page"},"items":[{"name":"z"}],"tags":["a"]}', '2024-03-15 14:00:00')"#,
            r#"INSERT INTO d6jd_doc (id, data, created) VALUES (3, '{"meta":{"kind":"post"},"items":[{"name":"w"}],"tags":["a","b"]}', '2025-07-01 09:00:00')"#,
        ] {
            raw_execute_pool(sql, vec![], pool).await.expect("seed");
        }
    }

    fn ids(rows: Vec<Doc>) -> Vec<i64> {
        let mut ids: Vec<i64> = rows.into_iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids
    }

    /// `data__meta__kind = "post"` — nested object keys,
    /// compared as text (`->>` / `JSON_UNQUOTE(JSON_EXTRACT(...))` /
    /// `json_extract`).
    pub async fn check_nested_key_traversal(pool: &Pool) {
        let rows: Vec<Doc> = Doc::objects()
            .where_raw(WhereExpr::ExprCompare {
                lhs: json_path(F("data"), &["meta", "kind"], JsonAs::Text),
                op: Op::Eq,
                rhs: Expr::Literal(SqlValue::String("post".into())),
            })
            .fetch(pool)
            .await
            .expect("nested key traversal");
        assert_eq!(ids(rows), vec![1, 3]);
    }

    /// `data__items__0__name = "x"` — key + array index.
    pub async fn check_key_index_traversal(pool: &Pool) {
        let rows: Vec<Doc> = Doc::objects()
            .where_raw(WhereExpr::ExprCompare {
                lhs: json_path_indexed(
                    F("data"),
                    [
                        JsonPathStep::Key("items".into()),
                        JsonPathStep::Index(0),
                        JsonPathStep::Key("name".into()),
                    ],
                    JsonAs::Text,
                ),
                op: Op::Eq,
                rhs: Expr::Literal(SqlValue::String("x".into())),
            })
            .fetch(pool)
            .await
            .expect("key+index traversal");
        assert_eq!(ids(rows), vec![1]);
    }

    /// `has_key` and friends match a literal top-level key, not a path.
    #[allow(dead_code)] // SQLite has no JSON key operators
    pub async fn check_has_key_is_literal(pool: &Pool) {
        Doc {
            id: 4,
            data: serde_json::json!({"first-name": 1, "2fa": 2, "a": {"b": 3}, "q\"x": 4}),
            created: chrono::Utc::now(),
        }
        .insert(pool)
        .await
        .expect("seed");
        use rustango::core::Column as _;
        let cases = [
            ("has 2fa", Doc::data.json_has_key("2fa"), vec![4]),
            ("has q\"x", Doc::data.json_has_key("q\"x"), vec![4]),
            ("has a.b", Doc::data.json_has_key("a.b"), vec![]),
            ("has *", Doc::data.json_has_key("*"), vec![]),
            (
                "any",
                Doc::data.json_has_any_key(["first-name", "zz"]),
                vec![4],
            ),
            ("any *", Doc::data.json_has_any_key(["*"]), vec![]),
            (
                "all",
                Doc::data.json_has_all_keys(["first-name", "2fa"]),
                vec![4],
            ),
            (
                "all a.b",
                Doc::data.json_has_all_keys(["first-name", "a.b"]),
                vec![],
            ),
        ];
        for (label, filter, want) in cases {
            let rows: Vec<Doc> = Doc::objects()
                .where_(filter)
                .fetch(pool)
                .await
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(ids(rows), want, "{label}");
        }
    }

    /// `filter_op(.., Op::JsonHasKey, key)` takes a text key on a JSON column.
    #[allow(dead_code)] // SQLite has no JSON key operators
    pub async fn check_filter_op_has_key(pool: &Pool) {
        let rows: Vec<Doc> = Doc::objects()
            .filter_op("data", Op::JsonHasKey, "items")
            .fetch(pool)
            .await
            .expect("filter_op JsonHasKey");
        assert_eq!(ids(rows), vec![1, 2, 3]);
    }

    /// JSON array length — docs with at least two tags.
    pub async fn check_json_array_length(pool: &Pool) {
        let rows: Vec<Doc> = Doc::objects()
            .where_raw(WhereExpr::ExprCompare {
                lhs: json_array_length(json_path(F("data"), &["tags"], JsonAs::Json)),
                op: Op::Gte,
                rhs: Expr::Literal(SqlValue::I64(2)),
            })
            .fetch(pool)
            .await
            .expect("json_array_length");
        assert_eq!(ids(rows), vec![1, 3]);
    }

    /// Negative array index (`data__tags__-1`). PG (native `-> -1`) and
    /// SQLite (the `$[#-1]` from-the-end anchor, #1027) both
    /// resolve it; MySQL's `$[N]` path grammar has no negative form, so
    /// it stays a documented rejection.
    pub async fn check_negative_index_dialect_matrix(pool: &Pool) {
        let qs = || {
            Doc::objects().where_raw(WhereExpr::ExprCompare {
                lhs: json_path_indexed(
                    F("data"),
                    [JsonPathStep::Key("tags".into()), JsonPathStep::Index(-1)],
                    JsonAs::Text,
                ),
                op: Op::Eq,
                rhs: Expr::Literal(SqlValue::String("c".into())),
            })
        };
        if matches!(
            pool.dialect().kind(),
            rustango::sql::DialectKind::Postgres | rustango::sql::DialectKind::Sqlite
        ) {
            let rows: Vec<Doc> = qs()
                .fetch(pool)
                .await
                .expect("negative index (PG / SQLite)");
            assert_eq!(ids(rows), vec![1], "row 1's last tag is \"c\"");
        } else {
            // MySQL only — `$[N]` has no negative form upstream.
            let err = qs()
                .fetch(pool)
                .await
                .map(|rows: Vec<Doc>| rows.len())
                .expect_err("negative index must be rejected on MySQL");
            match err {
                ExecError::Sql(SqlError::OpNotSupportedInDialect { op, dialect, .. }) => {
                    assert!(
                        op.contains("negative"),
                        "error should mention negative indices: {op}"
                    );
                    assert_eq!(dialect, "mysql");
                }
                other => panic!("expected OpNotSupportedInDialect on MySQL, got {other:?}"),
            }
        }
    }

    /// `created__year__gte = 2025` and
    /// `created__month = 3` — date-transform lookups with and
    /// without trailing comparisons.
    pub async fn check_date_transform_chains(pool: &Pool) {
        let rows: Vec<Doc> = Doc::objects()
            .filter("created__year__gte", 2025_i64)
            .fetch(pool)
            .await
            .expect("__year__gte");
        assert_eq!(ids(rows), vec![3]);

        let rows: Vec<Doc> = Doc::objects()
            .filter("created__month", 3_i64)
            .fetch(pool)
            .await
            .expect("__month");
        assert_eq!(ids(rows), vec![1, 2]);
    }

    /// `filter(created__quarter=N)` across all three dialects. PG/MySQL
    /// have native QUARTER extraction; SQLite synthesizes it from the
    /// month (`((month + 2) / 3)`). Issue #1037 — was a
    /// SQLite gap-pin, now uniform.
    pub async fn check_quarter_dialect_matrix(pool: &Pool) {
        // March (rows 1+2) is Q1 on every backend.
        let q1 = Doc::objects()
            .filter("created__quarter", 1_i64)
            .fetch(pool)
            .await
            .expect("__quarter Q1");
        assert_eq!(ids(q1), vec![1, 2], "March is Q1");

        // July (row 3, seeded 2025-07-01) is Q3 — guards the arithmetic
        // off-by-one in the SQLite synthesis.
        let q3 = Doc::objects()
            .filter("created__quarter", 3_i64)
            .fetch(pool)
            .await
            .expect("__quarter Q3");
        assert_eq!(ids(q3), vec![3], "July is Q3");
    }

    /// `.dates("created", "month")` — distinct truncated
    /// dates, ascending, plus `order_desc` reversal.
    pub async fn check_dates_truncation(pool: &Pool) {
        let months = fetch_dates_pool(Doc::objects().dates("created", DateKind::Month), pool)
            .await
            .expect("dates(month)");
        let rendered: Vec<String> = months.iter().map(|d| d.to_string()).collect();
        assert_eq!(rendered, vec!["2024-03-01", "2025-07-01"]);

        let desc = fetch_dates_pool(
            Doc::objects()
                .dates("created", DateKind::Month)
                .order_desc(true),
            pool,
        )
        .await
        .expect("dates(month) desc");
        let rendered_desc: Vec<String> = desc.iter().map(|d| d.to_string()).collect();
        assert_eq!(rendered_desc, vec!["2025-07-01", "2024-03-01"]);
    }

    /// `.datetimes("created", "hour")` — distinct truncated
    /// timestamps.
    pub async fn check_datetimes_truncation(pool: &Pool) {
        let hours = fetch_datetimes_pool(
            Doc::objects().datetimes("created", DateTimeKind::Hour),
            pool,
        )
        .await
        .expect("datetimes(hour)");
        let rendered: Vec<String> = hours
            .iter()
            .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
            .collect();
        assert_eq!(
            rendered,
            vec!["2024-03-15 10:00", "2024-03-15 14:00", "2025-07-01 09:00"]
        );
    }
}

// ------------------------------------------------------------- Postgres

#[cfg(feature = "postgres")]
mod pg_live {
    use std::sync::OnceLock;

    use rustango::sql::{sqlx, Pool};
    use tokio::sync::Mutex;

    use super::scenarios;

    fn live_lock() -> &'static Mutex<()> {
        static M: OnceLock<Mutex<()>> = OnceLock::new();
        M.get_or_init(|| Mutex::new(()))
    }

    async fn fresh_pool() -> Option<Pool> {
        // Absent means "not configured for PG" and skips. Set-but-
        // unreachable is a broken database and must fail: `.ok()?` made
        // the two the same outcome, so this suite reported green
        // against a port nothing was listening on (#1434).
        let url = std::env::var("DATABASE_URL").ok()?;
        let pg = rustango::sql::PgPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}"));
        for sql in [
            r#"DROP TABLE IF EXISTS "d6jd_doc" CASCADE"#,
            r#"CREATE TABLE "d6jd_doc" (
                "id" BIGINT PRIMARY KEY,
                "data" JSONB NOT NULL,
                "created" TIMESTAMPTZ NOT NULL
            )"#,
        ] {
            sqlx::query(sql).execute(&pg).await.unwrap();
        }
        Some(Pool::Postgres(pg))
    }

    macro_rules! pg_case {
        ($name:ident) => {
            #[tokio::test]
            async fn $name() {
                let _g = live_lock().lock().await;
                let Some(pool) = fresh_pool().await else {
                    eprintln!("DATABASE_URL not set — skipping the PG arm of this scenario");
                    return;
                };
                scenarios::seed(&pool).await;
                scenarios::$name(&pool).await;
            }
        };
    }

    pg_case!(check_nested_key_traversal);
    pg_case!(check_key_index_traversal);
    pg_case!(check_json_array_length);
    pg_case!(check_negative_index_dialect_matrix);
    pg_case!(check_date_transform_chains);
    pg_case!(check_quarter_dialect_matrix);
    pg_case!(check_dates_truncation);
    pg_case!(check_datetimes_truncation);
    pg_case!(check_has_key_is_literal);
    pg_case!(check_filter_op_has_key);
}

// --------------------------------------------------------------- SQLite

#[cfg(feature = "sqlite")]
mod sqlite_live {
    use rustango::sql::{sqlx, Pool};

    use super::scenarios;

    async fn fresh_pool() -> Pool {
        let sq = rustango::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("sqlite mem pool");
        sqlx::query(
            "CREATE TABLE d6jd_doc (
                id INTEGER PRIMARY KEY,
                data TEXT NOT NULL,
                created TEXT NOT NULL
            )",
        )
        .execute(&sq)
        .await
        .expect("ddl");
        Pool::Sqlite(sq)
    }

    macro_rules! sqlite_case {
        ($name:ident) => {
            #[tokio::test]
            async fn $name() {
                let pool = fresh_pool().await;
                scenarios::seed(&pool).await;
                scenarios::$name(&pool).await;
            }
        };
    }

    sqlite_case!(check_nested_key_traversal);
    sqlite_case!(check_key_index_traversal);
    sqlite_case!(check_json_array_length);
    sqlite_case!(check_negative_index_dialect_matrix);
    sqlite_case!(check_date_transform_chains);
    sqlite_case!(check_quarter_dialect_matrix);
    sqlite_case!(check_dates_truncation);
    sqlite_case!(check_datetimes_truncation);
}

// ---------------------------------------------------------------- MySQL

#[cfg(feature = "mysql")]
mod mysql_live {
    use std::sync::OnceLock;

    use rustango::sql::{sqlx, Pool};
    use tokio::sync::Mutex;

    use super::scenarios;

    fn live_lock() -> &'static Mutex<()> {
        static M: OnceLock<Mutex<()>> = OnceLock::new();
        M.get_or_init(|| Mutex::new(()))
    }

    async fn fresh_pool() -> Option<Pool> {
        // Absent means "not configured for MySQL" and skips.
        // Set-but-unreachable is a broken database and must fail —
        // same reasoning as the PG arm above (#1434).
        let url = std::env::var("MYSQL_TEST_URL").ok()?;
        let my = rustango::sql::MySqlPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("MYSQL_TEST_URL is set but unreachable ({url}): {e}"));
        for sql in [
            "DROP TABLE IF EXISTS d6jd_doc",
            "CREATE TABLE d6jd_doc (
                id BIGINT PRIMARY KEY,
                data JSON NOT NULL,
                created TIMESTAMP NOT NULL
            )",
        ] {
            sqlx::query(sql).execute(&my).await.unwrap();
        }
        Some(Pool::Mysql(my))
    }

    macro_rules! mysql_case {
        ($name:ident) => {
            #[tokio::test]
            async fn $name() {
                let _g = live_lock().lock().await;
                let Some(pool) = fresh_pool().await else {
                    eprintln!("MYSQL_TEST_URL unset — skipping the MySQL arm of this scenario");
                    return;
                };
                scenarios::seed(&pool).await;
                scenarios::$name(&pool).await;
            }
        };
    }

    mysql_case!(check_nested_key_traversal);
    mysql_case!(check_key_index_traversal);
    mysql_case!(check_json_array_length);
    mysql_case!(check_negative_index_dialect_matrix);
    mysql_case!(check_date_transform_chains);
    mysql_case!(check_quarter_dialect_matrix);
    mysql_case!(check_dates_truncation);
    mysql_case!(check_datetimes_truncation);
    mysql_case!(check_has_key_is_literal);
    mysql_case!(check_filter_op_has_key);
}
