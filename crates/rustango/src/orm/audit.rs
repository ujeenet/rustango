//! Audit log — one table that records every tracked write (insert,
//! update, delete, soft-delete) for models declared with
//! `#[rustango(audit(...))]`.
//!
//! Rows are keyed by `(entity_table, entity_pk)` instead of a per-model FK,
//! so one flat table serves any number of models with any PK shape. Query
//! `WHERE entity_table = 'post' AND entity_pk = '42'` for one row's
//! history, or drop the second clause for a per-table activity feed.
//!
//! The table is **per-tenant** in tenancy projects and per-database
//! otherwise.
//!
//! ## Source of change
//!
//! [`AuditSource`] travels in a tokio task-local, so handlers, seed
//! scripts and jobs can say who made a write without passing a context
//! object through every ORM call. The default is [`AuditSource::System`].
//! Override one call with `with_source(source, model.save(&pool))`.
//!
//! ## What gets logged
//!
//! Per-row writes record before/after values for every field named in the
//! model's `audit(track = "...")`. Bulk writes collect their entries and
//! insert them in multi-row statements sized to the bind limit.
//!
//! Audited rows an FK `ON DELETE CASCADE` removes get a `delete` entry
//! too, rows `SET NULL` / `SET DEFAULT` changes an `update` entry.

use serde_json::{Map, Value};

pub(crate) mod cascade;
#[cfg(feature = "_dynmodels")]
pub(crate) mod runtime;

use crate::sql::sqlx;
use crate::sql::ExecError;

/// Source of the change recorded in the audit log.
///
/// `System` is the default: jobs, seed scripts, framework internals.
/// `User { id }` is for request flows; admin handlers set it from the
/// session at request entry. `Custom` holds a project label such as
/// `"webhook:stripe"` or `"cli:backfill"`.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub enum AuditSource {
    #[default]
    System,
    User {
        id: String,
    },
    Custom(String),
}

impl AuditSource {
    /// Stable string written to `audit_log.source`. The format is fixed,
    /// so a downstream index can join on it without parsing.
    #[must_use]
    pub fn as_token(&self) -> String {
        match self {
            Self::System => "system".to_owned(),
            Self::User { id } => format!("user:{id}"),
            Self::Custom(s) => s.clone(),
        }
    }
}

tokio::task_local! {
    /// Task-local audit source, set for the length of a request or a seed
    /// closure. Outside any scope, `current_source()` returns
    /// [`AuditSource::System`].
    pub static AUDIT_SOURCE: AuditSource;
}

tokio::task_local! {
    /// Tenant whose user the active source names; `None` when unbound.
    pub(crate) static SOURCE_TENANT: Option<String>;
    /// Tenant the current writes go to, where the framework knows it.
    pub(crate) static WRITE_TENANT: WriteScope;
}

tokio::task_local! {
    /// The many-to-many links a row's write changes, for its entry.
    static LINK_CHANGES: Map<String, Value>;
}

/// Run `fut`, the write or the recording of one row, with `links` added to
/// the entry it makes: `{relation: {"added": [..], "removed": [..]}}`.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) async fn with_link_changes<T>(
    links: Map<String, Value>,
    fut: impl std::future::Future<Output = T>,
) -> T {
    if links.is_empty() {
        return fut.await;
    }
    LINK_CHANGES.scope(links, fut).await
}

/// Where writes go. With `pool` set (a `with_tenant` pass), a source
/// bound to `tenant` is kept only on writes through that pool.
#[derive(Clone)]
pub(crate) struct WriteScope {
    tenant: String,
    pool: Option<crate::sql::PoolId>,
}

/// How an emitter reached the database, for [`source_token`].
#[derive(Clone, Copy)]
enum Via<'a> {
    /// This pool.
    Pool(&'a crate::sql::Pool),
    /// A transaction opened on this pool.
    Tx(&'a crate::sql::PoolId),
}

/// Read the active audit source. Returns [`AuditSource::System`] when no
/// [`with_source`] scope is active, and when the source belongs to one
/// tenant but the writes are not known to go to that tenant.
#[must_use]
pub fn current_source() -> AuditSource {
    let source = AUDIT_SOURCE
        .try_with(Clone::clone)
        .unwrap_or(AuditSource::System);
    match SOURCE_TENANT.try_with(Clone::clone).ok().flatten() {
        None => source,
        Some(bound)
            if WRITE_TENANT
                .try_with(|w| w.tenant == bound)
                .unwrap_or(false) =>
        {
            source
        }
        Some(_) => AuditSource::System,
    }
}

/// `source` as written through `via`. Inside a pool-bound scope the
/// tenant-bound source is kept only on that pool's writes; anywhere
/// else, a tenant B pool or the registry, it is `system`.
fn source_token(source: &AuditSource, via: Via<'_>) -> String {
    let Some(scope) = WRITE_TENANT.try_with(|w| w.pool.clone()).ok().flatten() else {
        return source.as_token();
    };
    let token = source.as_token();
    let bound = SOURCE_TENANT.try_with(|t| t.is_some()).unwrap_or(false)
        && AUDIT_SOURCE
            .try_with(|s| s.as_token() == token)
            .unwrap_or(false);
    let through_scope = match via {
        Via::Pool(pool) => scope.is(pool),
        Via::Tx(pool) => pool.same(&scope),
    };
    if bound && !through_scope {
        AuditSource::System.as_token()
    } else {
        token
    }
}

/// Run `fut` with `source` as the active audit source. Every audit entry
/// produced inside the future, single-row or bulk, records it.
///
/// Wrap a request handler or a seed closure with this. Outside such a
/// scope, writes record `AuditSource::System`.
pub async fn with_source<F, T>(source: AuditSource, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    AUDIT_SOURCE
        .scope(source, SOURCE_TENANT.scope(None, fut))
        .await
}

/// [`with_source`] for a tenant request: `source` names a user of the
/// tenant with slug `tenant`. Work handed off from here (a job, a
/// `for_each_tenant` pass) records it only on that tenant's writes.
#[cfg(feature = "tenancy")]
pub async fn with_tenant_source<F, T>(source: AuditSource, tenant: String, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let scope = WriteScope {
        tenant: tenant.clone(),
        pool: None,
    };
    let writes = WRITE_TENANT.scope(scope, fut);
    AUDIT_SOURCE
        .scope(source, SOURCE_TENANT.scope(Some(tenant), writes))
        .await
}

/// Run `fut` with its writes going to `tenant`, as a per-tenant sweep
/// does; with `pool`, only writes through that pool count.
#[cfg(feature = "tenancy")]
pub(crate) async fn writing_to_tenant<F, T>(
    tenant: String,
    pool: Option<&crate::sql::Pool>,
    fut: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    let pool = pool.map(crate::sql::PoolId::of);
    WRITE_TENANT.scope(WriteScope { tenant, pool }, fut).await
}

/// An explicitly set source and the tenant it belongs to, for deferred
/// work. Where the writes go is not captured: the work decides that.
#[derive(Debug, Clone)]
pub(crate) struct CapturedSource {
    source: AuditSource,
    tenant: Option<String>,
}

impl CapturedSource {
    /// `None` outside any [`with_source`] scope.
    pub(crate) fn capture() -> Option<Self> {
        let source = AUDIT_SOURCE.try_with(Clone::clone).ok()?;
        let tenant = SOURCE_TENANT.try_with(Clone::clone).ok().flatten();
        Some(Self { source, tenant })
    }

    pub(crate) fn source(&self) -> &AuditSource {
        &self.source
    }

    /// The tenant the source belongs to, if bound.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// Rebuild one read back from a stored job row.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn from_parts(source: AuditSource, tenant: Option<String>) -> Self {
        Self { source, tenant }
    }

    pub(crate) async fn scope<F, T>(self, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        AUDIT_SOURCE
            .scope(self.source, SOURCE_TENANT.scope(self.tenant, fut))
            .await
    }
}

/// One pending audit log entry. The generated write paths build these in
/// memory, then [`emit_one`] / [`emit_many`] writes them out with, or just
/// after, the data write.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PendingEntry {
    pub entity_table: &'static str,
    pub entity_pk: String,
    pub operation: AuditOp,
    pub source: AuditSource,
    pub changes: Value,
}

impl PendingEntry {
    /// One entry for [`emit_one`]; pass [`current_source`] for the ambient source.
    #[must_use]
    pub fn new(
        entity_table: &'static str,
        entity_pk: String,
        operation: AuditOp,
        source: AuditSource,
        changes: Value,
    ) -> Self {
        Self {
            entity_table,
            entity_pk,
            operation,
            source,
            changes,
        }
    }

    /// An `Update` entry holding the field diff, or `None` when nothing
    /// changed, so a no-op save writes no audit row.
    #[must_use]
    pub fn update_diff(
        entity_table: &'static str,
        entity_pk: String,
        before: &[(&str, Value)],
        after: &[(&str, Value)],
    ) -> Option<Self> {
        let changes = diff_changes(before, after);
        if changes.as_object().is_some_and(Map::is_empty) {
            return None;
        }
        Some(Self {
            entity_table,
            entity_pk,
            operation: AuditOp::Update,
            source: current_source(),
            changes,
        })
    }

    /// `changes` as the log stores them: each column of the audited model that
    /// holds a secret, its own or the key of another table, masked, whichever
    /// path built the entry.
    fn logged_changes(&self) -> Value {
        let mut changes = self.column_changes();
        let _ = LINK_CHANGES.try_with(|links| {
            if let Value::Object(map) = &mut changes {
                map.extend(links.clone());
            }
        });
        changes
    }

    fn column_changes(&self) -> Value {
        let mut changes = self.changes.clone();
        let Value::Object(map) = &mut changes else {
            return changes;
        };
        // Every model on the table: the first may lack a project's extra column.
        let models: Vec<_> = crate::core::ModelEntry::on_table(self.entity_table).collect();
        for (key, value) in map.iter_mut() {
            let secret = models.iter().any(|m| {
                m.schema
                    .scalar_fields()
                    .any(|f| (f.name == key || f.column == key) && f.stores_credential())
            });
            if secret {
                *value = mask_change(value);
            }
        }
        changes
    }

    /// Replace `column`'s recorded value, only if the column is tracked.
    pub fn set_tracked(&mut self, column: &str, value: Value) {
        if let Some(slot) = self.changes.get_mut(column) {
            *slot = value;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuditOp {
    Create,
    Update,
    Delete,
    SoftDelete,
    Restore,
    /// An operator action that is not a row write: impersonation start or
    /// end, an org config edit, a branding upload. Written by the operator
    /// console.
    Action,
}

impl AuditOp {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::SoftDelete => "soft_delete",
            Self::Restore => "restore",
            Self::Action => "action",
        }
    }
}

#[cfg(feature = "postgres")]
async fn emit_one_pg<'c, E>(
    executor: E,
    entry: &PendingEntry,
    via: Via<'_>,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    sqlx::query(
        r#"INSERT INTO "rustango_audit_log"
              ("entity_table", "entity_pk", "operation", "source", "changes", "occurred_at")
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(entry.entity_table)
    .bind(&entry.entity_pk)
    .bind(entry.operation.as_str())
    .bind(source_token(&entry.source, via))
    .bind(entry.logged_changes())
    .bind(chrono::Utc::now())
    .execute(executor)
    .await?;
    Ok(())
}

/// The audit log's table.
#[cfg(feature = "admin")]
pub(crate) const AUDIT_TABLE: &str = "rustango_audit_log";

/// Columns of an audit INSERT, in bind order.
const AUDIT_COLUMNS: [&str; 6] = [
    "entity_table",
    "entity_pk",
    "operation",
    "source",
    "changes",
    "occurred_at",
];

/// Most entries per audit INSERT. Each carries a row snapshot, so the
/// bind cap alone could pass MySQL's `max_allowed_packet` (64 MB).
const AUDIT_ROWS_PER_INSERT_MAX: usize = 100;

/// Entries per audit INSERT, so their binds fit the dialect's cap.
fn audit_rows_per_insert(dialect: &dyn crate::sql::Dialect) -> usize {
    crate::sql::rows_per_batch(dialect, AUDIT_COLUMNS.len(), AUDIT_ROWS_PER_INSERT_MAX)
}

/// One multi-row audit INSERT, rendered by the bulk-insert writer.
fn audit_insert_stmt(
    dialect: &dyn crate::sql::Dialect,
    entries: &[PendingEntry],
    via: Via<'_>,
) -> Result<crate::sql::CompiledStatement, sqlx::Error> {
    use crate::core::{Model as _, SqlValue};
    let rows = entries
        .iter()
        .map(|e| {
            vec![
                SqlValue::String(e.entity_table.to_owned()),
                SqlValue::String(e.entity_pk.clone()),
                SqlValue::String(e.operation.as_str().to_owned()),
                SqlValue::String(source_token(&e.source, via)),
                SqlValue::Json(e.logged_changes()),
                // Stamped per row, as `emit_one` does.
                SqlValue::DateTime(chrono::Utc::now()),
            ]
        })
        .collect();
    let query = crate::core::BulkInsertQuery::new(AuditLog::SCHEMA, AUDIT_COLUMNS.to_vec(), rows);
    dialect
        .compile_bulk_insert_cow(std::borrow::Cow::Owned(query))
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))
}

/// Stands in for a set secret in the audit log.
pub(crate) const SECRET_SET: &str = "[set]";
/// Stands in for a secret a write changed.
pub(crate) const SECRET_CHANGED: &str = "[changed]";

/// A secret value as the log stores it: a marker when set. A marker is kept.
pub(crate) fn mask_secret(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::String(s) if s == SECRET_SET || s == SECRET_CHANGED => value.clone(),
        _ => Value::String(SECRET_SET.to_owned()),
    }
}

/// `(before, after)` of a field [`diff_changes`] wrote; `None` for a snapshot value.
pub(crate) fn before_after(value: &Value) -> Option<(&Value, &Value)> {
    let diff = value.as_object().filter(|m| m.len() == 2)?;
    Some((diff.get("before")?, diff.get("after")?))
}

/// A secret column's entry in `changes`: a snapshot value, or a
/// `{before, after}` diff whose new value reads as changed.
fn mask_change(value: &Value) -> Value {
    let Some((old, new)) = before_after(value) else {
        return mask_secret(value);
    };
    let before = mask_secret(old);
    let after = match (old, new) {
        (_, Value::Null) => Value::Null,
        (Value::Null, after) => mask_secret(after),
        _ => Value::String(SECRET_CHANGED.to_owned()),
    };
    serde_json::json!({ "before": before, "after": after })
}

/// Build a `{ "field": { "before": <v>, "after": <v> } }` JSON object from
/// two slices of `(field_name, json_value)` pairs. Fields whose value did
/// not change are left out.
#[must_use]
pub fn diff_changes(before: &[(&str, Value)], after: &[(&str, Value)]) -> Value {
    let mut out = Map::new();
    for (name, after_val) in after {
        let before_val = before
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
        if &before_val != after_val {
            let mut entry = Map::new();
            entry.insert("before".into(), before_val);
            entry.insert("after".into(), after_val.clone());
            out.insert((*name).into(), Value::Object(entry));
        }
    }
    Value::Object(out)
}

/// Build a `{ "field": <after-value> }` JSON object for create,
/// soft_delete and restore, where there is no useful "before" state.
#[must_use]
pub fn snapshot_changes(after: &[(&str, Value)]) -> Value {
    let mut out = Map::new();
    for (name, val) in after {
        out.insert((*name).to_string(), val.clone());
    }
    Value::Object(out)
}

/// Render the `DELETE … WHERE occurred_at < $1` used by
/// [`cleanup_older_than`] through the dialect emitter.
///
/// SQLite gets a second leg that normalises the **stored** value before
/// comparing, so the sweep is correct whether a row holds the old
/// `CURRENT_TIMESTAMP` shape or the RFC3339 one written today. The
/// `migrate` sweep converts old rows, but this is a DELETE and runs
/// before migrations on an upgraded install, where a legacy value sorts
/// below every canonical cutoff and history would be destroyed.
///
/// The shape matters, and two simpler ones are wrong:
///
/// - The leading range must stay bare so the `occurred_at` index is used.
///   Wrapping the column in `strftime` forces a full scan, O(table)
///   instead of O(rows deleted).
/// - Comparing the cutoff in both spellings over-deletes: `' '` sorts
///   below `'T'`, so every same-date legacy row looks older than a
///   canonical cutoff, whatever its clock time.
///
/// So the second leg filters the first rather than replacing it, and it
/// normalises instead of matching known spellings. A width-keyed `LIKE`
/// missed `2026-09-20 08:00:00.123456` — the dump spelling, and what
/// sqlx writes for a bound `NaiveDateTime` — and deleted rows hours
/// after the cutoff.
fn audit_cleanup_older_than_sql(dialect: &dyn crate::sql::Dialect) -> String {
    let t = dialect.quote_ident("rustango_audit_log");
    let oa = dialect.quote_ident("occurred_at");
    let p1 = dialect.placeholder(1);
    if dialect.kind() == crate::sql::DialectKind::Sqlite {
        let fmt = crate::sql::SQLITE_DATETIME_FORMAT;
        let p2 = dialect.placeholder(2);
        return format!(
            "DELETE FROM {t} WHERE {oa} < {p1} \
             AND strftime('{fmt}', {oa}) < {p2}"
        );
    }
    format!("DELETE FROM {t} WHERE {oa} < {p1}")
}

/// Test hook for [`audit_cleanup_older_than_sql`]. The index-plan guard
/// must check the renderer's own SQL: a guard that retypes the statement
/// cannot notice the statement changing.
#[doc(hidden)]
#[must_use]
pub fn __test_cleanup_older_than_sql(dialect: &dyn crate::sql::Dialect) -> String {
    audit_cleanup_older_than_sql(dialect)
}

/// Render the per-row retention DELETE used by
/// [`cleanup_keep_last_n`]. `ROW_NUMBER() OVER (PARTITION BY)` works
/// on PG, MySQL 8+ and SQLite 3.25+, so only quoting and placeholders
/// differ.
fn audit_cleanup_keep_last_n_sql(dialect: &dyn crate::sql::Dialect) -> String {
    let t = dialect.quote_ident("rustango_audit_log");
    let id = dialect.quote_ident("id");
    let et = dialect.quote_ident("entity_table");
    let ek = dialect.quote_ident("entity_pk");
    let oa = dialect.quote_ident("occurred_at");
    let p1 = dialect.placeholder(1);
    format!(
        "DELETE FROM {t} WHERE {id} IN ( \
            SELECT {id} FROM ( \
              SELECT {id}, \
                     ROW_NUMBER() OVER ( \
                         PARTITION BY {et}, {ek} \
                         ORDER BY {oa} DESC, {id} DESC \
                     ) AS _rn \
              FROM {t} \
            ) ranked \
            WHERE _rn > {p1} \
         )"
    )
}

/// Schema-registration model for `rustango_audit_log`, so
/// `makemigrations` owns the audit-log schema. Reads go through
/// [`AuditEntry`], which has the per-dialect `changes`-column decoders.
/// The two indexes here are the `(entity_table, entity_pk)` composite and
/// one on `occurred_at`.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_audit_log",
    app = "audit",
    access = "open",
    index_together = "entity_table, entity_pk"
)]
pub struct AuditLog {
    #[rustango(primary_key)]
    pub id: crate::sql::Auto<i64>,
    // `entity_table` + `entity_pk` are the `index_together` key, so they
    // MUST have a max_length: MySQL cannot index an unbounded TEXT column
    // without a prefix length (error 1170).
    #[rustango(max_length = 255)]
    #[rustango(help_text = "Table of the changed row.")]
    #[rustango(verbose_name = "Table")]
    pub entity_table: String,
    #[rustango(max_length = 255)]
    #[rustango(help_text = "Primary key of the changed row.")]
    #[rustango(verbose_name = "Row id")]
    pub entity_pk: String,
    #[rustango(max_length = 32)]
    #[rustango(help_text = "`create`, `update`, `delete`, `soft_delete`, `restore` or `action`.")]
    #[rustango(verbose_name = "Operation")]
    pub operation: String,
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "Who or what made the change, e.g. `user:42`, `cli` or `webhook:stripe`."
    )]
    #[rustango(verbose_name = "Source")]
    pub source: String,
    #[rustango(help_text = "The changed fields as JSON, with before and after values.")]
    #[rustango(verbose_name = "Changes")]
    pub changes: serde_json::Value,
    #[rustango(index, default = "now()")]
    #[rustango(help_text = "When the change happened.")]
    #[rustango(verbose_name = "Occurred at")]
    pub occurred_at: chrono::DateTime<chrono::Utc>,
}

/// Decoded audit-log row.
#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub id: i64,
    pub entity_table: String,
    pub entity_pk: String,
    pub operation: String,
    pub source: String,
    pub changes: Value,
    pub occurred_at: chrono::DateTime<chrono::Utc>,
}

impl TryFrom<AuditLog> for AuditEntry {
    type Error = crate::sql::UnsavedRow;

    fn try_from(r: AuditLog) -> Result<Self, Self::Error> {
        Ok(Self {
            id: r.id.require()?,
            entity_table: r.entity_table,
            entity_pk: r.entity_pk,
            operation: r.operation,
            source: r.source,
            changes: r.changes,
            occurred_at: r.occurred_at,
        })
    }
}

/// `now - days` (negative clamps to 0), floored at the Unix epoch: a huge
/// `days` keeps every row instead of panicking or binding an unstorable year.
fn cutoff_before(days: i64) -> chrono::DateTime<chrono::Utc> {
    let floor = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
    chrono::Duration::try_days(days.max(0))
        .and_then(|d| chrono::Utc::now().checked_sub_signed(d))
        .map_or(floor, |t| t.max(floor))
}

// ============================================================ all-backend audit

/// Create the audit-log table on any backend, sending the per-dialect DDL
/// through the right driver.
///
/// MySQL has no `CREATE INDEX IF NOT EXISTS`, so duplicate-index errors
/// are ignored and the call stays idempotent.
///
/// # Errors
/// Driver / SQL failures, other than the ignored duplicate-index ones.
pub async fn ensure_table(pool: &crate::sql::Pool) -> Result<(), ExecError> {
    // Render the table and its indexes from `AuditLog::SCHEMA` through the
    // migration path, so this cannot drift from the model. The table is
    // shared per database, so this stays as a defensive helper next to the
    // system migrations.
    crate::migrate::apply_idempotent(pool, &bootstrap_snapshot()).await?;
    Ok(())
}

/// The audit-log table as [`ensure_table`] creates it.
pub(crate) fn bootstrap_snapshot() -> crate::migrate::SchemaSnapshot {
    use crate::core::Model as _;
    crate::migrate::SchemaSnapshot::from_models(&[AuditLog::SCHEMA])
}

// Writes to `audit(track = ...)` models record from the first migrate.
inventory::submit! {
    crate::migrate::ensure::BootstrapTable {
        table: <AuditLog as crate::core::Model>::SCHEMA.table,
        holder: crate::migrate::ensure::BootstrapHolder::Shared,
        ensure: |pool| Box::pin(ensure_table(pool)),
        ddl: |d| crate::migrate::ensure::idempotent_ddl(&bootstrap_snapshot(), d),
    }
}

#[cfg(feature = "mysql")]
async fn emit_one_my_via<'c, E>(
    executor: E,
    entry: &PendingEntry,
    via: Via<'_>,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'c, Database = sqlx::MySql>,
{
    // `occurred_at` is bound, not defaulted — see `emit_one`.
    sqlx::query(
        r#"INSERT INTO `rustango_audit_log`
              (`entity_table`, `entity_pk`, `operation`, `source`, `changes`, `occurred_at`)
           VALUES (?, ?, ?, ?, ?, ?)"#,
    )
    .bind(entry.entity_table)
    .bind(&entry.entity_pk)
    .bind(entry.operation.as_str())
    .bind(source_token(&entry.source, via))
    .bind(sqlx::types::Json(entry.logged_changes()))
    .bind(chrono::Utc::now())
    .execute(executor)
    .await?;
    Ok(())
}

#[cfg(feature = "sqlite")]
async fn emit_one_sqlite_via<'c, E>(
    executor: E,
    entry: &PendingEntry,
    via: Via<'_>,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    // `occurred_at` is bound, not defaulted — see `emit_one`. This is the
    // dialect the rule exists for: an upgraded database's default cannot
    // be replaced, so a defaulted write here would store a legacy-shaped
    // value among canonical ones, forever.
    sqlx::query(
        r#"INSERT INTO "rustango_audit_log"
              ("entity_table", "entity_pk", "operation", "source", "changes", "occurred_at")
           VALUES (?, ?, ?, ?, ?, ?)"#,
    )
    .bind(entry.entity_table)
    .bind(&entry.entity_pk)
    .bind(entry.operation.as_str())
    .bind(source_token(&entry.source, via))
    .bind(sqlx::types::Json(entry.logged_changes()))
    .bind(crate::sql::encode_datetime(chrono::Utc::now()))
    .execute(executor)
    .await?;
    Ok(())
}

/// Per-row audit emit over [`crate::sql::Pool`], dispatching to the right
/// backend helper. **It does not share a transaction with the data
/// write.** Inside an `atomic` block on `pool` it joins the block. Otherwise
/// open a transaction yourself and call the
/// per-backend `emit_one*` on it.
///
/// # Errors
/// As [`emit_one`].
pub async fn emit_one(pool: &crate::sql::Pool, entry: &PendingEntry) -> Result<(), ExecError> {
    // Inside a block the entry joins it, so it rolls back with the block.
    if crate::sql::in_block(pool) {
        return emit_many(pool, std::slice::from_ref(entry)).await;
    }
    match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => Ok(emit_one_pg(pg, entry, Via::Pool(pool)).await?),
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => Ok(emit_one_my_via(my, entry, Via::Pool(pool)).await?),
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => Ok(emit_one_sqlite_via(sq, entry, Via::Pool(pool)).await?),
    }
}

/// [`emit_one`] for a security event (a second factor, an SSO account change,
/// an agent's action), through [`crate::sql::outside_atomic`]: kept when the
/// request around it rolls back, written when its block ends.
///
/// # Errors
/// As [`emit_one`], when it ran at once.
#[cfg(any(feature = "admin", feature = "sso", feature = "mcp"))]
pub(crate) async fn emit_security(
    pool: &crate::sql::Pool,
    entry: &PendingEntry,
) -> Result<(), ExecError> {
    let (pool, entry) = (pool.clone(), entry.clone());
    crate::sql::outside_atomic(async move { emit_one(&pool, &entry).await }).await?;
    Ok(())
}

/// Codename a non-superuser needs to read the admin audit feed. Rows
/// are still limited to tables they hold `{table}.view` on. Not a CRUD
/// action, so no table's `{table}.view` grants it.
pub const VIEW_CODENAME: &str = "rustango_audit_log.view_feed";

/// Codename a non-superuser needs to run the admin audit cleanup.
/// Cleanup spans every table, whatever `{table}.view` the user holds.
pub const DELETE_CODENAME: &str = "rustango_audit_log.clean_feed";

/// A permission on the admin audit feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuditPerm {
    /// [`VIEW_CODENAME`].
    View,
    /// [`DELETE_CODENAME`].
    Delete,
}

impl AuditPerm {
    /// The codename that grants it.
    #[must_use]
    pub fn codename(self) -> &'static str {
        match self {
            Self::View => VIEW_CODENAME,
            Self::Delete => DELETE_CODENAME,
        }
    }

    /// The older name, a model table `audit`'s own CRUD codename.
    fn legacy_codename(self) -> &'static str {
        match self {
            Self::View => "audit.view",
            Self::Delete => "audit.delete",
        }
    }

    /// `true` when `perms` grants it. The legacy name counts only while
    /// no model uses table `audit`.
    #[must_use]
    pub fn granted_by(self, perms: &std::collections::HashSet<String>) -> bool {
        self.held_by(|c| perms.contains(c))
    }

    /// [`Self::granted_by`] against any codename check.
    pub(crate) fn held_by(self, has: impl Fn(&str) -> bool) -> bool {
        has(self.codename())
            || (has(self.legacy_codename())
                && crate::core::ModelEntry::for_table("audit").is_none())
    }
}

/// Filter for the admin's audit-log activity feed. Every field is
/// optional; `None` means the column is not constrained. [`list`] and
/// [`count`] turn this into a WHERE clause.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct AuditFilter {
    pub entity_table: Option<String>,
    pub entity_pk: Option<String>,
    pub operation: Option<String>,
    pub source: Option<String>,
}

with_setters!(AuditFilter {
    with_entity_table => entity_table: Option<String>,
    with_entity_pk => entity_pk: Option<String>,
    with_operation => operation: Option<String>,
    with_source => source: Option<String>,
});

impl AuditFilter {
    /// Collect the active filters as `(column, value)` pairs. The order is
    /// stable because it drives placeholder numbering.
    fn active_pairs(&self) -> Vec<(&'static str, &str)> {
        let mut out = Vec::with_capacity(4);
        if let Some(v) = self.entity_table.as_deref() {
            if !v.is_empty() {
                out.push(("entity_table", v));
            }
        }
        if let Some(v) = self.entity_pk.as_deref() {
            if !v.is_empty() {
                out.push(("entity_pk", v));
            }
        }
        if let Some(v) = self.operation.as_deref() {
            if !v.is_empty() {
                out.push(("operation", v));
            }
        }
        if let Some(v) = self.source.as_deref() {
            if !v.is_empty() {
                out.push(("source", v));
            }
        }
        out
    }
}

/// One page of audit entries matching `filter`, newest first. Works on
/// any backend.
///
/// # Errors
/// Driver / SQL failures from the SELECT, or a decode failure, for
/// example SQLite `changes` TEXT that is not valid JSON.
pub async fn list(
    pool: &crate::sql::Pool,
    filter: &AuditFilter,
    page_size: i64,
    offset: i64,
) -> Result<Vec<AuditEntry>, ExecError> {
    list_in(pool, filter, None, page_size, offset).await
}

/// The rows `filter` (and the optional `tables` scope) selects.
fn audit_scope(
    filter: &AuditFilter,
    tables: Option<&[String]>,
) -> crate::query::QuerySet<AuditLog> {
    let mut qs = AuditLog::objects();
    for (col, v) in filter.active_pairs() {
        qs = qs.filter(col, v.to_owned());
    }
    if let Some(tables) = tables {
        qs = qs.where_(crate::core::Column::is_in(
            AuditLog::entity_table,
            tables.to_vec(),
        ));
    }
    qs
}

/// [`list`] limited to rows whose `entity_table` is in `tables`
/// (`None` = every table). The admin feed's per-user scope.
pub(crate) async fn list_in(
    pool: &crate::sql::Pool,
    filter: &AuditFilter,
    tables: Option<&[String]>,
    page_size: i64,
    offset: i64,
) -> Result<Vec<AuditEntry>, ExecError> {
    use crate::sql::FetcherPool as _;
    if tables.is_some_and(<[String]>::is_empty) {
        return Ok(Vec::new());
    }
    let rows = audit_scope(filter, tables)
        .order_by(&[("occurred_at", true), ("id", true)])
        .limit(page_size)
        .offset(offset)
        .fetch(pool)
        .await?;
    rows.into_iter()
        .map(AuditEntry::try_from)
        .collect::<Result<_, _>>()
        .map_err(ExecError::from)
}

/// Total row count for the audit-log pager, using the same
/// [`AuditFilter`] as [`list`].
///
/// # Errors
/// Driver / SQL failures from the SELECT COUNT(*).
pub async fn count(pool: &crate::sql::Pool, filter: &AuditFilter) -> Result<i64, ExecError> {
    count_in(pool, filter, None, None).await
}

/// [`count`] limited to `tables`, as [`list_in`], reading at most `limit` rows.
pub(crate) async fn count_in(
    pool: &crate::sql::Pool,
    filter: &AuditFilter,
    tables: Option<&[String]>,
    limit: Option<i64>,
) -> Result<i64, ExecError> {
    use crate::sql::CounterPool as _;
    if tables.is_some_and(<[String]>::is_empty) {
        return Ok(0);
    }
    let qs = audit_scope(filter, tables);
    match limit {
        Some(n) => qs.limit(n).count(pool).await,
        None => qs.count(pool).await,
    }
}

/// `(value, count)` facets for the audit-log side panel, ordered by count
/// descending then value ascending. `column` must be `entity_table`,
/// `operation` or `source`.
///
/// # Errors
/// Driver / SQL failures from the SELECT, or `Error::ColumnNotFound` when
/// `column` is not one of the three allowed names.
pub async fn facet_counts(
    pool: &crate::sql::Pool,
    column: &str,
) -> Result<Vec<(String, i64)>, ExecError> {
    use crate::core::{AggregateExpr, SqlValue};
    let col: &'static str = match column {
        "entity_table" => "entity_table",
        "operation" => "operation",
        "source" => "source",
        _ => return Err(sqlx::Error::ColumnNotFound(column.to_owned()).into()),
    };
    let rows = AuditLog::objects()
        .values(&[col])
        .annotate("facet_count", AggregateExpr::Count(None))
        .order_by(&[("facet_count", true), (col, false)])
        .fetch(pool)
        .await?;
    rows.into_iter()
        .map(|mut r| match (r.remove(col), r.remove("facet_count")) {
            (Some(SqlValue::String(v)), Some(SqlValue::I64(n))) => Ok((v, n)),
            _ => Err(sqlx::Error::Protocol("audit facet: unexpected column type".into()).into()),
        })
        .collect()
}

/// Batched audit emit on any backend: chunked multi-row INSERTs, all in
/// one transaction.
///
/// Empty input returns at once.
///
/// # Errors
/// Driver / SQL failures from the INSERT(s) or the transaction.
pub async fn emit_many(pool: &crate::sql::Pool, entries: &[PendingEntry]) -> Result<(), ExecError> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut tx = crate::sql::write_tx(pool).await?;
    emit_many_tx(&mut tx, entries).await?;
    tx.commit().await
}

/// The audit entries of one row, on every backend.
///
/// The `changes` column
/// is JSON on PG and MySQL and TEXT on SQLite; both decode into
/// `serde_json::Value`, so the audit panel renders the same everywhere.
///
/// # Errors
/// Driver / SQL failures from the SELECT, or a JSON decode failure, for
/// example SQLite TEXT that is not valid JSON.
pub async fn fetch_for_entity(
    pool: &crate::sql::Pool,
    entity_table: &str,
    entity_pk: &str,
) -> Result<Vec<AuditEntry>, ExecError> {
    use crate::sql::FetcherPool as _;
    let rows = AuditLog::objects()
        .filter("entity_table", entity_table.to_owned())
        .filter("entity_pk", entity_pk.to_owned())
        .order_by(&[("occurred_at", true), ("id", true)])
        .fetch(pool)
        .await?;
    rows.into_iter()
        .map(AuditEntry::try_from)
        .collect::<Result<_, _>>()
        .map_err(ExecError::from)
}

/// Delete audit entries older than a cutoff, on every backend.
///
/// The cutoff is
/// computed in Rust and bound, so the SQL needs no
/// `NOW() - INTERVAL '… day'`.
///
/// `cutoff_days = 0` clears the whole table. A negative value clamps to 0;
/// one reaching before 1970 deletes nothing.
///
/// **Under tenancy, pass a tenant-scoped pool.** The audit table is
/// per-tenant, so this trims only the tenant `pool` points at. Pass a
/// registry pool in schema mode and it trims `public` alone, reports
/// success, and every tenant's history keeps growing. Fan out with
/// [`crate::tenancy::for_each_tenant`].
///
/// # Errors
/// Driver / SQL failures from the DELETE.
pub async fn cleanup_older_than(
    pool: &crate::sql::Pool,
    cutoff_days: i64,
) -> Result<u64, ExecError> {
    use crate::core::SqlValue;
    let cutoff_ts = cutoff_before(cutoff_days);
    let sql = audit_cleanup_older_than_sql(pool.dialect());
    // SQLite binds the cutoff twice: once for the indexed range, once for
    // the second leg. Both use the canonical spelling — the second leg
    // normalises the stored column, not the cutoff, so no legacy-shaped
    // value is ever bound here.
    let mut binds = vec![SqlValue::DateTime(cutoff_ts)];
    if pool.dialect().kind() == crate::sql::DialectKind::Sqlite {
        binds.push(SqlValue::DateTime(cutoff_ts));
    }
    crate::sql::raw_execute_pool(&sql, binds, pool).await
}

/// Keep only the newest `keep` audit entries per row, on every backend.
///
/// `ROW_NUMBER() OVER (PARTITION BY …)` works on PG, MySQL 8+ and
/// SQLite 3.25+, so only identifier quoting differs.
///
/// `keep = 0` clears the whole table; negative values clamp to 0.
///
/// # Errors
/// Driver / SQL failures from the DELETE. On MySQL 5.7 or SQLite 3.24 and
/// older you get an "unsupported window function" error; there, write
/// your own retention DELETE instead.
pub async fn cleanup_keep_last_n(pool: &crate::sql::Pool, keep: i64) -> Result<u64, ExecError> {
    use crate::core::SqlValue;
    let keep = keep.max(0);
    let sql = audit_cleanup_keep_last_n_sql(pool.dialect());
    crate::sql::raw_execute_pool(&sql, vec![SqlValue::I64(keep)], pool).await
}

/// One `audit-cleanup` rule, shared by the single-database and tenancy verbs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retention {
    OlderThanDays(i64),
    KeepLast(i64),
}

impl Retention {
    /// At most one of `--days` / `--keep-last`; with neither, `configured`
    /// (`[audit] retention_days`) as `--days`. 0 or less deletes everything, so needs `yes`.
    pub(crate) fn from_flags(
        days: Option<i64>,
        keep_last: Option<i64>,
        yes: bool,
        configured: Option<i64>,
    ) -> Result<Self, String> {
        let from_settings = days.is_none() && keep_last.is_none();
        let rule = match (days, keep_last) {
            (Some(n), None) => Self::OlderThanDays(n),
            (None, Some(n)) => Self::KeepLast(n),
            (None, None) => match configured {
                Some(n) => Self::OlderThanDays(n),
                None => {
                    return Err("audit-cleanup requires --days <N> or --keep-last <N>, \
                         or [audit] retention_days in the settings"
                        .into())
                }
            },
            (Some(_), Some(_)) => {
                return Err("--days and --keep-last are mutually exclusive".into())
            }
        };
        let (Self::OlderThanDays(n) | Self::KeepLast(n)) = rule;
        if n <= 0 && !yes {
            let source = if from_settings {
                "[audit] retention_days"
            } else {
                "a retention"
            };
            return Err(format!(
                "{source} of 0 or less deletes every audit entry; pass --yes to confirm"
            ));
        }
        Ok(rule)
    }

    /// Apply the rule to the audit log `pool` points at.
    pub(crate) async fn prune(self, pool: &crate::sql::Pool) -> Result<u64, ExecError> {
        match self {
            Self::OlderThanDays(n) => cleanup_older_than(pool, n).await,
            Self::KeepLast(n) => cleanup_keep_last_n(pool, n).await,
        }
    }
}

/// Run a `DeleteQuery` and emit its audit entry in one transaction, so
/// the row and its audit record commit together. No row is written when
/// nothing was deleted. Used by the generated `Model::delete_pool`.
///
/// # Errors
/// Any [`crate::sql::ExecError`] from compile, bind or execute, plus
/// `sqlx::Error` from the audit emit (wrapped as `ExecError::Driver`).
pub async fn delete_one_with_audit(
    pool: &crate::sql::Pool,
    query: &crate::core::DeleteQuery,
    entry: &PendingEntry,
) -> Result<u64, crate::sql::ExecError> {
    // SQLite: the cascade reads before it deletes, so lock at BEGIN.
    let mut tx = crate::sql::write_tx(pool).await?;
    let affected = crate::sql::delete_tx(query, &mut tx).await?;
    if affected > 0 {
        emit_one_tx(&mut tx, entry).await?;
    }
    tx.commit().await?;
    Ok(affected)
}

/// Emit an audit entry inside an open `PoolTx`, so callers stay on the
/// `PoolTx` API instead of unwrapping the backend variant themselves.
async fn emit_one_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    entry: &PendingEntry,
) -> Result<(), sqlx::Error> {
    let pool = tx.pool_id().clone();
    let via = Via::Tx(&pool);
    match &mut tx.conn {
        #[cfg(feature = "postgres")]
        crate::sql::TxConn::Postgres(t) => emit_one_pg(&mut **t, entry, via).await,
        #[cfg(feature = "mysql")]
        crate::sql::TxConn::Mysql(t) => emit_one_my_via(&mut **t, entry, via).await,
        #[cfg(feature = "sqlite")]
        crate::sql::TxConn::Sqlite(t) => emit_one_sqlite_via(&mut **t, entry, via).await,
    }
}

/// Run an `UpdateQuery` and emit its audit entry in one transaction,
/// unless nothing was updated. Used by the generated `Model::save_pool`.
///
/// The entry is a **snapshot**: `changes` holds the values after the
/// write, with no `before` side. For a field-level diff, use
/// [`save_one_with_diff`], which runs the pre-UPDATE SELECT.
///
/// # Errors
/// Any [`crate::sql::ExecError`] from compile, bind or execute, plus
/// `sqlx::Error` from the audit emit.
pub async fn save_one_with_audit(
    pool: &crate::sql::Pool,
    query: &crate::core::UpdateQuery,
    entry: &PendingEntry,
) -> Result<u64, crate::sql::ExecError> {
    query.validate()?;
    let stmt = pool.render(|d| d.compile_update(query))?;
    let mut tx = crate::sql::write_tx(pool).await?;
    let affected = crate::sql::raw_execute_stmt_tx(&mut tx, stmt).await?;
    if affected > 0 {
        emit_one_tx(&mut tx, entry).await?;
    }
    tx.commit().await?;
    Ok(affected)
}

/// Who writes an admin write's audit entry.
#[cfg(feature = "admin")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffEmit {
    /// The helper, in the write's transaction: a failed emit undoes the write.
    InTx,
    /// The caller, which gets the entry back: best-effort after commit,
    /// or batched into its own transaction.
    Deferred,
}

#[cfg(feature = "admin")]
impl DiffEmit {
    /// An `audit(...)` model audits in the write's tx; others best-effort.
    pub(crate) fn for_model(model: &crate::core::ModelSchema) -> Self {
        if model.audit_track.is_some() {
            Self::InTx
        } else {
            Self::Deferred
        }
    }
}

/// Write `entries` in the caller's `tx`: a failed emit fails the write.
#[cfg(feature = "admin")]
pub(crate) async fn emit_in_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    entries: &[PendingEntry],
) -> Result<(), crate::sql::ExecError> {
    emit_many_tx(tx, entries).await
}

/// Outcome of [`update_one_with_row_diff_tx`].
#[cfg(feature = "admin")]
#[derive(Debug)]
pub(crate) enum RowDiffWrite {
    /// The locked read found no row: nothing was written.
    Gone,
    /// The UPDATE ran; `deferred` is the entry left for the caller.
    Written { deferred: Option<PendingEntry> },
}

/// Lock the row `before` selects in `tx`, build the entry from that row,
/// then UPDATE. A concurrent edit cannot slip between the diff's read and
/// the write. The caller commits, so later writes can share the tx.
#[cfg(feature = "admin")]
pub(crate) async fn update_one_with_row_diff_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &crate::core::UpdateQuery,
    mut before: crate::core::SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
    entry_of: impl FnOnce(&serde_json::Value) -> Option<PendingEntry>,
    emit: DiffEmit,
) -> Result<RowDiffWrite, crate::sql::ExecError> {
    query.validate()?;
    // Nothing to SET (an untouched edit): only the locked read runs.
    let stmt = if query.set.is_empty() {
        None
    } else {
        Some(tx.render(|d| d.compile_update(query))?)
    };
    before.lock_mode = Some(crate::core::LockMode {
        silent_on_sqlite: true,
        ..crate::core::LockMode::default()
    });
    let Some(row) = crate::sql::select_one_row_as_json_tx(tx, &before, fields).await? else {
        return Ok(RowDiffWrite::Gone);
    };
    let entry = entry_of(&row);
    let affected = match stmt {
        Some(stmt) => crate::sql::raw_execute_stmt_tx(tx, stmt).await?,
        None => 0,
    };
    let entry = entry.filter(|_| affected > 0);
    if let (DiffEmit::InTx, Some(entry)) = (emit, &entry) {
        emit_one_tx(tx, entry).await?;
    }
    Ok(RowDiffWrite::Written {
        deferred: entry.filter(|_| emit == DiffEmit::Deferred),
    })
}

/// INSERT `query` in the caller's `tx`, then build its entry from the new
/// PK. With [`DiffEmit::InTx`] the entry commits with the row;
/// otherwise it comes back for the caller's best-effort emit.
#[cfg(feature = "admin")]
pub(crate) async fn insert_one_with_entry_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &crate::core::InsertQuery,
    pk_field: &crate::core::FieldSchema,
    entry_of: impl FnOnce(&crate::core::SqlValue) -> PendingEntry,
    emit: DiffEmit,
) -> Result<(crate::core::SqlValue, Option<PendingEntry>), crate::sql::ExecError> {
    let returning = crate::sql::insert_returning_tx(query, tx).await?;
    let pk = crate::sql::inserted_pk(query, &returning, pk_field)?;
    let entry = entry_of(&pk);
    if emit == DiffEmit::InTx {
        emit_one_tx(tx, &entry).await?;
    }
    Ok((pk, (emit == DiffEmit::Deferred).then_some(entry)))
}

/// Run an `InsertQuery`, write the assigned PK back into `model`, then
/// emit `entry(model)` in the same transaction, so the audit row carries
/// the real PK. Used by the generated `Model::insert_pool` for audited
/// models.
///
/// MySQL fills in only the first `Auto<T>` field (one `LAST_INSERT_ID()`),
/// so other tracked `Auto` and generated fields audit as `null` there.
///
/// # Errors
/// Any [`crate::sql::ExecError`] from compile, bind, execute or PK
/// decode, plus `sqlx::Error` from the audit emit.
pub async fn insert_one_with_audit<M>(
    pool: &crate::sql::Pool,
    query: &crate::core::InsertQuery,
    model: &mut M,
    entry: impl FnOnce(&M, AuditOp) -> PendingEntry,
) -> Result<(), crate::sql::ExecError>
where
    M: crate::sql::AssignAutoPkPool,
{
    let mut tx = crate::sql::write_tx(pool).await?;
    let (returning, op) = insert_or_upsert_tx(&mut tx, query).await?;
    crate::sql::apply_auto_pk(returning, model)?;
    emit_one_tx(&mut tx, &entry(model, op)).await?;
    tx.commit().await?;
    Ok(())
}

/// Run `query` in `tx`, with whether it inserted (`Create`) or updated
/// (`Update`): a `DoUpdate` upsert runs a `DoNothing` pass first and
/// upserts only when that skipped.
async fn insert_or_upsert_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &crate::core::InsertQuery,
) -> Result<(crate::sql::InsertReturningPool, AuditOp), crate::sql::ExecError> {
    if !matches!(
        query.on_conflict,
        Some(crate::core::ConflictClause::DoUpdate { .. })
    ) {
        return Ok((
            crate::sql::insert_returning_tx(query, tx).await?,
            AuditOp::Create,
        ));
    }
    if !tx.dialect().supports_returning() {
        return Err(crate::sql::ExecError::AuditUnsupported {
            table: query.model.table,
            reason: "without RETURNING an audited upsert cannot tell an insert from an update",
        });
    }
    let mut probe = query.clone();
    probe.on_conflict = Some(crate::core::ConflictClause::DoNothing);
    match crate::sql::insert_returning_tx(&probe, tx).await {
        Ok(row) => Ok((row, AuditOp::Create)),
        Err(crate::sql::ExecError::Driver(sqlx::Error::RowNotFound)) => Ok((
            crate::sql::insert_returning_tx(query, tx).await?,
            AuditOp::Update,
        )),
        Err(e) => Err(e),
    }
}

/// Write `entries` in the caller's `tx`, for the derive's audited bulk insert.
#[doc(hidden)]
pub async fn __emit_many_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    entries: &[PendingEntry],
) -> Result<(), crate::sql::ExecError> {
    emit_many_tx(tx, entries).await
}

/// Emit a batch of entries inside an open `PoolTx`, in bind-limit-sized
/// multi-row INSERTs.
async fn emit_many_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    entries: &[PendingEntry],
) -> Result<(), crate::sql::ExecError> {
    let via = Via::Tx(tx.pool_id());
    let stmts = entries
        .chunks(audit_rows_per_insert(tx.dialect()))
        .map(|chunk| audit_insert_stmt(tx.dialect(), chunk, via))
        .collect::<Result<Vec<_>, _>>()?;
    crate::sql::execute_batches_tx(tx, stmts).await.map(drop)
}

/// PKs per bulk-write statement: under SQLite's oldest bind limit (999).
const BULK_AUDIT_CHUNK: usize = 500;

/// `pk IN (pks)` on `model`.
fn pk_in(
    model: &'static crate::core::ModelSchema,
    pks: Vec<crate::core::SqlValue>,
) -> Result<crate::core::WhereExpr, crate::sql::ExecError> {
    let pk = model
        .primary_key()
        .ok_or(crate::sql::ExecError::MissingPrimaryKey { table: model.table })?;
    Ok(crate::core::WhereExpr::Predicate(crate::core::Filter::new(
        pk.column,
        crate::core::Op::In,
        crate::core::SqlValue::List(pks),
    )))
}

/// Rows matching `where_clause`, read in `tx` (`FOR UPDATE` on PG/MySQL).
async fn rows_in_tx<M>(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    where_clause: crate::core::WhereExpr,
    lock: bool,
) -> Result<Vec<M>, crate::sql::ExecError>
where
    M: crate::sql::DecodeModel,
{
    let mut select = crate::core::SelectQuery::new(model).where_clause(where_clause);
    if lock {
        select.lock_mode = Some(crate::core::LockMode {
            silent_on_sqlite: true,
            ..crate::core::LockMode::default()
        });
    }
    crate::sql::select_rows_tx_with_related::<M>(&select, tx).await
}

/// `true` when only the row's own columns decide whether it matches, so
/// writing other rows cannot move it in or out of the set.
fn is_row_local(where_clause: &crate::core::WhereExpr) -> bool {
    use crate::core::WhereExpr as W;
    match where_clause {
        W::Predicate(_) => true,
        W::And(items) | W::Or(items) | W::Xor(items) => items.iter().all(is_row_local),
        W::Not(child) => is_row_local(child),
        _ => false,
    }
}

/// Rows a bulk write goes through, one locked page of
/// [`BULK_AUDIT_CHUNK`] at a time, inside the write's transaction.
enum Pages<M> {
    /// Row-local WHERE: `… AND pk > last ORDER BY pk LIMIT n FOR UPDATE`.
    Keyset {
        where_clause: crate::core::WhereExpr,
        last: Option<crate::core::SqlValue>,
        done: bool,
    },
    /// The WHERE reads other rows (a subquery, e.g. a `limit()` bound),
    /// which our own writes would shift, so the set is read once.
    Pinned(std::vec::IntoIter<M>),
}

impl<M> Pages<M>
where
    M: crate::sql::HasPkValue + crate::sql::DecodeModel,
{
    async fn start(
        tx: &mut crate::sql::PoolTx<'_>,
        model: &'static crate::core::ModelSchema,
        where_clause: &crate::core::WhereExpr,
    ) -> Result<Self, crate::sql::ExecError> {
        if is_row_local(where_clause) {
            return Ok(Self::Keyset {
                where_clause: where_clause.clone(),
                last: None,
                done: false,
            });
        }
        let rows: Vec<M> = rows_in_tx(tx, model, where_clause.clone(), true).await?;
        Ok(Self::Pinned(rows.into_iter()))
    }

    /// The next page; empty when the set is exhausted.
    async fn next(
        &mut self,
        tx: &mut crate::sql::PoolTx<'_>,
        model: &'static crate::core::ModelSchema,
    ) -> Result<Vec<M>, crate::sql::ExecError> {
        match self {
            Self::Pinned(rows) => Ok(rows.by_ref().take(BULK_AUDIT_CHUNK).collect()),
            Self::Keyset {
                where_clause,
                last,
                done,
            } => {
                if *done {
                    return Ok(Vec::new());
                }
                let pk = model
                    .primary_key()
                    .ok_or(crate::sql::ExecError::MissingPrimaryKey { table: model.table })?;
                let mut page_where = where_clause.clone();
                if let Some(last) = last.take() {
                    page_where.push_and(crate::core::WhereExpr::Predicate(
                        crate::core::Filter::new(pk.column, crate::core::Op::Gt, last),
                    ));
                }
                let mut select = crate::core::SelectQuery::new(model).where_clause(page_where);
                select.order_by = vec![crate::core::OrderItem::column(pk.column, false)];
                select.limit = Some(BULK_AUDIT_CHUNK as i64);
                select.lock_mode = Some(crate::core::LockMode {
                    silent_on_sqlite: true,
                    ..crate::core::LockMode::default()
                });
                let rows: Vec<M> =
                    crate::sql::select_rows_tx_with_related::<M>(&select, tx).await?;
                *done = rows.len() < BULK_AUDIT_CHUNK;
                *last = rows.last().map(M::__rustango_pk_value_impl);
                Ok(rows)
            }
        }
    }
}

/// Run a bulk `DeleteQuery` with one `Delete` audit row per deleted row,
/// all in one transaction. Matching rows are locked and deleted by PK a
/// page at a time, so the audit set is exactly the deleted set.
///
/// # Errors
/// As [`delete_one_with_audit`], plus the pre-delete SELECT.
pub async fn delete_many_with_audit<M>(
    pool: &crate::sql::Pool,
    query: &crate::core::DeleteQuery,
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<u64, crate::sql::ExecError>
where
    M: crate::sql::HasPkValue + crate::sql::DecodeModel,
{
    delete_each_with_audit(pool, std::slice::from_ref(query), entry).await
}

/// [`delete_many_with_audit`] over several queries in one transaction:
/// the generated `destroy` past the bind cap.
///
/// # Errors
/// As [`delete_many_with_audit`].
#[doc(hidden)]
pub async fn delete_each_with_audit<M>(
    pool: &crate::sql::Pool,
    queries: &[crate::core::DeleteQuery],
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<u64, crate::sql::ExecError>
where
    M: crate::sql::HasPkValue + crate::sql::DecodeModel,
{
    let mut tx = crate::sql::write_tx(pool).await?;
    let mut affected = 0;
    for query in queries {
        let mut pages = Pages::<M>::start(&mut tx, query.model, &query.where_clause).await?;
        loop {
            let chunk = pages.next(&mut tx, query.model).await?;
            if chunk.is_empty() {
                break;
            }
            let pks = chunk.iter().map(M::__rustango_pk_value_impl).collect();
            let delete = crate::core::DeleteQuery {
                model: query.model,
                where_clause: pk_in(query.model, pks)?,
            };
            affected += crate::sql::delete_tx(&delete, &mut tx).await?;
            let entries: Vec<PendingEntry> = chunk.iter().map(&entry).collect();
            emit_many_tx(&mut tx, &entries).await?;
        }
    }
    tx.commit().await?;
    Ok(affected)
}

/// Run a bulk `UpdateQuery` with one `Update` audit row per updated row,
/// all in one transaction. Rows are locked a page at a time, updated by
/// PK, then re-read so each entry is an after-write snapshot, as on `save_pool`.
///
/// # Errors
/// As [`save_one_with_audit`], plus the SELECTs around the update.
pub async fn update_many_with_audit<M>(
    pool: &crate::sql::Pool,
    query: &crate::core::UpdateQuery,
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<u64, crate::sql::ExecError>
where
    M: crate::sql::HasPkValue + crate::sql::DecodeModel,
{
    let pk = query
        .model
        .primary_key()
        .ok_or(crate::sql::ExecError::MissingPrimaryKey {
            table: query.model.table,
        })?;
    // The after-write re-read is by PK, so a PK change would go unaudited.
    if query.set.iter().any(|a| a.column == pk.column) {
        return Err(crate::sql::ExecError::AuditUnsupported {
            table: query.model.table,
            reason: "a bulk update cannot change the primary key",
        });
    }
    let mut tx = crate::sql::write_tx(pool).await?;
    let mut pages = Pages::<M>::start(&mut tx, query.model, &query.where_clause).await?;
    let mut affected = 0;
    loop {
        let chunk = pages.next(&mut tx, query.model).await?;
        if chunk.is_empty() {
            break;
        }
        let pks: Vec<crate::core::SqlValue> =
            chunk.iter().map(M::__rustango_pk_value_impl).collect();
        let update = crate::core::UpdateQuery::new(
            query.model,
            query.set.clone(),
            pk_in(query.model, pks.clone())?,
        );
        affected += crate::sql::update_tx(&update, &mut tx).await?;
        let after: Vec<M> =
            rows_in_tx(&mut tx, query.model, pk_in(query.model, pks)?, false).await?;
        let entries: Vec<PendingEntry> = after.iter().map(&entry).collect();
        emit_many_tx(&mut tx, &entries).await?;
    }
    tx.commit().await?;
    Ok(affected)
}

/// Audited `UPDATE` runner a model hands to generic code, through
/// `Model::__rustango_audited_update`.
pub type AuditedUpdate = for<'a> fn(
    &'a crate::sql::Pool,
    &'a crate::core::UpdateQuery,
    AuditOp,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<u64, crate::sql::ExecError>> + Send + 'a>,
>;

/// Audited `DELETE` runner, through `Model::__rustango_audited_delete`.
pub type AuditedDelete = for<'a> fn(
    &'a crate::sql::Pool,
    &'a crate::core::DeleteQuery,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<u64, crate::sql::ExecError>> + Send + 'a>,
>;

/// Audited cascade reader, through `Model::__rustango_audited_cascade`:
/// the rows matching the WHERE, locked in the transaction, as
/// `(pk, delete entry)` pairs.
pub type AuditedCascade = for<'a, 't> fn(
    &'a mut crate::sql::PoolTx<'t>,
    crate::core::WhereExpr,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<Vec<(crate::core::SqlValue, PendingEntry)>, crate::sql::ExecError>,
            > + Send
            + 'a,
    >,
>;

/// Rows of `model` matching `rows`, locked in `tx`, with their `Delete`
/// entries; backs `Model::__rustango_audited_cascade`.
///
/// # Errors
/// As the SELECT.
#[doc(hidden)]
pub async fn cascade_rows<M>(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    rows: crate::core::WhereExpr,
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<Vec<(crate::core::SqlValue, PendingEntry)>, crate::sql::ExecError>
where
    M: crate::sql::HasPkValue + crate::sql::DecodeModel,
{
    let found: Vec<M> = rows_in_tx(tx, model, rows, true).await?;
    Ok(found
        .iter()
        .map(|r| (r.__rustango_pk_value_impl(), entry(r)))
        .collect())
}

/// Audited `create` recorder, through `Model::__rustango_audited_create`:
/// re-reads the new row by PK in the insert's transaction and emits its entry.
pub type AuditedCreate = for<'a, 't> fn(
    &'a mut crate::sql::PoolTx<'t>,
    crate::core::SqlValue,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), crate::sql::ExecError>> + Send + 'a>,
>;

/// Audited `update` recorder, through `Model::__rustango_audited_update_record`:
/// re-reads the updated row by PK in the update's transaction.
pub type AuditedUpdateRecord = for<'a, 't> fn(
    &'a mut crate::sql::PoolTx<'t>,
    crate::core::SqlValue,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), crate::sql::ExecError>> + Send + 'a>,
>;

/// Builds the entry of a row a write returned whole, through
/// `Model::__rustango_audited_row`; `None` when no row came back (MySQL).
pub type AuditedRow = fn(
    &crate::sql::InsertReturningPool,
    AuditOp,
) -> Option<Result<PendingEntry, crate::sql::ExecError>>;

/// The `M` in `row`, as `entry` records it.
#[doc(hidden)]
pub fn entry_of_row<M: crate::sql::DecodeModel>(
    row: &crate::sql::InsertReturningPool,
    entry: impl Fn(&M) -> PendingEntry,
) -> Option<Result<PendingEntry, crate::sql::ExecError>> {
    row.model::<M>().map(|m| m.map(|m| entry(&m)))
}

/// Every column of `model`: what an [`AuditedRow`] needs returned.
fn whole_row(model: &crate::core::ModelSchema) -> Vec<&'static str> {
    model.scalar_fields().map(|f| f.column).collect()
}

/// A failed audit entry of a write on `table`.
fn audit_failed(
    table: &'static str,
) -> impl FnOnce(crate::sql::ExecError) -> crate::sql::ExecError {
    move |e| crate::sql::ExecError::AuditWrite {
        table,
        source: Box::new(e),
    }
}

/// A one-row update that can run inside a caller's transaction with its
/// audit entry. Absent for a model whose audit runs only on a pool.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
#[derive(Clone, Copy)]
pub(crate) struct TxUpdate(Option<UpdateRecorder>);

/// Who records an update in its transaction.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
#[derive(Clone, Copy)]
enum UpdateRecorder {
    Derived(AuditedUpdateRecord, Option<AuditedRow>),
    #[cfg(feature = "_dynmodels")]
    Runtime(&'static crate::core::ModelSchema),
}

#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
impl TxUpdate {
    /// `Ok(None)` when `model` audits updates but has no in-transaction
    /// recorder (a hand-written `ModelEntry`): its update must go through
    /// [`update`], or its audit entry would be lost. That unlocked write is
    /// refused when the row needs a locked re-check (`rechecks`).
    pub(crate) fn for_model(
        model: &'static crate::core::ModelSchema,
        rechecks: bool,
    ) -> Result<Option<Self>, crate::sql::ExecError> {
        #[cfg(feature = "_dynmodels")]
        if runtime::audits(model) {
            return Ok(Some(Self(Some(UpdateRecorder::Runtime(model)))));
        }
        let entry = crate::core::ModelEntry::for_schema(model);
        Self::for_entry(entry, model.table, rechecks)
    }

    fn for_entry(
        entry: Option<&crate::core::ModelEntry>,
        table: &'static str,
        rechecks: bool,
    ) -> Result<Option<Self>, crate::sql::ExecError> {
        let Some(entry) = entry else {
            return Ok(Some(Self(None)));
        };
        match (entry.audited_update_record(), entry.audited_update()) {
            (Some(record), _) => Ok(Some(Self(Some(UpdateRecorder::Derived(
                record,
                entry.audited_row(),
            ))))),
            (None, Some(_)) if rechecks => Err(crate::sql::ExecError::AuditUnsupported {
                table,
                reason: "a scoped or hooked update needs an in-transaction audit",
            }),
            (None, Some(_)) => Ok(None),
            (None, None) => Ok(Some(Self(None))),
        }
    }

    /// Run `query` in `tx`, then record the row `pk` re-read.
    ///
    /// # Errors
    /// As [`crate::sql::update_tx`], plus the audit write.
    #[cfg(feature = "template_views")]
    pub(crate) async fn run(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        query: &crate::core::UpdateQuery,
        pk: crate::core::SqlValue,
    ) -> Result<u64, crate::sql::ExecError> {
        Ok(self.run_returning(tx, query, pk, &[]).await?.0)
    }

    /// [`Self::run`], also handing back the `returning` columns of the row it
    /// wrote. No row when none are asked for, or for a runtime model.
    ///
    /// # Errors
    /// As [`Self::run`]; MySQL has no RETURNING.
    pub(crate) async fn run_returning(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        query: &crate::core::UpdateQuery,
        pk: crate::core::SqlValue,
        returning: &[&'static str],
    ) -> Result<(u64, Option<crate::sql::InsertReturningPool>), crate::sql::ExecError> {
        #[cfg(feature = "_dynmodels")]
        if let Some(UpdateRecorder::Runtime(_)) = self.0 {
            return Ok((runtime::update(tx, query, AuditOp::Update).await?, None));
        }
        let table = query.model.table;
        let by_row = match self.0 {
            Some(UpdateRecorder::Derived(_, by_row)) if tx.dialect().supports_returning() => by_row,
            _ => None,
        };
        let (n, row) = if let Some(by_row) = by_row {
            // The entry comes from the row the UPDATE returns, not from a re-read.
            let all = whole_row(query.model);
            let rows = crate::sql::update_returning_tx(tx, query, &all).await?;
            let entries: Result<Vec<_>, _> = rows
                .iter()
                .filter_map(|row| by_row(row, AuditOp::Update))
                .collect();
            let entries = entries.map_err(audit_failed(table))?;
            emit_many_tx(tx, &entries)
                .await
                .map_err(audit_failed(table))?;
            (rows.len() as u64, rows.into_iter().next())
        } else {
            let (n, row) = if returning.is_empty() {
                (crate::sql::update_tx(query, tx).await?, None)
            } else {
                let rows = crate::sql::update_returning_tx(tx, query, returning).await?;
                (rows.len() as u64, rows.into_iter().next())
            };
            if n > 0 {
                self.record(tx, table, pk).await?;
            }
            (n, row)
        };
        Ok((n, row.filter(|_| !returning.is_empty())))
    }

    /// Record the row `pk` as updated: its links changed, no column did.
    ///
    /// # Errors
    /// A failed audit write.
    pub(crate) async fn record(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        table: &'static str,
        pk: crate::core::SqlValue,
    ) -> Result<(), crate::sql::ExecError> {
        let Some(record) = self.0 else {
            return Ok(());
        };
        let recorded = match record {
            UpdateRecorder::Derived(record, _) => record(tx, pk).await,
            #[cfg(feature = "_dynmodels")]
            UpdateRecorder::Runtime(model) => {
                runtime::record(tx, model, &[pk], AuditOp::Update).await
            }
        };
        recorded.map_err(audit_failed(table))
    }
}

/// Which of `model`'s writes lose their audit entry inside a transaction: a
/// hand-written entry may have only a recorder that runs on a pool.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) fn outside_tx(
    model: &'static crate::core::ModelSchema,
    updates: bool,
    deletes: bool,
) -> Option<&'static str> {
    entry_outside_tx(
        crate::core::ModelEntry::for_schema(model),
        model.table,
        (updates, deletes),
    )
}

#[cfg(any(feature = "admin", feature = "tenancy"))]
fn entry_outside_tx(
    entry: Option<&crate::core::ModelEntry>,
    table: &'static str,
    (updates, deletes): (bool, bool),
) -> Option<&'static str> {
    if updates && TxUpdate::for_entry(entry, table, true).is_err() {
        return Some("an update");
    }
    (deletes && cascade_reader(entry, table).is_err()).then_some("a delete")
}

/// The reader an audited delete of `entry` in a transaction needs; `None`
/// when deletes are not audited.
#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "template_views",
    feature = "_dynmodels"
))]
fn cascade_reader(
    entry: Option<&crate::core::ModelEntry>,
    table: &'static str,
) -> Result<Option<AuditedCascade>, crate::sql::ExecError> {
    if !entry.is_some_and(|e| e.audited_delete().is_some() || e.audited_update().is_some()) {
        return Ok(None);
    }
    match entry.and_then(|e| e.audited_cascade()) {
        Some(reader) => Ok(Some(reader)),
        None => Err(crate::sql::ExecError::AuditUnsupported {
            table,
            reason: "an audited delete in a transaction needs the derived reader",
        }),
    }
}

/// Reads the rows an audited delete takes, with their entries.
#[derive(Clone, Copy)]
pub(crate) enum CascadeReader {
    Derived(AuditedCascade),
    #[cfg(feature = "_dynmodels")]
    Runtime(&'static crate::core::ModelSchema),
}

impl CascadeReader {
    /// `None` when deletes of `model` are not audited.
    #[cfg(any(feature = "admin", feature = "template_views", feature = "_dynmodels"))]
    fn of(model: &'static crate::core::ModelSchema) -> Result<Option<Self>, crate::sql::ExecError> {
        #[cfg(feature = "_dynmodels")]
        if runtime::audits(model) {
            return Ok(Some(Self::Runtime(model)));
        }
        let entry = crate::core::ModelEntry::for_schema(model);
        Ok(cascade_reader(entry, model.table)?.map(Self::Derived))
    }

    async fn read(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        rows: crate::core::WhereExpr,
    ) -> Result<Vec<(crate::core::SqlValue, PendingEntry)>, crate::sql::ExecError> {
        match self {
            Self::Derived(read) => read(tx, rows).await,
            #[cfg(feature = "_dynmodels")]
            Self::Runtime(model) => runtime::cascade_rows(tx, model, rows).await,
        }
    }
}

/// Delete, or soft delete by `stamp`, the rows `row` selects in the caller's
/// `tx`, audited as [`delete`] and [`update_as`] audit them.
/// `by_pk` re-reads the rows after a soft delete, which leaves their scope;
/// only those the stamp changed are audited.
///
/// # Errors
/// As the write and the emit; an audited model with no in-transaction
/// reader is [`crate::sql::ExecError::AuditUnsupported`].
#[cfg(any(feature = "admin", feature = "template_views", feature = "_dynmodels"))]
pub(crate) async fn remove_rows_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    (row, by_pk): (crate::core::WhereExpr, crate::core::WhereExpr),
    stamp: Option<&crate::core::UpdateQuery>,
) -> Result<u64, crate::sql::ExecError> {
    let reader = CascadeReader::of(model)?;
    let (n, entries) = match stamp {
        None => {
            let entries = match reader {
                Some(r) => r.read(tx, row.clone()).await?,
                None => Vec::new(),
            };
            let q = crate::core::DeleteQuery {
                model,
                where_clause: row,
            };
            (crate::sql::delete_tx(&q, tx).await?, entries)
        }
        Some(stamp) => {
            // The rows the stamp will change, by its own WHERE: a selected
            // row already trashed or out of scope is not audited.
            let stamped: Vec<crate::core::SqlValue> = match reader {
                Some(r) => r
                    .read(tx, stamp.where_clause.clone())
                    .await?
                    .into_iter()
                    .map(|(pk, _)| pk)
                    .collect(),
                None => Vec::new(),
            };
            let n = crate::sql::update_tx(stamp, tx).await?;
            let mut entries = match reader {
                Some(r) if n > 0 => r.read(tx, by_pk).await?,
                _ => Vec::new(),
            };
            entries.retain(|(pk, _)| stamped.contains(pk));
            for (_, e) in &mut entries {
                e.operation = AuditOp::SoftDelete;
            }
            (n, entries)
        }
    };
    if n > 0 && !entries.is_empty() {
        let entries: Vec<PendingEntry> = entries.into_iter().map(|(_, e)| e).collect();
        emit_many_tx(tx, &entries).await?;
    }
    Ok(n)
}

/// Emit a `Create` entry for the row with primary key `pk`, read in `tx`.
///
/// # Errors
/// As the re-read SELECT and the emit.
pub async fn record_create<M>(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    pk: crate::core::SqlValue,
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<(), crate::sql::ExecError>
where
    M: crate::sql::DecodeModel,
{
    record_by_pk(
        tx,
        model,
        pk,
        entry,
        "the created row was not found by its primary key",
    )
    .await
}

/// Emit an entry for the row with primary key `pk` after an update in
/// `tx`, read in `tx`.
///
/// # Errors
/// As the re-read SELECT and the emit.
#[doc(hidden)]
pub async fn record_update<M>(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    pk: crate::core::SqlValue,
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<(), crate::sql::ExecError>
where
    M: crate::sql::DecodeModel,
{
    record_by_pk(
        tx,
        model,
        pk,
        entry,
        "the updated row was not found by its primary key",
    )
    .await
}

async fn record_by_pk<M>(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    pk: crate::core::SqlValue,
    entry: impl Fn(&M) -> PendingEntry,
    missing: &'static str,
) -> Result<(), crate::sql::ExecError>
where
    M: crate::sql::DecodeModel,
{
    let rows: Vec<M> = rows_in_tx(tx, model, pk_in(model, vec![pk])?, false).await?;
    if rows.len() != 1 {
        return Err(crate::sql::ExecError::AuditUnsupported {
            table: model.table,
            reason: missing,
        });
    }
    let entries: Vec<PendingEntry> = rows.iter().map(&entry).collect();
    emit_many_tx(tx, &entries).await
}

#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "forms")),
    allow(dead_code)
)]
fn audited_create(model: &crate::core::ModelSchema) -> Option<AuditedCreate> {
    crate::core::ModelEntry::for_schema(model).and_then(|e| e.audited_create())
}

/// `true` when inserts on `model` write a `create` audit row.
#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "forms")),
    allow(dead_code)
)]
pub(crate) fn audits_creates(model: &crate::core::ModelSchema) -> bool {
    #[cfg(feature = "_dynmodels")]
    if runtime::audits(model) {
        return true;
    }
    audited_create(model).is_some()
}

/// Run `query` and return the new row's PK, writing a `create` audit row
/// in the same transaction when its model is audited.
///
/// Crate-private: an `on_conflict` insert may write no row, which the
/// create audit can't tell apart from a new one.
///
/// # Errors
/// As [`crate::sql::insert_returning_pool`], plus the audit write.
#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "forms")),
    allow(dead_code)
)]
pub(crate) async fn insert(
    pool: &crate::sql::Pool,
    query: &crate::core::InsertQuery,
    pk_field: &crate::core::FieldSchema,
) -> Result<crate::core::SqlValue, crate::sql::ExecError> {
    Ok(insert_returning(pool, query, pk_field).await?.0)
}

/// [`insert`], also handing back the RETURNING row.
///
/// # Errors
/// As [`insert`].
#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "forms")),
    allow(dead_code)
)]
pub(crate) async fn insert_returning(
    pool: &crate::sql::Pool,
    query: &crate::core::InsertQuery,
    pk_field: &crate::core::FieldSchema,
) -> Result<(crate::core::SqlValue, crate::sql::InsertReturningPool), crate::sql::ExecError> {
    if !audits_creates(query.model) {
        let returning = crate::sql::insert_returning_pool(query, pool).await?;
        let pk = crate::sql::inserted_pk(query, &returning, pk_field)?;
        return Ok((pk, returning));
    }
    let mut tx = crate::sql::write_tx(pool).await?;
    // The create recorder only has the transaction.
    let inserted = insert_returning_tx(&mut tx, query, pk_field).await?;
    tx.commit().await?;
    Ok(inserted)
}

/// [`insert`] inside the caller's transaction, attributed as [`insert`] is.
///
/// # Errors
/// As [`crate::sql::insert_returning_tx`], plus the audit write.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) async fn insert_tx_on(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &crate::core::InsertQuery,
    pk_field: &crate::core::FieldSchema,
) -> Result<crate::core::SqlValue, crate::sql::ExecError> {
    Ok(insert_returning_tx(tx, query, pk_field).await?.0)
}

#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "forms")),
    allow(dead_code)
)]
pub(crate) async fn insert_returning_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    query: &crate::core::InsertQuery,
    pk_field: &crate::core::FieldSchema,
) -> Result<(crate::core::SqlValue, crate::sql::InsertReturningPool), crate::sql::ExecError> {
    let entry = crate::core::ModelEntry::for_schema(query.model);
    // The entry comes from the row the INSERT returns, not from a re-read.
    let by_row = entry
        .and_then(|e| e.audited_row())
        .filter(|_| tx.dialect().supports_returning());
    let returning = if by_row.is_some() {
        let whole = query.clone().returning(whole_row(query.model));
        crate::sql::insert_returning_tx(&whole, tx).await?
    } else {
        crate::sql::insert_returning_tx(query, tx).await?
    };
    let pk = crate::sql::inserted_pk(query, &returning, pk_field)?;
    #[cfg(feature = "_dynmodels")]
    if runtime::audits(query.model) {
        let new = std::slice::from_ref(&pk);
        runtime::record(tx, query.model, new, AuditOp::Create).await?;
    }
    let failed = audit_failed(query.model.table);
    if let Some(entry) = by_row.and_then(|entry| entry(&returning, AuditOp::Create)) {
        let recorded = match entry {
            Ok(entry) => emit_many_tx(tx, &[entry]).await,
            Err(e) => Err(e),
        };
        recorded.map_err(failed)?;
    } else if let Some(record) = entry.and_then(|e| e.audited_create()) {
        record(tx, pk.clone()).await.map_err(failed)?;
    }
    Ok((pk, returning))
}

/// Run `query`, auditing each row when its model is audited. The
/// choke point for schema-driven writes that have no `M` to call.
///
/// # Errors
/// As [`update_many_with_audit`] or [`crate::sql::update_pool`].
pub async fn update(
    pool: &crate::sql::Pool,
    query: &crate::core::UpdateQuery,
) -> Result<u64, crate::sql::ExecError> {
    update_as(pool, query, AuditOp::Update).await
}

/// [`update`], recording each row as `op` (soft delete and restore).
///
/// # Errors
/// As [`update`].
pub async fn update_as(
    pool: &crate::sql::Pool,
    query: &crate::core::UpdateQuery,
    op: AuditOp,
) -> Result<u64, crate::sql::ExecError> {
    #[cfg(feature = "_dynmodels")]
    if runtime::audits(query.model) {
        let mut tx = crate::sql::write_tx(pool).await?;
        let n = runtime::update(&mut tx, query, op).await?;
        tx.commit().await?;
        return Ok(n);
    }
    match crate::core::ModelEntry::for_schema(query.model).and_then(|e| e.audited_update()) {
        Some(run) => run(pool, query, op).await,
        None => crate::sql::update_pool(query, pool).await,
    }
}

/// Run `query`, auditing each deleted row when its model is audited.
///
/// # Errors
/// As [`delete_many_with_audit`] or [`crate::sql::delete_pool`].
pub async fn delete(
    pool: &crate::sql::Pool,
    query: &crate::core::DeleteQuery,
) -> Result<u64, crate::sql::ExecError> {
    #[cfg(feature = "_dynmodels")]
    if runtime::audits(query.model) {
        let mut tx = crate::sql::write_tx(pool).await?;
        let n = runtime::delete(&mut tx, query).await?;
        tx.commit().await?;
        return Ok(n);
    }
    match crate::core::ModelEntry::for_schema(query.model).and_then(|e| e.audited_delete()) {
        Some(run) => run(pool, query).await,
        None => crate::sql::delete_pool(query, pool).await,
    }
}

/// Run a `BulkUpdateQuery` (`Model::bulk_update`) and one `Update` entry
/// per updated row, re-read after the write, in one transaction.
///
/// # Errors
/// As [`crate::sql::bulk_update_pool`], plus the re-read and the emit.
pub async fn bulk_update_with_audit<M>(
    pool: &crate::sql::Pool,
    query: &crate::core::BulkUpdateQuery,
    entry: impl Fn(&M) -> PendingEntry,
) -> Result<u64, crate::sql::ExecError>
where
    M: crate::sql::DecodeModel,
{
    if query.rows.is_empty() {
        return Ok(0);
    }
    let mut tx = crate::sql::write_tx(pool).await?;
    // Small pages also keep SQLite's per-row CTE lookup cheap.
    let stmts = tx.render(|d| {
        crate::sql::compile_bulk_update_batches(
            d,
            std::borrow::Cow::Borrowed(query),
            BULK_AUDIT_CHUNK,
        )
    })?;
    let affected = crate::sql::execute_batches_tx(&mut tx, stmts).await?;
    // Each row is `[pk, …update cols]`.
    let pks: Vec<crate::core::SqlValue> = query
        .rows
        .iter()
        .filter_map(|r| r.first().cloned())
        .collect();
    for chunk in pks.chunks(BULK_AUDIT_CHUNK) {
        let after: Vec<M> = rows_in_tx(
            &mut tx,
            query.model,
            pk_in(query.model, chunk.to_vec())?,
            false,
        )
        .await?;
        let entries: Vec<PendingEntry> = after.iter().map(&entry).collect();
        emit_many_tx(&mut tx, &entries).await?;
    }
    tx.commit().await?;
    Ok(affected)
}

/// Run a conflict-handling bulk insert (`bulk_upsert`,
/// `bulk_insert_or_ignore`) with one audit row per row it wrote, in
/// one transaction. Each row is first tried with `DoNothing`; only
/// the rows that skipped go to the `DoUpdate`, audited as `Update`.
///
/// The first pass runs one statement per row. On PG a row deleted by
/// another transaction between the passes is recorded as `Update`. MySQL
/// has no `RETURNING`, so it is refused.
///
/// # Errors
/// [`crate::sql::ExecError::AuditUnsupported`] on MySQL, else as
/// [`crate::sql::bulk_insert_pool`], plus the re-read and the emit.
pub async fn bulk_insert_with_audit<M>(
    pool: &crate::sql::Pool,
    query: &crate::core::BulkInsertQuery,
    entry: impl Fn(&M, AuditOp) -> PendingEntry,
) -> Result<(), crate::sql::ExecError>
where
    M: crate::sql::DecodeModel,
{
    if !pool.dialect().supports_returning() {
        return Err(crate::sql::ExecError::AuditUnsupported {
            table: query.model.table,
            reason:
                "without RETURNING a conflict-handling bulk insert cannot tell which rows it wrote",
        });
    }
    if query.rows.is_empty() {
        return Ok(());
    }
    let pk_field = query
        .model
        .primary_key()
        .ok_or(crate::sql::ExecError::MissingPrimaryKey {
            table: query.model.table,
        })?;
    let mut tx = crate::sql::write_tx(pool).await?;
    let mut created = Vec::new();
    let mut skipped = Vec::new();
    for row in &query.rows {
        let probe = crate::core::InsertQuery::new(query.model, query.columns.clone(), row.clone())
            .returning(vec![pk_field.column])
            .on_conflict(crate::core::ConflictClause::DoNothing);
        match crate::sql::insert_returning_tx(&probe, &mut tx).await {
            Ok(returning) => {
                created.push(crate::sql::inserted_pk(&probe, &returning, pk_field)?);
            }
            Err(crate::sql::ExecError::Driver(sqlx::Error::RowNotFound)) => {
                skipped.push(row.clone());
            }
            Err(e) => return Err(e),
        }
    }
    let mut updated = Vec::new();
    if let (Some(clause @ crate::core::ConflictClause::DoUpdate { .. }), false) =
        (&query.on_conflict, skipped.is_empty())
    {
        let upsert = crate::core::BulkInsertQuery::new(query.model, query.columns.clone(), skipped)
            .on_conflict(clause.clone())
            .generated(query.generated.clone());
        updated = crate::sql::bulk_insert_pks_tx(&mut tx, &upsert).await?;
    }
    for (pks, op) in [(created, AuditOp::Create), (updated, AuditOp::Update)] {
        for chunk in pks.chunks(BULK_AUDIT_CHUNK) {
            let rows: Vec<M> = rows_in_tx(
                &mut tx,
                query.model,
                pk_in(query.model, chunk.to_vec())?,
                false,
            )
            .await?;
            let entries: Vec<PendingEntry> = rows.iter().map(|r| entry(r, op)).collect();
            emit_many_tx(&mut tx, &entries).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Truncate an audited model's table (`Model::truncate` /
/// `truncate_cascade`) and write one bulk `Delete` entry naming it, in one
/// transaction. No per-row PK is known here.
///
/// # Errors
/// As [`crate::sql::truncate`], plus the audit emit.
pub async fn truncate_with_audit(
    pool: &crate::sql::Pool,
    model: &'static crate::core::ModelSchema,
    mode: crate::sql::TruncateMode,
) -> Result<u64, crate::sql::ExecError> {
    let entity_table = model.table;
    crate::sql::truncate_refused(model, mode)?;
    let mut tx = crate::sql::write_tx(pool).await?;
    let affected = crate::sql::truncate_tx(&mut tx, model, mode).await?;
    let entry = PendingEntry {
        entity_table,
        entity_pk: String::new(),
        operation: AuditOp::Delete,
        source: current_source(),
        changes: serde_json::json!({ "bulk": "truncate" }),
    };
    emit_one_tx(&mut tx, &entry).await?;
    tx.commit()
        .await
        .map_err(|e| crate::sql::truncate_refusal(entity_table, mode, e))?;
    Ok(affected)
}

/// The BEFORE read of an audited update: `columns` of the row at `pk_value`.
#[doc(hidden)]
#[must_use]
pub fn before_image_query(
    schema: &'static crate::core::ModelSchema,
    pk_column: &'static str,
    pk_value: crate::core::SqlValue,
    columns: &[&'static str],
) -> crate::core::SelectQuery {
    let mut q = crate::core::SelectQuery::by_pk(schema, pk_column, pk_value);
    q.projection = Some(columns.to_vec());
    // Locked, so a concurrent save can't diff against the same stale row.
    q.lock_mode = Some(crate::core::LockMode {
        silent_on_sqlite: true,
        ..crate::core::LockMode::default()
    });
    q
}

/// Per-row audited save with a field-level diff, on any backend. All of
/// it runs in one transaction:
///
/// 1. SELECT the tracked columns and decode them as the BEFORE pairs.
/// 2. Run the compiled UPDATE.
/// 3. Diff `after_pairs` against BEFORE.
/// 4. Emit an `Update` audit entry, then commit.
///
/// The closure argument types ([`crate::sql::PgReturningRow`] and its
/// siblings) resolve to uninhabited types when a backend feature is off,
/// so generated closure bodies still typecheck in any feature set.
///
/// # Errors
/// Any [`crate::sql::ExecError`] from the SELECT or UPDATE, plus
/// `sqlx::Error` from the audit emit.
#[allow(clippy::too_many_arguments)]
pub async fn save_one_with_diff<F1, F2, F3>(
    pool: &crate::sql::Pool,
    update_query: &crate::core::UpdateQuery,
    before_query: &crate::core::SelectQuery,
    entity_table: &'static str,
    entity_pk: String,
    after_pairs: Vec<(&'static str, serde_json::Value)>,
    decode_before_pg: F1,
    decode_before_my: F2,
    decode_before_sqlite: F3,
) -> Result<u64, crate::sql::ExecError>
where
    F1: FnOnce(&crate::sql::PgReturningRow) -> Vec<(&'static str, serde_json::Value)>,
    F2: FnOnce(&crate::sql::MyReturningRow) -> Vec<(&'static str, serde_json::Value)>,
    F3: FnOnce(&crate::sql::SqliteReturningRow) -> Vec<(&'static str, serde_json::Value)>,
{
    let _ = (&decode_before_pg, &decode_before_my, &decode_before_sqlite);
    update_query.validate()?;
    let stmt = pool.render(|d| d.compile_update(update_query))?;
    let (before_sql, before_params) = pool
        .render(|d| d.compile_select(before_query))?
        .into_parts();
    // SQLite's write lock at BEGIN: a deferred read-then-write fails at
    // once if another connection commits in between.
    let mut tx = crate::sql::write_tx(pool).await?;
    // Only the pre-update SELECT differs per backend: each row type is a
    // different concrete type, so each arm calls its own `decode_before_*`.
    // A failed pre-read must not let the UPDATE commit unaudited.
    let before_pairs: Option<Vec<(&'static str, serde_json::Value)>> = match &mut tx.conn {
        #[cfg(feature = "postgres")]
        crate::sql::TxConn::Postgres(t) => crate::sql::bind_pg(
            crate::sql::audited::query(before_sql),
            before_params,
            &crate::sql::temp::NO_TEMPS,
        )?
        .fetch_optional(&mut **t)
        .await?
        .map(|row| decode_before_pg(&row)),
        #[cfg(feature = "mysql")]
        crate::sql::TxConn::Mysql(t) => crate::sql::bind_my(
            crate::sql::audited::query(before_sql),
            before_params,
            &crate::sql::temp::NO_TEMPS,
        )?
        .fetch_optional(&mut **t)
        .await?
        .map(|row| decode_before_my(&row)),
        #[cfg(feature = "sqlite")]
        crate::sql::TxConn::Sqlite(t) => crate::sql::bind_sqlite(
            crate::sql::audited::query(before_sql),
            before_params,
            &crate::sql::temp::NO_TEMPS,
        )?
        .fetch_optional(&mut **t)
        .await?
        .map(|row| decode_before_sqlite(&row)),
    };
    let affected = finish_update_with_audit_diff(
        &mut tx,
        stmt,
        before_pairs,
        &after_pairs,
        entity_table,
        &entity_pk,
    )
    .await?;
    tx.commit().await?;
    Ok(affected)
}

/// Shared tail of every [`save_one_with_diff`] arm: run the compiled
/// UPDATE, then emit the audit row if a BEFORE snapshot was captured.
async fn finish_update_with_audit_diff(
    tx: &mut crate::sql::PoolTx<'_>,
    stmt: crate::sql::CompiledStatement,
    before_pairs: Option<Vec<(&'static str, serde_json::Value)>>,
    after_pairs: &[(&'static str, serde_json::Value)],
    entity_table: &'static str,
    entity_pk: &str,
) -> Result<u64, crate::sql::ExecError> {
    // Return rows-affected: 0 means the PK no longer exists.
    let _affected = crate::sql::raw_execute_stmt_tx(tx, stmt).await?;
    let entry = before_pairs.and_then(|before| {
        PendingEntry::update_diff(entity_table, entity_pk.to_owned(), &before, after_pairs)
    });
    // A guarded save that matched no row changed nothing to audit.
    if let Some(entry) = entry.filter(|_| _affected > 0) {
        emit_one_tx(tx, &entry).await?;
    }
    Ok(_affected)
}

#[cfg(test)]
mod tx_update_tests {
    use super::*;

    fn runner<'a>(
        _: &'a crate::sql::Pool,
        _: &'a crate::core::UpdateQuery,
        _: AuditOp,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<u64, crate::sql::ExecError>> + Send + 'a>,
    > {
        Box::pin(async { Ok(0) })
    }

    /// A hand-written entry with a pool runner but no recorder keeps its
    /// audit: no in-transaction update for it.
    #[test]
    fn a_pool_only_audited_update_never_runs_in_a_transaction() {
        use crate::core::{Model as _, ModelEntry};
        let schema = crate::i18n::db::Translation::SCHEMA;
        let audited =
            ModelEntry::new(schema, "app").with_audited(|| Some(runner as AuditedUpdate), || None);
        let plain = ModelEntry::new(schema, "app");
        let of = |e, rechecks| TxUpdate::for_entry(e, "t", rechecks);
        assert!(matches!(of(Some(&audited), false), Ok(None)));
        // With a row to re-check, its unlocked write is refused.
        assert!(matches!(
            of(Some(&audited), true),
            Err(crate::sql::ExecError::AuditUnsupported { .. })
        ));
        assert!(matches!(of(Some(&plain), true), Ok(Some(_))));
        assert!(matches!(of(None, true), Ok(Some(_))));
    }

    /// Such an entry cannot join a write that app code may undo.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[test]
    fn a_pool_only_audit_is_named_for_updates_and_deletes() {
        use crate::core::{Model as _, ModelEntry};
        let schema = crate::i18n::db::Translation::SCHEMA;
        let audited =
            ModelEntry::new(schema, "app").with_audited(|| Some(runner as AuditedUpdate), || None);
        let plain = ModelEntry::new(schema, "app");
        let of = |e, writes| entry_outside_tx(Some(e), "t", writes);
        assert_eq!(of(&audited, (true, true)), Some("an update"));
        assert_eq!(of(&audited, (false, true)), Some("a delete"));
        assert_eq!(of(&audited, (false, false)), None);
        assert_eq!(of(&plain, (true, true)), None);
    }
}

#[cfg(all(test, feature = "admin", feature = "tenancy", feature = "sqlite"))]
mod tx_pool_tests {
    use super::*;

    async fn audited_pool() -> crate::sql::Pool {
        let sq = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let pool = crate::sql::Pool::Sqlite(sq);
        ensure_table(&pool).await.unwrap();
        pool
    }

    async fn source_of(pool: &crate::sql::Pool) -> String {
        let sq = match pool {
            crate::sql::Pool::Sqlite(sq) => sq,
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        };
        sqlx::query_scalar("SELECT source FROM rustango_audit_log")
            .fetch_one(sq)
            .await
            .unwrap()
    }

    /// A tenant-bound source survives only on the tx opened on the scoped pool.
    #[tokio::test]
    async fn emit_in_tx_attributes_through_the_pool_the_tx_was_opened_on() {
        let (a, b) = (audited_pool().await, audited_pool().await);
        let entry = PendingEntry {
            entity_table: "t",
            entity_pk: "1".into(),
            operation: AuditOp::Action,
            source: AuditSource::User { id: "7".into() },
            changes: serde_json::json!({}),
        };
        let user = AuditSource::User { id: "7".into() };
        with_tenant_source(user, "a".into(), async {
            writing_to_tenant("a".into(), Some(&a), async {
                for pool in [&a, &b] {
                    let mut tx = crate::sql::write_transaction(pool).await.unwrap();
                    emit_in_tx(&mut tx, std::slice::from_ref(&entry))
                        .await
                        .unwrap();
                    tx.commit().await.unwrap();
                }
            })
            .await;
        })
        .await;
        assert_eq!(source_of(&a).await, "user:7");
        assert_eq!(source_of(&b).await, "system");
    }
}

#[cfg(test)]
mod retention_tests {
    use super::Retention;

    /// With neither flag, `[audit] retention_days` is the `--days`; a flag wins.
    #[test]
    fn audit_cleanup_falls_back_to_the_configured_retention() {
        assert_eq!(
            Retention::from_flags(None, None, false, Some(90)),
            Ok(Retention::OlderThanDays(90))
        );
        assert_eq!(
            Retention::from_flags(Some(7), None, false, Some(90)),
            Ok(Retention::OlderThanDays(7))
        );
        assert_eq!(
            Retention::from_flags(None, Some(5), false, Some(90)),
            Ok(Retention::KeepLast(5))
        );
        let err = Retention::from_flags(None, None, false, None).unwrap_err();
        assert!(err.contains("retention_days"), "{err}");
        // A configured 0 deletes everything too, so it still needs --yes, and says where the 0 came from.
        let err = Retention::from_flags(None, None, false, Some(0)).unwrap_err();
        assert!(err.contains("[audit] retention_days"), "{err}");
        let err = Retention::from_flags(Some(0), None, false, Some(90)).unwrap_err();
        assert!(!err.contains("retention_days"), "{err}");
    }
}

#[cfg(all(
    test,
    feature = "sqlite",
    any(feature = "admin", feature = "sso", feature = "mcp")
))]
mod security_tests {
    /// A security row written in a block that rolls back is kept, on
    /// SQLite too: it lands when the block ends.
    #[tokio::test]
    async fn a_security_row_survives_its_blocks_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("a.db").display());
        let pool = crate::sql::Pool::connect(&url).await.unwrap();
        super::ensure_table(&pool).await.unwrap();
        let entry = super::PendingEntry {
            entity_table: "rustango_users",
            entity_pk: "1".into(),
            operation: super::AuditOp::Action,
            source: super::AuditSource::System,
            changes: serde_json::json!({"event": "totp_reset"}),
        };
        let p = pool.clone();
        let rolled_back: Result<(), crate::sql::ExecError> = crate::sql::atomic(&pool, move |_| {
            Box::pin(async move {
                super::emit_security(&p, &entry).await.unwrap();
                Err(crate::sql::ExecError::AtomicAborted)
            })
        })
        .await;
        assert!(rolled_back.is_err());
        let sql = "SELECT COUNT(*) FROM rustango_audit_log";
        let rows: Vec<(i64,)> = crate::sql::raw_query_pool(sql, vec![], &pool)
            .await
            .unwrap();
        assert_eq!(rows[0].0, 1, "the security row rolled back with the block");
    }
}
