#![cfg(all(feature = "mysql", feature = "postgres"))]
//! Compile-time check that `#[derive(Model)]` emits an
//! `impl FromRow<MySqlRow>` when rustango is built with the `mysql`
//! feature. The check is the type assertion alone — if the proc-macro
//! → `__impl_my_from_row!` → `impl<'r> FromRow<'r, MySqlRow>` chain
//! breaks, this test fails to compile.
//!
//! Skipped under PG-only builds via `#![cfg(feature = "mysql")]`. The
//! existing `tests/derive_model.rs` covers the `FromRow<PgRow>` side
//! end-to-end.

#![cfg(feature = "mysql")]

use rustango::core::{Filter, Op, SelectQuery, SqlValue, WhereExpr};
use rustango::orm::audit;
use rustango::orm::audit::{AuditOp, AuditSource, PendingEntry};
use rustango::sql::{MySql, Pool};
use rustango::{migrate, sql, Model};
use serde_json::json;
use std::path::Path;

#[derive(Model)]
#[rustango(table = "mysql_from_row_users")]
#[allow(dead_code)]
pub struct User {
    #[rustango(primary_key)]
    id: i64,
    name: String,
    email: Option<String>,
    is_active: bool,
}

#[derive(Model)]
#[rustango(table = "mysql_from_row_posts")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    id: i64,
    title: String,
    body: String,
}

fn assert_my_from_row<T>()
where
    T: for<'r> sqlx::FromRow<'r, sqlx::mysql::MySqlRow>,
{
}

#[test]
fn user_model_implements_my_from_row() {
    assert_my_from_row::<User>();
    assert_my_from_row::<Post>();
}

#[test]
fn user_model_also_implements_pg_from_row() {
    // Regression guard: the macro must still emit the PG impl
    // alongside the MySQL one — the `__impl_my_from_row!` call sits
    // *after* the existing `impl FromRow<PgRow>`, but a refactor
    // that accidentally replaces (vs. adds) would silently break PG.
    fn assert_pg_from_row<T>()
    where
        T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
    {
    }
    assert_pg_from_row::<User>();
    assert_pg_from_row::<Post>();
}

#[test]
fn maybe_my_from_row_resolves_for_derived_model() {
    // The MaybeMyFromRow bound is what `select_rows_pool` and
    // `FetcherPool::fetch` use. Confirm derived models satisfy
    // it under the mysql feature config.
    // The bound itself is derive support; check it through a public fn.
    fn _probe(pool: &Pool, q: &SelectQuery) {
        let _fut = sql::select_rows_pool::<User>(q, pool);
        let _fut = sql::select_rows_pool::<Post>(q, pool);
    }
}

#[test]
fn delete_pool_method_emitted_for_non_audited_model() {
    // Compile-time check: the macro emits `delete_pool(&self, &Pool) -> impl Future`
    // for every non-audited model with a primary key. We don't await
    // (would need a live DB); just calling the method confirms it
    // resolves with the right signature.
    fn _probe(u: &User, p: &Post, pool: &Pool) {
        let _fut = u.delete(pool);
        let _fut = p.delete(pool);
    }
}

#[test]
fn aliased_my_row_decoder_emitted_for_derived_model() {
    // `__rustango_from_aliased_my_row(row, prefix)` is the
    // MySQL counterpart of `__rustango_from_aliased_row`. The proc
    // macro emits both via the cfg-gated macro_rules. Resolve the
    // function pointer to confirm presence + signature.
    fn _probe(row: &sqlx::mysql::MySqlRow, prefix: &str) {
        let _r: Result<User, _> = User::__rustango_from_aliased_my_row(row, prefix);
        let _r: Result<Post, _> = Post::__rustango_from_aliased_my_row(row, prefix);
    }
}

#[test]
fn maybe_my_load_related_resolves_for_derived_model() {
    // The MaybeMyLoadRelated marker is what future _pool join-decoding
    // executor functions will bound on. Even FK-less models satisfy it
    // because the proc macro emits an empty-arms LoadRelatedMy impl
    // (mirroring how PG's LoadRelated is universally implemented).
    fn _probe(pool: &Pool, q: &SelectQuery) {
        let _fut = sql::select_rows_pool_with_related::<User>(q, pool);
        let _fut = sql::select_rows_pool_with_related::<Post>(q, pool);
    }
}

#[test]
fn insert_pool_and_save_pool_methods_emitted() {
    // The macro emits `insert_pool(&Pool)` and
    // `save_pool(&mut self, &Pool)` for non-audited models with PKs.
    // The Auto-bearing branch returns the future borrowing &mut self;
    // the non-Auto branch borrows &self. Compile-time probe only —
    // no live DB. Each future is dropped before the next call so the
    // borrows don't overlap.
    fn _probe(u: &mut User, p: &mut Post, pool: &Pool) {
        drop(u.insert(pool));
        drop(p.insert(pool));
        drop(u.save(pool));
        drop(p.save(pool));
    }
}

#[test]
fn ddl_create_table_emits_mysql_shape() {
    // DDL writer dispatches through Dialect.
    // Verify MySQL emits backticks, TINYINT(1) for bool, LONGTEXT for
    // unbounded string, BIGINT for i64.
    use rustango::core::Model;
    use rustango::migrate::ddl::create_table_sql_with_dialect;

    let sql = create_table_sql_with_dialect(&MySql, <User as Model>::SCHEMA);
    // MySQL identifier quoting
    assert!(sql.starts_with("CREATE TABLE `mysql_from_row_users` ("));
    // BIGINT for i64 PK (no Auto<T> on this test model — plain BIGINT)
    assert!(sql.contains("`id` BIGINT"));
    // LONGTEXT for unbounded String
    assert!(sql.contains("`name` LONGTEXT"));
    // No PG-isms
    assert!(!sql.contains("\""));
    assert!(!sql.contains("BIGSERIAL"));
}

#[test]
fn ddl_create_table_pg_unchanged() {
    // Regression guard: PG-typed shim still emits identical bytes
    // to the pre-batch10 surface.
    use rustango::core::Model;
    use rustango::migrate::ddl::create_table_sql;

    let sql = create_table_sql(<User as Model>::SCHEMA);
    assert!(sql.starts_with("CREATE TABLE \"mysql_from_row_users\" ("));
    assert!(sql.contains("\"id\" BIGINT"));
    assert!(sql.contains("\"name\" TEXT"));
    assert!(!sql.contains("`"));
}

#[test]
fn apply_all_pool_and_drop_all_pool_are_callable() {
    // apply_all / drop_all take &Pool and
    // dispatch through Dialect for both DDL emission and execution.
    // Compile-time probe — the functions are async and would dial
    // the connect_lazy URL only on first execute, so we don't
    // actually run them.
    fn _probe(pool: &Pool) {
        let _fut = migrate::apply_all(pool);
        let _fut = migrate::drop_all(pool);
    }
}

#[test]
fn ledger_pool_runner_surface_is_callable() {
    // ensure_ledger / applied_set / migrate
    // make the file-based ledger runner work against either backend.
    // Compile-time probe; live exec needs a database.
    fn _probe(pool: &Pool, dir: &Path) {
        let _fut = migrate::ensure_ledger(pool);
        let _fut = migrate::applied_set(pool);
        let _fut = migrate::migrate(pool, dir);
    }
}

#[test]
fn direction_aware_pool_runners_are_callable() {
    // migrate_to / unapply / unapply_force / downgrade /
    // migrate_dry_run all have _pool variants now.
    fn _probe(pool: &Pool, dir: &Path) {
        let _fut = migrate::migrate_to(pool, dir, "0001_init");
        let _fut = migrate::unapply(pool, dir, "0001_init");
        let _fut = migrate::unapply_force(pool, dir, "0001_init");
        let _fut = migrate::downgrade(pool, dir, 1);
        let _fut = migrate::migrate_dry_run(pool, dir);
    }
}

#[test]
fn fetcher_pool_satisfies_join_bound() {
    // FetcherPool::fetch now requires LoadRelated +
    // MaybeMyLoadRelated alongside FromRow + MaybeMyFromRow. Every
    // derived Model satisfies all four bounds (FK-less models get
    // empty-arm impls), so this resolves at compile time.
    use rustango::sql::FetcherPool;
    fn _probe(pool: &Pool) {
        let _fut = User::objects().fetch(pool);
        let _fut = Post::objects().fetch(pool);
    }
}

#[test]
fn select_rows_pool_with_related_is_callable() {
    // Direct executor entry for join-aware fetch.
    use rustango::core::Model;
    fn _probe(pool: &Pool) {
        let q = SelectQuery::new(<User as Model>::SCHEMA);
        let _fut: _ = sql::select_rows_pool_with_related::<User>(&q, pool);
    }
}

#[test]
fn audit_ensure_table_pool_and_emit_one_pool_are_callable() {
    // Bi-dialect audit primitives. Compile-time probe;
    // execution would dial the pool and write to rustango_audit_log.
    fn _probe(pool: &Pool) {
        let entry = PendingEntry::new(
            "users",
            "1".into(),
            AuditOp::Update,
            AuditSource::System,
            json!({}),
        );
        let _fut = audit::ensure_table(pool);
        let _fut = audit::emit_one(pool, &entry);
    }
}

#[derive(Model)]
#[rustango(table = "mysql_from_row_audited", audit(track = "name"))]
#[allow(dead_code)]
pub struct AuditedRecord {
    #[rustango(primary_key)]
    id: i64,
    name: String,
}

#[test]
fn audited_model_gets_delete_pool() {
    // Audited models now get delete_pool too. The macro
    // routes through audit::delete_one_with_audit which opens
    // a per-backend tx wrapping DELETE + audit emit. Compile-time
    // probe; live exec needs a database.
    fn _probe(rec: &AuditedRecord, pool: &Pool) {
        let _fut = rec.delete(pool);
    }
}

#[test]
fn audited_model_with_plain_pk_gets_save_pool() {
    // Audited non-Auto-PK models get save_pool routing
    // through audit::save_one_with_audit (per-backend tx wraps
    // UPDATE + audit emit atomically; snapshot-style audit).
    fn _probe(rec: &mut AuditedRecord, pool: &Pool) {
        let _fut = rec.save(pool);
    }
}

#[derive(Model)]
#[rustango(table = "mysql_from_row_audited_auto", audit(track = "name"))]
#[allow(dead_code)]
pub struct AuditedAutoRecord {
    #[rustango(primary_key)]
    id: rustango::sql::Auto<i64>,
    name: String,
}

#[test]
fn audited_auto_pk_model_gets_insert_pool() {
    // Audited Auto-PK models get insert_pool routing
    // through audit::insert_one_with_audit (per-backend tx
    // wraps INSERT + auto-PK readback + audit emit).
    fn _probe(rec: &mut AuditedAutoRecord, pool: &Pool) {
        drop(rec.insert(pool));
        drop(rec.save(pool));
    }
}

#[test]
fn counter_pool_count_is_callable() {
    // QuerySet::count fills the QuerySet counter gap.
    use rustango::sql::CounterPool;
    fn _probe(pool: &Pool) {
        let _fut = User::objects().count(pool);
    }
}

#[test]
fn fetch_aggregate_pool_is_callable() {
    // Bi-dialect aggregate fetch via &Pool.
    use rustango::core::{AggregateQuery, Model};
    fn _probe(pool: &Pool) {
        let q = AggregateQuery::new(<User as Model>::SCHEMA, vec![]);
        let _fut: _ = sql::fetch_aggregate_pool::<(i64,)>(&q, pool);
    }
}

#[test]
fn raw_query_pool_is_callable() {
    // Raw SQL escape hatch via &Pool. Caller picks $1 / ?
    // placeholder shape per backend.
    fn _probe(pool: &Pool) {
        let binds: Vec<SqlValue> = vec![];
        let _fut: _ = sql::raw_query_pool::<User>(
            "SELECT id, name, email, is_active FROM mysql_from_row_users",
            binds,
            pool,
        );
    }
}

#[test]
fn transaction_pool_returns_pool_tx() {
    // transaction_pool opens a tx, returns a PoolTx the
    // caller commits or rolls back. Compile-time probe.
    fn _probe(pool: &Pool) {
        let _fut = sql::transaction_pool(pool);
    }
}

#[test]
fn pool_tx_commit_and_rollback_signatures() {
    // PoolTx::commit / rollback consume the tx. Compile-time probe.
    async fn _probe(pool: &Pool) -> Result<(), rustango::sql::ExecError> {
        let tx = sql::transaction_pool(pool).await?;
        tx.commit().await?;
        let tx2 = sql::transaction_pool(pool).await?;
        tx2.rollback().await?;
        Ok(())
    }
}

#[test]
fn audited_plain_pk_model_gets_insert_pool() {
    // Audited non-Auto-PK models also get insert_pool now.
    fn _probe(rec: &mut AuditedRecord, pool: &Pool) {
        let _fut = rec.insert(pool);
    }
}

#[test]
fn audit_insert_one_with_audit_pool_is_callable() {
    use rustango::core::InsertQuery;
    use rustango::core::Model;
    fn _probe(pool: &Pool, rec: &mut AuditedAutoRecord) {
        let q = InsertQuery::new(
            <AuditedAutoRecord as Model>::SCHEMA,
            vec!["name"],
            vec![SqlValue::String("seed".into())],
        )
        .returning(vec!["id"]);
        let _fut =
            audit::insert_one_with_audit(pool, &q, rec, |r, op| r.__rustango_audit_entry(op));
    }
}

#[test]
fn audit_save_one_with_audit_pool_is_callable() {
    use rustango::core::Model;
    use rustango::core::UpdateQuery;
    fn _probe(pool: &Pool) {
        let q = UpdateQuery::new(
            <AuditedRecord as Model>::SCHEMA,
            vec![rustango::core::Assignment::new(
                "name",
                SqlValue::String("changed".into()),
            )],
            WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(1))),
        );
        let entry = PendingEntry::new(
            "mysql_from_row_audited",
            "1".into(),
            AuditOp::Update,
            AuditSource::System,
            json!({}),
        );
        let _fut = audit::save_one_with_audit(pool, &q, &entry);
    }
}

#[test]
fn audit_delete_one_with_audit_pool_is_callable() {
    use rustango::core::DeleteQuery;
    use rustango::core::Model;
    fn _probe(pool: &Pool) {
        let q = DeleteQuery::new(
            <AuditedRecord as Model>::SCHEMA,
            WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(1))),
        );
        let entry = PendingEntry::new(
            "mysql_from_row_audited",
            "1".into(),
            AuditOp::Delete,
            AuditSource::System,
            json!({}),
        );
        let _fut = audit::delete_one_with_audit(pool, &q, &entry);
    }
}

#[test]
fn fetch_paginated_pool_is_callable() {
    // Single-round-trip page + total via COUNT(*) OVER ().
    fn _probe(pool: &Pool) {
        let qs = User::objects();
        let _fut = sql::fetch_paginated_pool::<User>(qs, pool);
    }
}

#[test]
fn fetch_with_prefetch_pool_is_callable() {
    // prefetch_related (1:N hydration) on either backend.
    // Compile-time probe; live exec needs a database. Use User as
    // the parent + Post as the child stand-in (test types have no
    // FK between them; the call would return an error at runtime
    // because the synthetic child_fk_column doesn't exist on Post,
    // but the bound resolution + signature is what we're checking).
    fn _probe(pool: &Pool) {
        let parent_qs = User::objects();
        let _fut: _ = sql::fetch_with_prefetch::<User, Post>(parent_qs, "user_id", pool);
    }
}

#[test]
fn migrate_embedded_pool_is_callable() {
    // Single-binary distribution path on either backend.
    fn _probe(pool: &Pool) {
        let entries: &[(&str, &str)] = &[];
        let _fut = migrate::migrate_embedded(pool, entries);
    }
}

#[test]
fn audit_mysql_ddl_uses_backticks_and_json() {
    // Confirm the MySQL-shape DDL uses backticks +
    // JSON + DATETIME(6) (no JSONB / TIMESTAMPTZ / double quotes).
    //
    // The audit table is now a `#[derive(Model)]` (`AuditLog`)
    // and its DDL is rendered through the migration engine's dialect
    // emitter (the same path `makemigrations`/`migrate` use), not a
    // hand-written `CREATE_TABLE_SQL_MYSQL` const. Render it here via
    // the MySQL dialect and assert the same MySQL-flavored shape.
    use rustango::core::Model as _;
    use rustango::migrate::{detect_changes, render_changes_split_with_dialect, SchemaSnapshot};
    use rustango::sql::Dialect;

    let snapshot = SchemaSnapshot::from_models(&[rustango::orm::audit::AuditLog::SCHEMA]);
    let changes = detect_changes(&SchemaSnapshot::default(), &snapshot);
    let batch = render_changes_split_with_dialect(&changes, &snapshot, &MySql as &dyn Dialect)
        .expect("render audit DDL for MySQL");
    let ddl = batch
        .immediate
        .iter()
        .chain(batch.deferred_fks.iter())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    assert!(ddl.contains("`rustango_audit_log`"), "got: {ddl}");
    assert!(ddl.contains("`changes`"), "got: {ddl}");
    assert!(ddl.contains("JSON"), "got: {ddl}");
    assert!(ddl.contains("DATETIME(6)"), "got: {ddl}");
    assert!(
        ddl.contains("BIGINT") && ddl.contains("AUTO_INCREMENT"),
        "got: {ddl}"
    );
    assert!(!ddl.contains("JSONB"), "got: {ddl}");
    assert!(!ddl.contains("TIMESTAMPTZ"), "got: {ddl}");
    assert!(!ddl.contains("BIGSERIAL"), "got: {ddl}");
}
