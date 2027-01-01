//! SQL compilation and execution for rustango.
//!
//! The `Clause` IR (in `rustango-core`) is dialect-neutral. This crate
//! contains the writers that turn the IR into a parameterized statement
//! per dialect — Postgres, `MySQL` and `SQLite` — plus the async executor
//! that binds and runs them. [`Pool`] is the entry point.
//!
//! # Choosing a backend
//!
//! The same models and queries emit Postgres, MySQL or SQLite SQL. You pick
//! the backend with a Cargo feature and the `DATABASE_URL` scheme.
//!
//! - **Connect with [`Pool::connect`].** It reads the URL scheme and
//!   builds the right pool. Prefer it over `rustango::sql::PgPool::connect(...)`, which
//!   only exists when the `postgres` feature is on.
//! - **[`Pool`]** is the enum every rustango API takes (`&Pool`). A
//!   concrete `rustango::sql::PgPool` / `SqlitePool` / `MySqlPool` converts into it
//!   with `From`, so you can pass either.
//! - **Enable one backend feature** (`postgres`, `mysql`, or `sqlite`) for a
//!   single-database app. Enable several to build one binary that serves any
//!   of them.
//! - Multi-tenancy works on all three: [`TenantPools`](crate::tenancy::TenantPools) is generic
//!   over the backend. Schema-mode tenancy is Postgres-only, because it uses
//!   `SET search_path`.

/// SQLite checks `DROP`/`RENAME COLUMN` against the connection's cached schema;
/// a schema read first reloads it. Run it in every migration DDL transaction.
pub(crate) const SQLITE_SCHEMA_RELOAD: &str = "SELECT COUNT(*) FROM sqlite_master";

mod array;
pub(crate) mod audited;
mod auto;
// `pub(crate)` so the hidden `__rt` module can name the derive-only traits.
pub(crate) mod backend;
mod compiled;
/// Turning a driver's connect failure into something an operator can
/// act on — which host, which cause, what to change.
pub mod connect_diagnosis;
mod dialect;
pub(crate) mod error;
pub(crate) mod executor;
mod foreign_key;
mod geometry;
mod hstore;
pub(crate) mod literal;
pub mod m2m;
#[cfg(feature = "tenancy")]
pub(crate) mod tenant_conn;
// The hidden `__impl_*!` / `__text_column_impls!` macros the derives emit.
mod macros;
#[doc(hidden)]
pub mod model_shortcuts;
// The three dialect emitters are pure IR-to-string compilation — no
// driver, no sqlx. Gating them on their driver feature made a
// tri-dialect *emission* test impossible to compile unless the binary
// also linked all three drivers, which is the opposite of the point.
// `postgres` was always ungated; these two now match it.
mod db_pool;
#[cfg(feature = "tenancy")]
pub(crate) mod logins;
pub(crate) mod mysql;
#[cfg(feature = "tenancy")]
mod mysql_logins;
mod pool;
#[cfg(all(feature = "sqlite", feature = "tenancy"))]
pub(crate) use pool::sqlite_connect_options;
#[cfg(feature = "sqlite")]
mod sqlite_checkpoint;
// The crate's `unsafe`: SQLite calls on the raw C API, one module each.
#[cfg(feature = "sqlite")]
#[allow(unsafe_code)]
mod sqlite_dqs;
#[cfg(feature = "sqlite")]
#[allow(unsafe_code)]
mod sqlite_memstatus;
#[cfg(all(feature = "mysql", feature = "tenancy"))]
pub(crate) use pool::mysql_connect_options;
#[cfg(all(feature = "postgres", feature = "tenancy"))]
pub(crate) use pool::pg_dial_host;
#[cfg(all(feature = "postgres", feature = "sse"))]
pub(crate) use pool::pg_listener_pool;
pub(crate) mod postgres;
#[cfg(feature = "tenancy")]
mod postgres_logins;
/// Per-task query counts, also at the old path `testkit::assertions::query_counter`.
pub mod query_counter;
mod range;
mod reserved;
#[cfg(feature = "admin")]
pub(crate) mod row_total;
/// Per-tenant physical names for `#[rustango(schema = "…")]`.
pub(crate) mod schema_alias;
/// Validated names for tenant database and login DDL.
pub mod server;
mod sqlite;
pub(crate) mod temp;
mod vector;
mod writers;
#[cfg(all(feature = "admin", feature = "jobs-postgres"))]
pub(crate) use executor::last_generated_id_tx;
#[cfg(feature = "jobs-postgres")]
pub(crate) use executor::{
    begin_claim, change_on, check_not_denied, claim_on, claims_alone, column_types,
    fetch_aggregate_rows_on, insert_if_changed_on, select_rows_on, select_values_on,
};
#[cfg(all(test, feature = "jobs-postgres", feature = "postgres"))]
pub(crate) use writers::compile_insert_if_changed;
#[cfg(feature = "jobs-postgres")]
pub(crate) use writers::compile_insert_lock;
#[cfg(all(
    test,
    feature = "jobs-postgres",
    feature = "sqlite",
    feature = "tenancy"
))]
pub(crate) use writers::queue::compile_value_rows;
#[doc(hidden)]
pub use writers::DeletePlan;
#[cfg(feature = "_dynmodels")]
pub(crate) use writers::{
    compile_answer, compile_fill, create_view, drop_view, inline_condition, inline_expr,
    inline_query, routines, COLUMN_SLOT,
};
pub(crate) use writers::{
    compile_date_buckets, compile_delete_plan, compile_update_returning, keep_read_joins,
    DateBucket,
};

pub use array::Array;
pub use auto::{Auto, UnsavedRow};
// Derive plumbing over raw driver rows; not public API.
#[doc(hidden)]
pub use backend::{
    apply_auto_pk, returning_has_pg, returning_has_sqlite, try_get_returning, try_get_returning_my,
    try_get_returning_sqlite, AssignAutoPkPool, MyReturningRow, PgReturningRow, SqliteReturningRow,
};
pub use compiled::{BindParams, ByPosition, CompiledStatement};
pub use connect_diagnosis::{ConnectDiagnosis, ConnectFault};
#[cfg(any(feature = "cache", feature = "sse"))]
pub(crate) use dialect::delete_batch_sql;
pub(crate) use dialect::is_uuid_expr;
#[cfg(any(feature = "cache", feature = "postgres"))]
pub(crate) use dialect::quote_qualified;
pub(crate) use dialect::BASE_TABLE;
// Its callers outside `sql` (media listing, inspectdb) are feature-gated.
#[allow(unused_imports)]
pub(crate) use mysql::{ByServer, DATA_TYPE as MYSQL_DATA_TYPE};
// Its callers are feature-gated (PG schemas, SQLite inspectdb).
#[allow(unused_imports)]
pub(crate) use dialect::quote_with;
pub(crate) use dialect::split_qualified;
pub(crate) use dialect::strip_pg_cast;
#[doc(hidden)]
pub use dialect::ListBind;
pub use dialect::{Dialect, DialectKind, TableTarget};
#[cfg(feature = "_axum")]
pub(crate) use error::note_stale;
#[cfg(feature = "admin")]
pub(crate) use error::ViolatedKey;
#[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
pub(crate) use error::{broken_rule_here, watch_stale};
pub(crate) use error::{
    driver_message, from_driver, is_outage_driver, is_permission_denied, is_transient_driver,
    retry_error,
};
pub use error::{is_mysql_dup_index_error, is_pg_dup_object_error, ExecError, SqlError};
#[cfg(any(feature = "template_views", feature = "admin", feature = "tenancy"))]
pub(crate) use error::{Refusal, STILL_REFERENCED};
pub use geometry::{Point, SRID_WGS84};
pub use hstore::HStore;
pub(crate) use literal::is_plain_literal;
pub use range::Range;
pub use schema_alias::{
    compile_with_names, tenant_databases, tenant_databases_on, tenant_schema, tenant_schema_on,
    tenant_schema_strict, tenant_schema_strict_on, with_schema_names, CurrentTask,
    SchemaAliasError, SchemaNames, SchemaSource,
};
pub use server::{
    AdminRight, Collation, DatabaseName, InvalidName, Login, LoginName, LoginPassword,
    ServerAccount,
};
pub use temp::{TempConn, TempHost, TempModel, TempTableError};
pub use vector::Vector;
// Always-on: tri-dialect entry points + traits that don't pin on PG.
#[cfg(any(
    all(feature = "signals", feature = "sso"),
    feature = "jobs-postgres",
    feature = "cache",
    feature = "sse"
))]
pub(crate) use executor::after_commit_on;
#[cfg(feature = "_axum")]
pub(crate) use executor::atomic_request;
#[cfg(all(feature = "tenancy", feature = "admin"))]
pub(crate) use executor::claim_write_tx;
#[cfg(any(feature = "jobs", feature = "cache"))]
pub(crate) use executor::in_any_block;
#[cfg(feature = "tenancy")]
pub(crate) use executor::insert_or_ignore_tx;
#[cfg(feature = "jobs-postgres")]
pub(crate) use executor::lock_for_insert_tx;
#[cfg(feature = "tenancy")]
pub(crate) use executor::lock_on;
#[cfg(feature = "tenancy")]
pub(crate) use executor::own_claim_transaction;
#[cfg(feature = "sse")]
pub(crate) use executor::raw_write;
#[cfg(any(feature = "tenancy", feature = "cache"))]
pub(crate) use executor::refuse_in_block;
pub(crate) use executor::rolled_back;
#[cfg(feature = "mysql")]
pub use executor::row_to_json_my;
#[cfg(feature = "sqlite")]
pub use executor::row_to_json_sqlite;
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) use executor::select_key_batches;
#[cfg(feature = "template_views")]
pub(crate) use executor::select_stored_uuids;
#[cfg(feature = "admin")]
pub(crate) use executor::stored_json;
pub(crate) use executor::{
    bulk_insert_pks_tx, compile_bulk_insert_batches, compile_bulk_update_batches, count_rows_on,
    count_stmt_on, execute_batches_tx, fetch_in_chunks, fetch_select_in_chunks,
    fetch_values_list_on, inserted_pk, rows_per_batch, run_delete_statements_tx, truncate_refusal,
    truncate_refused, truncate_tx, write_tx,
};
pub(crate) use executor::{caught, in_block, refuse_ddl_in_block, Ddl};
#[cfg(feature = "serializer")]
pub(crate) use executor::{check_prefetch_related, prefetch_related_of};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) use executor::{commit_then, AfterCommit};
pub(crate) use executor::{ensure_indexes, index_names, BootIndex};
// Only the ViewSet's serializer render path reads hidden parents as unloaded.
#[cfg(feature = "_dynmodels")]
pub(crate) use executor::cells_as_json_strict_on;
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) use executor::select_rows_scoped_related;
pub(crate) use executor::update_returning_tx;
pub(crate) use executor::{in_migration_step, migration_step};
pub(crate) use executor::{raw_rows_as_json_strict_tx, select_rows_as_json_strict_tx};
// The executor's entry points. `FetcherPool` & co are derive-implemented:
// prefer `QuerySet<T>: FetcherPool<T>` as a bound.
#[cfg(any(feature = "tenancy", feature = "jobs-postgres"))]
pub(crate) use executor::Cancel;
pub use executor::{
    AtomicOptions, AtomicTx, CounterPool, ExistsPool, ExplainFormat, ExplainOptions, FetcherPool,
    FetcherTx, FlatScalar, Isolation, Page, PoolConn, PoolTx, PooledConn, RawRow, RawRows,
    RetryError, RetryOptions, ReusableExecutor, SqlExecutor, TxConn, TxGuard, TxSetting,
    UpdaterPool, __reverse_fk_key, __rustango_dedupe_by_pk, __rustango_delete_all_or_none,
    __rustango_in_batches, __rustango_require_join, atomic, atomic_retry, atomic_with,
    bulk_insert_pool, bulk_insert_tx, bulk_update_pool, column_takes, count_rows_pool, count_tx,
    delete_pool, delete_tx, explain_pool, fetch_aggregate_dict, fetch_aggregate_pool,
    fetch_dates_pool, fetch_datetimes_pool, fetch_paginated_pool, fetch_with_prefetch,
    fetch_with_prefetch_filtered, get_or_create, get_or_create_as, get_or_create_tx, in_atomic,
    insert_or_ignore, insert_pool, insert_tx, on_commit, on_commit_pending, outside_atomic,
    own_transaction, raw_execute_on, raw_execute_pool, raw_execute_tx, raw_insert_id, raw_query_on,
    raw_query_pool, raw_query_rows, raw_query_tx, run_ddl_idempotent, select_one_row_as_json,
    select_one_row_pool, select_rows_as_json, select_rows_pool, transaction_pool, try_get_at,
    try_get_flat, try_get_flat_my, try_get_flat_scaled, try_get_flat_sqlite, update_or_create,
    update_or_create_tx, update_pool, update_tx, write_transaction,
};
// Derive plumbing: related-row reads and the per-backend RETURNING row.
#[doc(hidden)]
pub use executor::{
    fetch_with_prefetch_related, fetch_with_prefetch_related_filtered, insert_returning_pool,
    insert_returning_tx, select_rows_pool_with_related, select_rows_tx_with_related,
    InsertReturningPool,
};
#[doc(hidden)]
pub use executor::{
    DecodeModel, FkPkAccess, HasPkValue, LoadRelated, MaybeMyFromRow, MaybeMyLoadRelated,
    MaybeMyScalar, MaybePgFromRow, MaybePgScalar, MaybeSqliteFromRow, MaybeSqliteLoadRelated,
    MaybeSqliteScalar,
};
// For the framework modules that open joined writes or read through the executor.
#[cfg(feature = "passwords")]
pub(crate) use executor::one_row_as_json_on;
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub(crate) use executor::run_on;
#[cfg(all(feature = "serializer", any(feature = "admin", feature = "tenancy")))]
pub(crate) use executor::select_one_row_both_tx;
#[cfg(any(
    feature = "tenancy",
    feature = "admin-staff",
    feature = "jobs-postgres"
))]
pub(crate) use executor::RowRef;
#[allow(unused_imports)]
pub(crate) use executor::WriteTx;
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) use executor::{select_one_row_as_json_tx, select_rows_as_json_tx};
pub(crate) use executor::{select_rows_as_json_with, CellDecode, OnBadCell};
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) use executor::{stored_key, stored_keys};
pub use executor::{truncate, truncate_cascade, SaveIf, TruncateMode};
// The public API has no `&PgPool` wrappers and no
// `Fetcher`/`Counter`/`Updater`/`Deleter` extension traits.
// Use the tri-dialect `_pool` family
// (`insert_pool`, `update_pool`, `select_rows_pool`, `count_rows_pool`,
// …) or the inherent `_on` methods on QuerySet / UpdateBuilder
// (`fetch_on`, `count_on`, `delete_on`, `execute_on`). `row_to_json` is
// still useful for raw-row decoders and stays exported.
#[cfg(feature = "postgres")]
pub use executor::row_to_json;

/// Operations on a borrowed [`SqlExecutor`] rather than a pool, for one
/// connection you have already scoped (tenancy schema mode's `search_path`).
pub use executor::{
    annotate_count_children_on, bulk_update_on, fetch_aggregate_on, fetch_dates_on,
    fetch_datetimes_on, fetch_with_prefetch_on, fetch_with_prefetch_related_on,
};
/// Writes on any [`SqlExecutor`].
pub use executor::{bulk_insert_on, insert_on, update_on};

/// The write path the `#[derive(Model)]` methods share. Not public API.
#[doc(hidden)]
pub mod __macro_internals {
    use chrono::Utc;

    pub use super::executor::refuse_audited;
    pub use super::executor::refuse_unreadable_pk;
    pub use super::executor::{
        bulk_insert_on, bulk_insert_owned_on, delete_on, insert_on, insert_owned_on,
        insert_returning_on, update_on,
    };
    pub use super::executor::{row_saved, save_if_outcome, write_tx, WriteTx};

    /// The clock for `auto_now*` and soft-delete stamps, cut to the
    /// microseconds every backend stores, so the copy kept on `self` equals the row.
    #[must_use]
    pub fn now_micros() -> chrono::DateTime<Utc> {
        use chrono::SubsecRound as _;
        Utc::now().trunc_subsecs(6)
    }
}

#[cfg(feature = "tenancy")]
pub(crate) use db_pool::smallest_split_pool;
pub use db_pool::{DbConn, DbPool, DbPoolOptions, DbTx};
/// The per-dialect binders, so nothing outside `executor` copies them.
#[cfg(feature = "mysql")]
pub(crate) use executor::bind_my;
#[cfg(feature = "postgres")]
pub(crate) use executor::bind_pg;
#[cfg(feature = "sqlite")]
pub(crate) use executor::bind_sqlite;
/// Raw runners for a statement already checked when it was built.
pub(crate) use executor::{raw_execute_stmt_tx, raw_query_stmt};
pub use foreign_key::{ForeignKey, __FkField};
pub use m2m::{GenericM2MManager, M2MManager};
pub use mysql::MySql;
pub(crate) use pool::scheme_kind;
#[cfg(all(feature = "postgres", feature = "tenancy"))]
pub(crate) use pool::tag_role;
#[cfg(feature = "tenancy")]
pub(crate) use pool::tag_tenant_database;
#[cfg(any(feature = "jobs-postgres", feature = "tenancy", feature = "sse"))]
pub(crate) use pool::within;
pub(crate) use pool::PoolId;
#[cfg(any(feature = "_dynmodels", feature = "cache"))]
pub(crate) use pool::PoolRef;
pub(crate) use pool::PoolRole;
pub(crate) use pool::TenantPlace;
#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
pub(crate) use pool::MAX_CONNECTIONS_ENV;
#[cfg(feature = "jobs-postgres")]
pub(crate) use pool::STEP_TIMEOUT;
#[cfg(feature = "tenancy")]
pub(crate) use pool::{checkout_check, tuning as pool_tuning};
pub use pool::{configure_pools, Pool, PoolError, PoolTuning, SqliteCheckpoint, SqliteSynchronous};
#[cfg(feature = "_dynmodels")]
pub(crate) use pool::{tenant_of, tenant_schema_of};
/// A Postgres [`DbPool`].
#[cfg(feature = "postgres")]
pub type PgPool = DbPool<sqlx::Postgres>;
/// Options for a [`PgPool`].
#[cfg(feature = "postgres")]
pub type PgPoolOptions = DbPoolOptions<sqlx::Postgres>;
/// A MySQL [`DbPool`].
#[cfg(feature = "mysql")]
pub type MySqlPool = DbPool<sqlx::MySql>;
/// Options for a [`MySqlPool`].
#[cfg(feature = "mysql")]
pub type MySqlPoolOptions = DbPoolOptions<sqlx::MySql>;
/// A SQLite [`DbPool`].
#[cfg(feature = "sqlite")]
pub type SqlitePool = DbPool<sqlx::Sqlite>;
/// Options for a [`SqlitePool`].
#[cfg(feature = "sqlite")]
pub type SqlitePoolOptions = DbPoolOptions<sqlx::Sqlite>;
pub use postgres::Postgres;
/// The canonical `SQLite` timestamp encoder. Gated because its only
/// caller is the `SQLite` bind path, which needs the driver linked.
#[cfg(feature = "sqlite")]
pub(crate) use sqlite::encode_datetime;
#[cfg(feature = "sqlite")]
pub(crate) use sqlite::is_now_expr;
pub use sqlite::Sqlite;
/// The "already canonical?" shape test. Ungated: the `save_if` guard
/// renders it through `Dialect` in every build.
pub(crate) use sqlite::SQLITE_CANONICAL_GLOB;
/// The one text shape a `SQLite` datetime column may hold.
/// `pub(crate)` because the migration sweep and `audit`'s retention
/// DELETE need it and `sql::sqlite` is a private module — an internal
/// contract between the writers and those two readers, not API.
///
/// Ungated, matching the dialect emitters above: the retention DELETE
/// builds its `SQLite` branch through `Dialect`, and that renderer
/// compiles in every build whether or not the driver is linked.
pub(crate) use sqlite::SQLITE_DATETIME_FORMAT;
pub(crate) use sqlite::SQLITE_UUID_V4;

/// Re-exported so `#[derive(Model)]` output can name `sqlx` types without
/// requiring downstream crates to add their own dependency on it.
#[doc(hidden)]
pub use sqlx;
