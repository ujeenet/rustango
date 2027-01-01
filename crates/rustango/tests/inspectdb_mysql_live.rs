#![cfg(feature = "mysql")]
//! MySQL parity for `manage inspectdb`. Mirrors
//! `inspectdb_sqlite_live.rs`.
//!
//! Reads `MYSQL_TEST_URL`. Tests skip silently when unset.

use rustango::manage::migrate;
use std::path::Path;
use std::sync::OnceLock;
use tokio::sync::Mutex;

use rustango::sql::Pool;
use rustango::testkit;

fn serial_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn make_pool() -> Option<Pool> {
    let url = std::env::var("MYSQL_TEST_URL").ok()?;
    let pool = rustango::sql::MySqlPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("mysql connect");

    // Drop child first so the FK constraint doesn't prevent the parent
    // drop from succeeding.
    let _ = sqlx::query("DROP TABLE IF EXISTS `posts`")
        .execute(&pool)
        .await;
    let _ = sqlx::query("DROP TABLE IF EXISTS `authors`")
        .execute(&pool)
        .await;

    sqlx::query(
        "CREATE TABLE `authors` (
            `id`   BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
            `name` VARCHAR(80) NOT NULL,
            `bio`  TEXT
         )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE `posts` (
            `id`        BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
            `author_id` BIGINT NOT NULL,
            `title`     VARCHAR(200) NOT NULL,
            `published` TINYINT(1) NOT NULL DEFAULT 0,
            CONSTRAINT `fk_posts_author` FOREIGN KEY (`author_id`) REFERENCES `authors`(`id`)
         )",
    )
    .execute(&pool)
    .await
    .unwrap();

    Some(Pool::Mysql(pool))
}

#[tokio::test]
async fn inspectdb_emits_model_with_auto_pk_max_length_and_fk_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = make_pool().await else {
        return;
    };
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec!["inspectdb".to_owned()],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd");
    let out = String::from_utf8(buf).expect("utf8 output");

    assert!(
        out.contains("pub struct Authors"),
        "expected `pub struct Authors`, got:\n{out}"
    );
    assert!(
        out.contains("pub id: Auto<i64>"),
        "expected Auto<i64> PK on authors, got:\n{out}"
    );
    assert!(
        out.contains("max_length = 80"),
        "expected `max_length = 80` for authors.name, got:\n{out}"
    );
    assert!(
        out.contains("pub bio: Option<String>"),
        "expected `Option<String>` for nullable bio, got:\n{out}"
    );

    assert!(
        out.contains("pub struct Posts"),
        "expected `pub struct Posts`, got:\n{out}"
    );
    assert!(
        out.contains(r#"fk = "authors""#),
        "expected `fk = \"authors\"` on posts.author_id, got:\n{out}"
    );
    assert!(
        out.contains("pub author_id: i64"),
        "expected non-null author_id i64, got:\n{out}"
    );
    assert!(
        out.contains("max_length = 200"),
        "expected `max_length = 200` for posts.title, got:\n{out}"
    );
}

#[tokio::test]
async fn inspectdb_filters_by_table_flag_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = make_pool().await else {
        return;
    };
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec![
            "inspectdb".to_owned(),
            "--table".to_owned(),
            "authors".to_owned(),
        ],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd --table");
    let out = String::from_utf8(buf).expect("utf8 output");
    assert!(
        out.contains("pub struct Authors"),
        "expected Authors when --table=authors, got:\n{out}"
    );
    assert!(
        !out.contains("pub struct Posts"),
        "did NOT expect Posts when filtered to authors, got:\n{out}"
    );
}

/// Types come from `COLUMN_TYPE`, defaults become SQL, names become
/// identifiers.
#[tokio::test]
async fn inspectdb_reads_column_type_and_quotes_defaults_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = make_pool().await else {
        return;
    };
    let my = pool.as_mysql().expect("mysql pool").clone();
    let _ = sqlx::query("DROP TABLE IF EXISTS `insp_coltype`")
        .execute(&my)
        .await;
    sqlx::query(
        r#"CREATE TABLE `insp_coltype` (
            `id` INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
            `flag` TINYINT(1) NOT NULL DEFAULT 0,
            `small` TINYINT NOT NULL DEFAULT 3,
            `big` BIGINT UNSIGNED NULL,
            `status` VARCHAR(20) NOT NULL DEFAULT 'pending',
            `quoted` VARCHAR(20) NOT NULL DEFAULT 'it''s "x" \\ y',
            `created` DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            `u` CHAR(36) NOT NULL DEFAULT (uuid()),
            `j` JSON NOT NULL DEFAULT ('{"a": "it''s"}'),
            `OrderDate` DATE NULL
         )"#,
    )
    .execute(&my)
    .await
    .unwrap();
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec!["inspectdb".into(), "--table".into(), "insp_coltype".into()],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd");
    let _ = sqlx::query("DROP TABLE `insp_coltype`").execute(&my).await;
    let out = String::from_utf8(buf).expect("utf8 output");
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(&my)
        .await
        .unwrap();
    let maria = version.contains("MariaDB");
    for want in [
        "pub id: Auto<i64>",
        "pub flag: bool",
        "pub small: i16",
        "pub big: Option<i64>",
        r#"default = "'pending'""#,
        // MySQL reads `\` in a literal as an escape, so it is doubled.
        r#"default = "'it''s \"x\" \\\\ y'""#,
        r#"default = "CURRENT_TIMESTAMP""#,
        r#"default = "(uuid())""#,
        // No catalog escapes or `_utf8mb4` introducer, which would not parse.
        // MariaDB keeps a JSON default as a plain literal, MySQL as an expression.
        if maria {
            r#"default = "'{\"a\": \"it\\'s\"}'""#
        } else {
            r#"default = "('{\"a\": \"it\\'s\"}')""#
        },
        r#"#[rustango(column = "OrderDate")]"#,
        "pub orderdate: Option<chrono::NaiveDate>",
    ] {
        assert!(out.contains(want), "missing `{want}` in:\n{out}");
    }
    assert!(
        out.contains(r#"default = "0""#),
        "numeric default stays bare:\n{out}"
    );
}

/// View-walking on MySQL. Creates a view over
/// `posts`, runs inspectdb, asserts the view emission carries the
/// `view` marker and the view body lands in the doc comment.
#[tokio::test]
async fn inspectdb_emits_view_with_marker_and_definition_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = make_pool().await else {
        return;
    };
    let pool_inner = pool.as_mysql().expect("mysql pool").clone();
    let _ = sqlx::query("DROP VIEW IF EXISTS `published_posts`")
        .execute(&pool_inner)
        .await;
    sqlx::query(
        "CREATE VIEW `published_posts` AS
            SELECT `id`, `author_id`, `title` FROM `posts` WHERE `published` = 1",
    )
    .execute(&pool_inner)
    .await
    .unwrap();

    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec!["inspectdb".to_owned()],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd");
    let out = String::from_utf8(buf).expect("utf8 output");

    assert!(
        out.contains("pub struct PublishedPosts"),
        "expected `pub struct PublishedPosts` (view), got:\n{out}"
    );
    assert!(
        out.contains(r#"#[rustango(table = "published_posts", view)]"#),
        "view emission must carry the `view` marker, got:\n{out}"
    );
    assert!(
        out.contains("```sql"),
        "view definition should land in a fenced ```sql block, got:\n{out}"
    );

    // Cleanup so a re-run of `make_pool` (which drops only tables)
    // doesn't trip over a stale dependent view.
    let _ = sqlx::query("DROP VIEW IF EXISTS `published_posts`")
        .execute(&pool_inner)
        .await;
}

/// `inspectdb --table <table>`'s output.
async fn inspected(pool: &Pool, table: &str) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let args = vec!["inspectdb".into(), "--table".into(), table.to_owned()];
    migrate::run_with_writer(pool, Path::new("./migrations"), args, &mut buf)
        .await
        .expect("inspectdb_cmd --table");
    String::from_utf8(buf).expect("utf8 output")
}

/// A foreign key names its column when that is not `id`; a hidden key still
/// numbers itself.
#[tokio::test]
async fn inspectdb_names_the_target_column_and_a_hidden_key_on_mysql() {
    let _serial = serial_lock().lock().await;
    let Some(pool) = make_pool().await else {
        return;
    };
    let my = pool.as_mysql().expect("mysql pool").clone();
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(&my)
        .await
        .unwrap();
    // MariaDB has no hidden primary key.
    let hidden = if version.contains("MariaDB") {
        ""
    } else {
        "INVISIBLE"
    };
    for sql in [
        "DROP TABLE IF EXISTS `insp_line`".to_owned(),
        "DROP TABLE IF EXISTS `insp_order`".to_owned(),
        format!(
            "CREATE TABLE `insp_order` (`id` BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY {hidden}, \
             `code` VARCHAR(20) NOT NULL UNIQUE)"
        ),
        "CREATE TABLE `insp_line` (`id` BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, \
         `order_code` VARCHAR(20) NOT NULL, `price` DECIMAL(12, 3) NOT NULL, \
         FOREIGN KEY (`order_code`) REFERENCES `insp_order`(`code`))"
            .to_owned(),
    ] {
        testkit::sql::query(&sql).execute(&my).await.unwrap();
    }
    let line = inspected(&pool, "insp_line").await;
    let order = inspected(&pool, "insp_order").await;
    for table in ["insp_line", "insp_order"] {
        let sql = format!("DROP TABLE `{table}`");
        testkit::sql::query(&sql).execute(&my).await.unwrap();
    }
    for want in [
        r#"fk = "insp_order", on = "code""#,
        "max_digits = 12, decimal_places = 3",
    ] {
        assert!(line.contains(want), "missing `{want}` in:\n{line}");
    }
    assert!(order.contains("pub id: Auto<i64>"), "{order}");
}
