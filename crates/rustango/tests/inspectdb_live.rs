#![cfg(all(feature = "manage", feature = "postgres"))]
//! Live test for `manage inspectdb` (roadmap #1, v0.30.13).
//!
//! Creates a fixture table set in the test DB, runs the inspectdb
//! verb against it, asserts the emitted source code includes the
//! right `#[derive(Model)]` blocks with correct attributes.
//!
//! Reads `DATABASE_URL`. Skips silently when unset.
//!
//! Run: `DATABASE_URL=... cargo test --test inspectdb_live -- --test-threads=1`

use rustango::manage::migrate;
use rustango::sql::{sqlx, PgPool, Pool};
use std::env;
use std::path::Path;

use tokio::sync::Mutex;

/// Suite-wide lock. Every test in this file resets shared tables (via
/// DROP/CREATE or `drop_all`); under cargo's default parallel harness
/// two tests would race on PG's `pg_type_typname_nsp_index` /
/// `pg_class_relname_nsp_index` system-catalog uniques when both try
/// to CREATE/DROP at once.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

async fn pool() -> Option<PgPool> {
    let url = env::var("DATABASE_URL").ok()?;
    Some(PgPool::connect(&url).await.unwrap())
}

async fn fresh_fixture(pool: &PgPool) {
    // Drop in dependency order so the FK doesn't block.
    for tbl in ["inspectdb_post", "inspectdb_author"] {
        rustango::testkit::sql::query(&format!("DROP TABLE IF EXISTS {tbl} CASCADE"))
            .execute(pool)
            .await
            .unwrap();
    }
    // Author: BIGSERIAL PK + varchar(80) name + nullable bio +
    // default-now created_at. Exercises Auto<i64>, max_length,
    // Option<T>, and DEFAULT.
    sqlx::query(
        r#"CREATE TABLE inspectdb_author (
            id         BIGSERIAL PRIMARY KEY,
            name       VARCHAR(80) NOT NULL,
            bio        TEXT NULL,
            joined_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            status     VARCHAR(20) NOT NULL DEFAULT 'pending'
        )"#,
    )
    .execute(pool)
    .await
    .unwrap();
    // Post: FK to author + uuid + jsonb + bool. Exercises FK
    // attribute, Uuid, JSON value, and bool.
    sqlx::query(
        r#"CREATE TABLE inspectdb_post (
            id           BIGSERIAL PRIMARY KEY,
            author_id    BIGINT NOT NULL REFERENCES inspectdb_author(id),
            slug         VARCHAR(120) NOT NULL,
            published    BOOLEAN NOT NULL DEFAULT FALSE,
            metadata     JSONB NULL,
            external_id  UUID NULL
        )"#,
    )
    .execute(pool)
    .await
    .unwrap();
}

/// Run `inspectdb` end-to-end and assert the emitted code carries
/// every attribute we expect for the fixture's columns. Goes
/// through `manage::migrate::run` (the same dispatcher the CLI
/// uses) rather than calling the inspectdb function directly, so
/// the verb wiring is validated too.
#[tokio::test]
async fn inspectdb_emits_models_for_fixture_tables() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    fresh_fixture(&pool).await;

    let mut buf: Vec<u8> = Vec::new();
    let pool_enum: Pool = pool.clone().into();
    migrate::run_with_writer(
        &pool_enum,
        Path::new("/tmp/_inspectdb_unused"),
        vec![
            "inspectdb".into(),
            "--table".into(),
            "inspectdb_author".into(),
        ],
        &mut buf,
    )
    .await
    .expect("inspectdb verb succeeds");
    let out = String::from_utf8(buf).unwrap();

    // Header + struct shape.
    assert!(
        out.contains("Auto-emitted by `manage inspectdb`"),
        "missing header, got: {out}"
    );
    assert!(
        out.contains("pub struct InspectdbAuthor"),
        "PascalCased struct name missing, got: {out}"
    );
    assert!(
        out.contains(r#"#[rustango(table = "inspectdb_author")]"#),
        "table attr missing, got: {out}"
    );

    // Column-by-column attributes.
    assert!(
        out.contains("pub id: Auto<i64>"),
        "BIGSERIAL PK should map to Auto<i64>, got: {out}"
    );
    assert!(out.contains("primary_key"), "PK attr missing");
    assert!(
        out.contains("max_length = 80"),
        "varchar(80) max_length missing, got: {out}"
    );
    assert!(
        out.contains("pub name: String"),
        "name field shape wrong, got: {out}"
    );
    assert!(
        out.contains("pub bio: Option<String>"),
        "nullable text → Option<String>, got: {out}"
    );
    assert!(
        out.contains("pub joined_at: chrono::DateTime<chrono::Utc>"),
        "timestamptz mapping wrong, got: {out}"
    );
    assert!(
        out.contains(r#"default = "'pending'""#),
        "varchar default should be echoed (typecast stripped), got: {out}"
    );
    // nextval default should NOT appear (implied by Auto<T>).
    assert!(
        !out.contains("nextval"),
        "nextval default leaked through, got: {out}"
    );
}

/// PG's information_schema hides constraints from a SELECT-only role;
/// the pk must still be found (dumpdata pages by it).
#[tokio::test]
async fn inspectdb_finds_the_pk_as_a_select_only_role() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    fresh_fixture(&pool).await;
    for sql in [
        "DROP OWNED BY rustango_ro_pk",
        "DROP ROLE IF EXISTS rustango_ro_pk",
    ] {
        let _ = sqlx::query(sql).execute(&pool).await;
    }
    for sql in [
        "CREATE ROLE rustango_ro_pk LOGIN PASSWORD 'ro'",
        "GRANT SELECT ON inspectdb_author TO rustango_ro_pk",
        "CREATE VIEW inspectdb_names AS SELECT name FROM inspectdb_author",
        "GRANT SELECT ON inspectdb_names TO rustango_ro_pk",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let url = env::var("DATABASE_URL").unwrap();
    let host = url.rsplit_once('@').map_or(url.as_str(), |(_, h)| h);
    let ro = Pool::connect(&format!("postgres://rustango_ro_pk:ro@{host}"))
        .await
        .unwrap();
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &ro,
        Path::new("/tmp/_inspectdb_unused"),
        vec![
            "inspectdb".into(),
            "--table".into(),
            "inspectdb_author".into(),
        ],
        &mut buf,
    )
    .await
    .expect("inspectdb as a read-only role");
    // The definition of a view it does not own reads as NULL.
    let view = inspected(&ro, "inspectdb_names").await;
    ro.close().await;
    for sql in ["DROP OWNED BY rustango_ro_pk", "DROP ROLE rustango_ro_pk"] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let out = String::from_utf8(buf).unwrap();
    assert!(out.contains("primary_key"), "pk not found: {out}");
    assert!(view.contains("pub struct InspectdbNames"), "{view}");
}

/// inspectdb on the FK-bearing table emits `fk = "..."` on the
/// FK column + maps uuid + jsonb correctly.
#[tokio::test]
async fn inspectdb_emits_fk_uuid_and_jsonb_correctly() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    fresh_fixture(&pool).await;

    let mut buf: Vec<u8> = Vec::new();
    let pool_enum: Pool = pool.clone().into();
    migrate::run_with_writer(
        &pool_enum,
        Path::new("/tmp/_inspectdb_unused"),
        vec![
            "inspectdb".into(),
            "--table".into(),
            "inspectdb_post".into(),
        ],
        &mut buf,
    )
    .await
    .expect("inspectdb verb succeeds");
    let out = String::from_utf8(buf).unwrap();

    assert!(
        out.contains(r#"fk = "inspectdb_author""#),
        "FK attr missing, got: {out}"
    );
    assert!(
        out.contains("pub author_id: i64"),
        "FK col is non-null bigint → i64, got: {out}"
    );
    assert!(
        out.contains("pub published: bool"),
        "bool not null mapped wrong, got: {out}"
    );
    assert!(
        out.contains("pub metadata: Option<serde_json::Value>"),
        "nullable jsonb → Option<Value>, got: {out}"
    );
    assert!(
        out.contains("pub external_id: Option<uuid::Uuid>"),
        "nullable uuid → Option<Uuid>, got: {out}"
    );
}

/// `--schema` arg gets routed through; an empty/unknown schema
/// returns the "no tables found" comment without crashing.
#[tokio::test]
async fn inspectdb_unknown_schema_emits_friendly_comment() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };

    let mut buf: Vec<u8> = Vec::new();
    let pool_enum: Pool = pool.clone().into();
    migrate::run_with_writer(
        &pool_enum,
        Path::new("/tmp/_inspectdb_unused"),
        vec![
            "inspectdb".into(),
            "--schema".into(),
            "no_such_schema_inspect".into(),
        ],
        &mut buf,
    )
    .await
    .expect("inspectdb succeeds even on empty schema");
    let out = String::from_utf8(buf).unwrap();
    assert!(
        out.contains("no tables or views found"),
        "expected friendly empty-schema comment, got: {out}"
    );
}

/// View-walking on PG. Creates a view alongside
/// the table fixture, runs inspectdb, asserts the view emission
/// carries the `view` marker plus the view definition in the doc
/// comment.
#[tokio::test]
async fn inspectdb_emits_view_with_marker_and_definition_on_pg() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    fresh_fixture(&pool).await;
    sqlx::query("DROP VIEW IF EXISTS inspectdb_published_posts")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE VIEW inspectdb_published_posts AS
            SELECT id, author_id, slug FROM inspectdb_post WHERE published = true",
    )
    .execute(&pool)
    .await
    .unwrap();

    let mut buf: Vec<u8> = Vec::new();
    let pool_enum: Pool = pool.clone().into();
    migrate::run_with_writer(
        &pool_enum,
        Path::new("/tmp/_inspectdb_unused"),
        vec!["inspectdb".into()],
        &mut buf,
    )
    .await
    .expect("inspectdb succeeds");
    let out = String::from_utf8(buf).unwrap();

    assert!(
        out.contains("pub struct InspectdbPublishedPosts"),
        "view should emit a PascalCased struct, got:\n{out}"
    );
    assert!(
        out.contains(r#"#[rustango(table = "inspectdb_published_posts", view)]"#),
        "view emission must carry the `view` marker, got:\n{out}"
    );
    assert!(
        out.contains("```sql"),
        "view definition should land in a fenced ```sql block, got:\n{out}"
    );

    // Cleanup so the next test that uses fresh_fixture isn't blocked
    // by the dependent view.
    sqlx::query("DROP VIEW IF EXISTS inspectdb_published_posts")
        .execute(&pool)
        .await
        .unwrap();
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

/// A foreign key names its column when that is not `id`, a decimal its size.
#[tokio::test]
async fn inspectdb_names_the_target_column_and_the_decimal_size() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    for sql in [
        "DROP TABLE IF EXISTS inspectdb_line, inspectdb_order CASCADE",
        "CREATE TABLE inspectdb_order (id BIGSERIAL PRIMARY KEY, code UUID NOT NULL UNIQUE, \
         a INT NOT NULL, b INT NOT NULL, UNIQUE (a, b))",
        "CREATE TABLE inspectdb_line (id BIGSERIAL PRIMARY KEY, \
         order_code UUID NOT NULL REFERENCES inspectdb_order(code), \
         x INT NOT NULL, y INT NOT NULL, price NUMERIC(12, 3) NOT NULL, \
         FOREIGN KEY (x, y) REFERENCES inspectdb_order(a, b))",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let out = inspected(&pool.clone().into(), "inspectdb_line").await;
    sqlx::query("DROP TABLE inspectdb_line, inspectdb_order")
        .execute(&pool)
        .await
        .unwrap();
    for want in [
        r#"fk = "inspectdb_order", on = "code""#,
        // Each column of a composite key keeps its own partner.
        r#"fk = "inspectdb_order", on = "a""#,
        r#"fk = "inspectdb_order", on = "b""#,
        "max_digits = 12, decimal_places = 3",
    ] {
        assert!(out.contains(want), "missing `{want}` in:\n{out}");
    }
}
