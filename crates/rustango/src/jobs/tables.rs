//! The job tables as the ORM sees them, and what `migrate` makes of them.
//!
//! Never registered as models: a database may lack the newer columns until
//! its next `migrate`, so each query names the columns [`super::pg`] found.

use super::pg::{Carried, GATE_TABLE};
use crate::core::{
    framework_table, Expr, FieldSchema, FieldType, Filter, InsertQuery, ModelSchema, Op,
    OrderClause, OrderItem, SelectQuery, SqlValue, WhereExpr,
};
use crate::migrate::ensure::{idempotent_ddl, BootstrapHolder, BootstrapTable};
use crate::migrate::{MySqlText, SchemaSnapshot};
use crate::sql::{BootIndex, Dialect, ExecError, Pool};

const fn col(name: &'static str, ty: FieldType) -> FieldSchema {
    FieldSchema::new(name, name, ty)
}

const fn or_null(name: &'static str, ty: FieldType) -> FieldSchema {
    let mut field = col(name, ty);
    field.nullable = true;
    field
}

const fn filled(name: &'static str, ty: FieldType, default: &'static str) -> FieldSchema {
    let mut field = col(name, ty);
    field.default = Some(default);
    field
}

const fn key(ty: FieldType, auto: bool) -> FieldSchema {
    let mut field = col("id", ty);
    field.primary_key = true;
    field.auto = auto;
    field
}

const fn table(
    name: &'static str,
    table: &'static str,
    fields: &'static [FieldSchema],
) -> ModelSchema {
    let mut schema = ModelSchema::new(name, table);
    schema.fields = fields;
    schema.managed = false;
    schema
}

use FieldType::{DateTime, Json, String as Text, I32, I64};

/// Waiting and running jobs.
pub(super) static JOBS: ModelSchema = table("Job", framework_table("rustango_jobs"), JOB_COLUMNS);

const JOB_COLUMNS: &[FieldSchema] = &[
    key(I64, true),
    col("name", Text),
    col("payload", Json),
    filled("attempt", I32, "0"),
    col("max_attempts", I32),
    // Every insert binds the times: the default is for one written by hand.
    filled("run_at", DateTime, "now()"),
    or_null("locked_at", DateTime),
    or_null("locked_by", Text),
    or_null("last_error", Text),
    filled("created_at", DateTime, "now()"),
    or_null("context", Json),
    or_null("queue_name", Text),
    or_null("unique_key", Text),
    or_null("limit_key", Text),
    or_null("limit_max", I32),
    or_null("budget", I32),
    or_null("started_at", DateTime),
];

/// Dead jobs: a job that ran out of attempts or failed fatally moves here,
/// whatever its dead-letter callback does. `job_id` is its old row id.
pub(super) static FAILED: ModelSchema = table(
    "DeadJob",
    framework_table("rustango_jobs_failed"),
    FAILED_COLUMNS,
);

const FAILED_COLUMNS: &[FieldSchema] = &[
    key(I64, true),
    col("job_id", I64),
    col("name", Text),
    col("payload", Json),
    col("attempts", I32),
    col("error", Text),
    or_null("context", Json),
    or_null("queue_name", Text),
    or_null("unique_key", Text),
    or_null("limit_key", Text),
    or_null("limit_max", I32),
    or_null("created_at", DateTime),
    col("failed_at", DateTime),
    or_null("max_attempts", I32),
    or_null("budget", I32),
];

/// One row, locked while a limited job is claimed.
pub(super) static GATE: ModelSchema = table("JobGate", GATE_TABLE, GATE_COLUMNS);

const GATE_COLUMNS: &[FieldSchema] = &[key(I32, false)];

/// The gate's one row.
pub(super) const GATE_ROW: i32 = 1;

/// The columns an older `rustango_jobs` may lack: `context` (before 0.60.1),
/// `queue_name` (before 0.61.2), the rest before 0.98.0.
const JOBS_ADDED: [&str; 7] = [
    "context",
    "queue_name",
    "unique_key",
    "limit_key",
    "limit_max",
    "budget",
    "started_at",
];

/// The columns a `rustango_jobs_failed` from before 0.98.0 lacks.
const FAILED_ADDED: [&str; 4] = ["limit_key", "limit_max", "max_attempts", "budget"];

/// MySQL's types for the text columns. The keys are binary, so they compare
/// as on the other backends.
const MYSQL_TEXTS: &[(&str, MySqlText)] = &[
    ("name", MySqlText::Chars(255)),
    ("locked_by", MySqlText::Chars(255)),
    ("queue_name", MySqlText::Chars(255)),
    ("last_error", MySqlText::Text),
    ("error", MySqlText::Text),
    ("unique_key", MySqlText::Bytes(200)),
    ("limit_key", MySqlText::Bytes(200)),
];

/// `rustango_jobs`' indexes: pickup, reclaim, a named queue's pickup
/// however busy its neighbours are, and a unique key held once.
const JOBS_INDEXES: &[BootIndex] = &[
    BootIndex {
        name: "rustango_jobs_pickup_idx",
        columns: &["run_at"],
        unique: false,
        partial: Some("locked_at IS NULL"),
    },
    BootIndex {
        name: "rustango_jobs_locked_idx",
        columns: &["locked_at"],
        unique: false,
        partial: Some("locked_at IS NOT NULL"),
    },
    BootIndex {
        name: "rustango_jobs_queue_idx",
        columns: &["queue_name", "run_at"],
        unique: false,
        partial: Some("locked_at IS NULL"),
    },
    BootIndex {
        name: "rustango_jobs_unique_idx",
        columns: &["name", "unique_key"],
        unique: true,
        partial: None,
    },
];

/// By run time among the limited rows; by key on MySQL.
pub(super) const LIMIT_INDEX: &str = "rustango_jobs_limit_idx";

/// Free and limited rows apart, so neither pickup walks the other's
/// backlog. Partial: PG and SQLite only.
const SPLIT_INDEXES: &[BootIndex] = &[
    BootIndex {
        name: "rustango_jobs_free_idx",
        columns: &["queue_name", "run_at"],
        unique: false,
        partial: Some("locked_at IS NULL AND limit_key IS NULL"),
    },
    BootIndex {
        name: LIMIT_INDEX,
        columns: &["queue_name", "run_at"],
        unique: false,
        partial: Some("locked_at IS NULL AND limit_key IS NOT NULL"),
    },
];

/// MySQL has no partial index: limited rows by key, the free pickup
/// filters them out of `rustango_jobs_queue_idx`.
const MYSQL_LIMIT_INDEX: &[BootIndex] = &[BootIndex {
    name: LIMIT_INDEX,
    columns: &["limit_key", "run_at"],
    unique: false,
    partial: None,
}];

/// Every index of `rustango_jobs` on `d`'s backend.
fn jobs_indexes(d: &dyn Dialect) -> Vec<BootIndex> {
    let limits = if d.supports_partial_index() {
        SPLIT_INDEXES
    } else {
        MYSQL_LIMIT_INDEX
    };
    JOBS_INDEXES.iter().chain(limits).copied().collect()
}

/// By failure time for the list and purge; by job id for a lookup, retry or delete.
const FAILED_INDEXES: &[BootIndex] = &[
    BootIndex {
        name: "rustango_jobs_failed_at_idx",
        columns: &["failed_at"],
        unique: false,
        partial: None,
    },
    BootIndex {
        name: "rustango_jobs_failed_job_idx",
        columns: &["job_id"],
        unique: false,
        partial: None,
    },
];

/// `table` as `migrate` makes it on `d`'s backend.
fn made(table: &ModelSchema, d: &dyn Dialect) -> SchemaSnapshot {
    SchemaSnapshot::from_models_forced(&[table]).as_first_made(d, table, MYSQL_TEXTS)
}

/// `table`, those of its columns `added` an older one lacks, and `indexes`.
async fn ensure(
    pool: &Pool,
    table: &'static ModelSchema,
    added: &[&'static str],
    indexes: &[BootIndex],
) -> Result<(), ExecError> {
    let made = made(table, pool.dialect());
    crate::migrate::apply_idempotent(pool, &made).await?;
    // Look first: on PG even a no-op ADD COLUMN takes ACCESS EXCLUSIVE.
    let cols = crate::sql::column_types(pool, table.table).await?;
    let missing: Vec<(&str, &str)> = added
        .iter()
        .filter(|col| !cols.contains_key(**col))
        .map(|col| (table.table, *col))
        .collect();
    if !missing.is_empty() {
        crate::migrate::add_columns_idempotent(pool, &made, &missing).await?;
    }
    // After the columns exist; only the missing ones, so a boot takes no table lock.
    crate::sql::ensure_indexes(pool, table.table, indexes).await
}

pub(super) async fn ensure_jobs_table(pool: &Pool) -> Result<(), ExecError> {
    ensure(pool, &JOBS, &JOBS_ADDED, &jobs_indexes(pool.dialect())).await
}

pub(super) async fn ensure_failed_table(pool: &Pool) -> Result<(), ExecError> {
    ensure(pool, &FAILED, &FAILED_ADDED, FAILED_INDEXES).await
}

/// `rustango_job_gate` and its one row.
pub(super) async fn ensure_gate_table(pool: &Pool) -> Result<(), ExecError> {
    crate::migrate::apply_idempotent(pool, &made(&GATE, pool.dialect())).await?;
    let row = crate::core::CountQuery::new(&GATE, is("id", GATE_ROW));
    if crate::sql::count_rows_on(pool, &row).await? > 0 {
        return Ok(());
    }
    let insert = InsertQuery::new(&GATE, vec!["id"], vec![GATE_ROW.into()]);
    match crate::sql::insert_pool(&insert, pool).await {
        // Another `migrate` added it meanwhile.
        Err(e) if e.is_unique_violation() => Ok(()),
        done => done,
    }
}

/// What `migrate --dry-run` shows for a missing job table.
fn preview(
    table: &ModelSchema,
    indexes: &[BootIndex],
    d: &dyn Dialect,
) -> Result<Vec<String>, String> {
    let mut all = idempotent_ddl(&made(table, d), d)?;
    all.extend(indexes.iter().map(|ix| ix.ddl(d, table.table)));
    Ok(all)
}

// `migrate` creates them on each tenant (the single database without
// tenancy), so a queue needs no `ensure_table` at boot.
inventory::submit! {
    BootstrapTable {
        table: JOBS.table,
        holder: BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_jobs_table(pool)),
        ddl: |d| preview(&JOBS, &jobs_indexes(d), d),
    }
}

inventory::submit! {
    BootstrapTable {
        table: GATE.table,
        holder: BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_gate_table(pool)),
        ddl: |d| {
            let mut all = preview(&GATE, &[], d)?;
            // Shown, never run: `ensure_gate_table` binds the id.
            let (gate, id) = (d.quote_ident(GATE.table), d.quote_ident("id"));
            all.push(format!("INSERT INTO {gate} ({id}) VALUES ({GATE_ROW})"));
            Ok(all)
        },
    }
}

inventory::submit! {
    BootstrapTable {
        table: FAILED.table,
        holder: BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_failed_table(pool)),
        ddl: |d| preview(&FAILED, FAILED_INDEXES, d),
    }
}

// ------------------------------------------------------------------ query parts

pub(super) fn filter(column: &'static str, op: Op, value: impl Into<SqlValue>) -> WhereExpr {
    Filter::new(column, op, value).into()
}

/// `column = value`.
pub(super) fn is(column: &'static str, value: impl Into<SqlValue>) -> WhereExpr {
    filter(column, Op::Eq, value)
}

pub(super) fn is_null(column: &'static str) -> WhereExpr {
    filter(column, Op::IsNull, true)
}

pub(super) fn not_null(column: &'static str) -> WhereExpr {
    filter(column, Op::IsNull, false)
}

/// `column` is `text` byte for byte, as handlers are looked up: MySQL's
/// collation would also take a name that differs in case.
pub(super) fn exactly(column: &'static str, text: &str) -> WhereExpr {
    filter(column, Op::ExactEq, text.to_owned())
}

/// One of `ids`, each compared by itself: MySQL reads an `IN` list as a
/// table there, and could then scan the whole job table and lock all of it.
#[cfg(feature = "_aead")]
pub(super) fn one_of(column: &'static str, ids: impl IntoIterator<Item = i64>) -> WhereExpr {
    WhereExpr::Or(ids.into_iter().map(|id| is(column, id)).collect())
}

pub(super) fn order<const N: usize>(by: [(&'static str, bool); N]) -> Vec<OrderItem> {
    by.into_iter()
        .map(|(column, desc)| OrderClause::new(column, desc).into())
        .collect()
}

/// The rows of `table` that meet all of `filters`.
pub(super) fn matching(table: &'static ModelSchema, filters: Vec<WhereExpr>) -> SelectQuery {
    SelectQuery::new(table).where_clause(WhereExpr::And(filters))
}

/// A `NULL` of type `ty`, for a column the table lacks.
pub(super) fn null_of(ty: FieldType) -> Expr {
    Expr::Cast {
        expr: Box::new(Expr::Literal(SqlValue::Null)),
        ty,
    }
}

/// `value` read as text on every backend.
pub(super) fn as_text(value: Expr) -> Expr {
    Expr::Cast {
        expr: Box::new(value),
        ty: FieldType::String,
    }
}

/// The columns `carried` names, for a copy from one job table to the other.
pub(super) fn carried_columns(carried: Carried) -> Vec<(&'static str, Expr)> {
    carried.names().map(|c| (c, Expr::Column(c))).collect()
}

/// The rows a copy writes: each target column with its value.
pub(super) fn copy(
    from: SelectQuery,
    to: &'static ModelSchema,
    columns: Vec<(&'static str, Expr)>,
) -> crate::core::InsertSelectQuery {
    let (columns, values): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
    crate::core::InsertSelectQuery {
        model: to,
        columns,
        source: from.computed(values),
    }
}

#[cfg(all(test, feature = "testkit"))]
mod tests {
    use super::*;
    use crate::sql::DialectKind;

    /// `[rustango_jobs, rustango_jobs_failed, rustango_job_gate]` as 0.98.0
    /// made them.
    fn as_released(d: &dyn Dialect) -> [String; 3] {
        match d.kind() {
            DialectKind::Postgres => [PG_JOBS, PG_FAILED, PG_GATE].map(str::to_owned),
            DialectKind::Mysql => [MYSQL_JOBS, MYSQL_FAILED, MYSQL_GATE].map(str::to_owned),
            DialectKind::Sqlite => [
                SQLITE_JOBS.replace("{now}", &d.current_timestamp_default()),
                SQLITE_FAILED.to_owned(),
                SQLITE_GATE.to_owned(),
            ],
        }
    }

    const PG_JOBS: &str = "\
CREATE TABLE rustango_jobs (
    id           BIGSERIAL PRIMARY KEY,
    name         TEXT        NOT NULL,
    payload      JSONB       NOT NULL,
    attempt      INTEGER     NOT NULL DEFAULT 0,
    max_attempts INTEGER     NOT NULL,
    run_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    locked_at    TIMESTAMPTZ,
    locked_by    TEXT,
    last_error   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    context      JSONB,
    queue_name   TEXT,
    unique_key   TEXT,
    limit_key    TEXT,
    limit_max    INTEGER,
    budget       INTEGER,
    started_at   TIMESTAMPTZ
)";
    const PG_FAILED: &str = "\
CREATE TABLE rustango_jobs_failed (
    id         BIGSERIAL PRIMARY KEY,
    job_id     BIGINT      NOT NULL,
    name       TEXT        NOT NULL,
    payload    JSONB       NOT NULL,
    attempts   INTEGER     NOT NULL,
    error      TEXT        NOT NULL,
    context    JSONB,
    queue_name TEXT,
    unique_key TEXT,
    limit_key  TEXT,
    limit_max  INTEGER,
    created_at TIMESTAMPTZ,
    failed_at  TIMESTAMPTZ NOT NULL,
    max_attempts INTEGER,
    budget INTEGER
)";
    const PG_GATE: &str = "CREATE TABLE rustango_job_gate (id INTEGER PRIMARY KEY)";

    const MYSQL_JOBS: &str = "\
CREATE TABLE `rustango_jobs` (
    `id`           BIGINT      NOT NULL AUTO_INCREMENT PRIMARY KEY,
    `name`         VARCHAR(255) NOT NULL,
    `payload`      JSON         NOT NULL,
    `attempt`      INT          NOT NULL DEFAULT 0,
    `max_attempts` INT          NOT NULL,
    `run_at`       DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    `locked_at`    DATETIME(6),
    `locked_by`    VARCHAR(255),
    `last_error`   TEXT,
    `created_at`   DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    `context`      JSON,
    `queue_name`   VARCHAR(255),
    `unique_key`   VARCHAR(200) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    `limit_key`    VARCHAR(200) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    `limit_max`    INT,
    `budget`       INT,
    `started_at`   DATETIME(6)
)";
    const MYSQL_FAILED: &str = "\
CREATE TABLE `rustango_jobs_failed` (
    `id`         BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    `job_id`     BIGINT       NOT NULL,
    `name`       VARCHAR(255) NOT NULL,
    `payload`    JSON         NOT NULL,
    `attempts`   INT          NOT NULL,
    `error`      TEXT         NOT NULL,
    `context`    JSON,
    `queue_name` VARCHAR(255),
    `unique_key` VARCHAR(200) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    `limit_key`  VARCHAR(200) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
    `limit_max`  INT,
    `created_at` DATETIME(6),
    `failed_at`  DATETIME(6)  NOT NULL,
    `max_attempts` INT,
    `budget` INT
)";
    const MYSQL_GATE: &str = "CREATE TABLE `rustango_job_gate` (`id` INT NOT NULL PRIMARY KEY)";

    const SQLITE_JOBS: &str = "\
CREATE TABLE rustango_jobs (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT     NOT NULL,
    payload      TEXT     NOT NULL,
    attempt      INTEGER  NOT NULL DEFAULT 0,
    max_attempts INTEGER  NOT NULL,
    run_at       TEXT     NOT NULL DEFAULT {now},
    locked_at    TEXT,
    locked_by    TEXT,
    last_error   TEXT,
    created_at   TEXT     NOT NULL DEFAULT {now},
    context      TEXT,
    queue_name   TEXT,
    unique_key   TEXT,
    limit_key    TEXT,
    limit_max    INTEGER,
    budget       INTEGER,
    started_at   TEXT
)";
    const SQLITE_FAILED: &str = "\
CREATE TABLE rustango_jobs_failed (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id     INTEGER NOT NULL,
    name       TEXT    NOT NULL,
    payload    TEXT    NOT NULL,
    attempts   INTEGER NOT NULL,
    error      TEXT    NOT NULL,
    context    TEXT,
    queue_name TEXT,
    unique_key TEXT,
    limit_key  TEXT,
    limit_max  INTEGER,
    created_at TEXT,
    failed_at  TEXT    NOT NULL,
    max_attempts INTEGER,
    budget INTEGER
)";
    const SQLITE_GATE: &str = "CREATE TABLE rustango_job_gate (id INTEGER PRIMARY KEY)";

    const TABLES: [&str; 3] = [JOBS.table, FAILED.table, GATE.table];

    async fn drop_all(pool: &Pool) {
        for table in TABLES {
            crate::testkit::matrix::drop_table(pool, table).await;
        }
    }

    async fn ensure_all(pool: &Pool) {
        ensure_jobs_table(pool).await.expect("jobs");
        ensure_failed_table(pool).await.expect("failed");
        ensure_gate_table(pool).await.expect("gate");
    }

    /// What the server says of the three tables: columns in order with type,
    /// default and collation, and every index. A SQLite rowid is never NULL,
    /// whether the table says so or not.
    async fn catalog(pool: &Pool) -> Vec<String> {
        let mut found = Vec::new();
        for table in TABLES {
            let read = match pool.dialect().kind() {
                DialectKind::Postgres => format!(
                    "SELECT * FROM (SELECT concat_ws('|', 'c', lpad(a.attnum::text, 3, '0'), a.attname, \
                       format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                       pg_get_expr(d.adbin, d.adrelid)) AS line \
                     FROM pg_attribute a \
                     LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                     WHERE a.attrelid = '{table}'::regclass AND a.attnum > 0 \
                     UNION ALL SELECT 'i|' || indexdef FROM pg_indexes \
                       WHERE tablename = '{table}' AND schemaname = current_schema()) lines \
                     ORDER BY line"
                ),
                DialectKind::Mysql => format!(
                    "SELECT line FROM (SELECT CONVERT(CONCAT_WS('|', 'c', LPAD(ordinal_position, 3, '0'), \
                       column_name, column_type, is_nullable, column_default, extra, collation_name) \
                       USING utf8mb4) AS line \
                     FROM information_schema.columns \
                     WHERE table_schema = DATABASE() AND table_name = '{table}' \
                     UNION ALL SELECT CONVERT(CONCAT_WS('|', 'i', index_name, seq_in_index, \
                       column_name, non_unique) USING utf8mb4) FROM information_schema.statistics \
                     WHERE table_schema = DATABASE() AND table_name = '{table}') found ORDER BY line"
                ),
                DialectKind::Sqlite => format!(
                    "SELECT 'c|' || cid || '|' || name || '|' || type || '|' || (\"notnull\" OR pk) || '|' || \
                       coalesce(dflt_value, '') || '|' || pk FROM pragma_table_info('{table}') \
                     UNION ALL SELECT 'i|' || sql FROM sqlite_master \
                       WHERE type = 'index' AND tbl_name = '{table}' AND sql IS NOT NULL \
                     UNION ALL SELECT 'autoincrement|' || (sql LIKE '%AUTOINCREMENT%') \
                       FROM sqlite_master WHERE type = 'table' AND name = '{table}'"
                ),
            };
            let lines: Vec<(String,)> = crate::sql::raw_query_pool(&read, Vec::new(), pool)
                .await
                .expect("catalog");
            assert!(!lines.is_empty(), "{table} is not there");
            found.extend(lines.into_iter().map(|l| format!("{table}: {}", l.0)));
        }
        found
    }

    /// A database that ran 0.98.0 and a new one hold the same tables, and
    /// `migrate` changes nothing but adds the indexes to the first.
    async fn the_tables_are_as_released(pool: &Pool) {
        ensure_all(pool).await;
        let new = catalog(pool).await;
        drop_all(pool).await;
        for ddl in as_released(pool.dialect()) {
            crate::sql::raw_execute_pool(&ddl, Vec::new(), pool)
                .await
                .expect("the released table");
        }
        ensure_all(pool).await;
        assert_eq!(catalog(pool).await, new);
        // The gate's row, once.
        ensure_all(pool).await;
        let gate = crate::core::CountQuery::new(&GATE, is("id", GATE_ROW));
        assert_eq!(
            crate::sql::count_rows_on(pool, &gate).await.expect("gate"),
            1
        );
        drop_all(pool).await;
    }

    /// A table from before 0.60.1 gets every newer column with its type.
    async fn an_old_table_gets_the_new_columns(pool: &Pool) {
        ensure_all(pool).await;
        let types = |table| crate::sql::column_types(pool, table);
        let jobs = types(JOBS.table).await.expect("jobs");
        let failed = types(FAILED.table).await.expect("failed");
        drop_all(pool).await;
        let [mut old_jobs, mut old_failed, _] = as_released(pool.dialect());
        for (ddl, added) in [
            (&mut old_jobs, &JOBS_ADDED[..]),
            (&mut old_failed, &FAILED_ADDED[..]),
        ] {
            let kept: Vec<&str> = ddl
                .lines()
                .filter(|line| {
                    let name = line.trim_start().trim_start_matches('`');
                    !added.iter().any(|col| {
                        name.strip_prefix(col)
                            .is_some_and(|rest| rest.starts_with([' ', '`']))
                    })
                })
                .collect();
            let kept = kept.join("\n");
            *ddl = kept.replace(",\n)", "\n)");
            crate::sql::raw_execute_pool(ddl, Vec::new(), pool)
                .await
                .expect("the old table");
        }
        assert!(!types(JOBS.table)
            .await
            .expect("old")
            .contains_key("started_at"));
        ensure_all(pool).await;
        assert_eq!(types(JOBS.table).await.expect("jobs"), jobs);
        assert_eq!(types(FAILED.table).await.expect("failed"), failed);
        drop_all(pool).await;
    }

    crate::tri_dialect_test! {
        setup: drop_all,
        scenarios: [the_tables_are_as_released, an_old_table_gets_the_new_columns],
    }
}
