#[cfg(feature = "admin")]
use crate::admin::AdminUser;
#[cfg(all(feature = "tenancy", feature = "totp"))]
use crate::auth::totp::TotpSecret;
#[cfg(feature = "tenancy")]
use crate::auth::User;
#[cfg(feature = "tenancy")]
use crate::core::tenant::Org;
use crate::core::{Model, ModelSchema};
use crate::migrate::{ddl, ensure, MigrateError, SchemaChange, SchemaSnapshot};
#[cfg(all(feature = "postgres", feature = "tenancy"))]
use crate::sql::sqlx::Postgres;
use crate::sql::Pool;
#[cfg(feature = "tenancy")]
use crate::tenancy;
#[cfg(feature = "tenancy")]
use crate::tenancy::manage::api::CreateTenantOpts;
#[cfg(feature = "tenancy")]
use crate::tenancy::provision::ProvisionRequest;
#[cfg(feature = "tenancy")]
use crate::tenancy::{provision, Authenticated};
#[cfg(all(feature = "postgres", feature = "tenancy"))]
use crate::tenancy::{TenancyError, TenantPools};
use crate::{migrate, sql};
#[cfg(feature = "admin")]
use axum::Router;

/// Create every managed framework table (`rustango_*`) for the pool's
/// dialect, sourced from each model's `SCHEMA`.
///
/// Mirrors [`crate::migrate::apply_all`] (tables → FK constraints →
/// column/table comments) but **filtered to framework-owned tables**, so
/// user models registered in the test's inventory aren't created here.
/// Tables use `CREATE TABLE IF NOT EXISTS`, so it's safe to call on a
/// database whose framework tables were already bootstrapped.
///
/// # Errors
/// Any DDL failure ([`MigrateError`]).
pub async fn create_framework_tables(pool: &Pool) -> Result<(), MigrateError> {
    emit_tables(pool, &framework_models()).await
}

/// Managed `rustango_*` models, one per table by the migration's own rule,
/// so inventory order never decides which model builds a shared table.
fn framework_models() -> Vec<&'static ModelSchema> {
    let entries = inventory::iter::<crate::core::ModelEntry>
        .into_iter()
        .filter(|e| e.schema.owns_table() && e.schema.table.starts_with("rustango_"));
    crate::migrate::snapshot::one_owner_per_table(entries)
        .into_iter()
        .map(|e| e.schema)
        .collect()
}

/// Create the given models' tables for the pool's dialect, from their
/// `SCHEMA`, then the auto-created M2M junctions between them. Same
/// create → constraints → comments sequence as
/// [`create_framework_tables`].
///
/// # Errors
/// Any DDL failure ([`MigrateError`]).
pub async fn create_tables(
    pool: &Pool,
    models: &[&'static ModelSchema],
) -> Result<(), MigrateError> {
    emit_tables(pool, models).await?;
    create_junctions(pool, models).await
}

/// Create a single model's table (convenience over [`create_tables`]).
/// Its M2M junctions are not created: see [`create_junctions`].
///
/// # Errors
/// Any DDL failure ([`MigrateError`]).
pub async fn create_tables_for<M: Model>(pool: &Pool) -> Result<(), MigrateError> {
    emit_tables(pool, &[M::SCHEMA]).await
}

/// Create the auto-created M2M junctions of `models` as migrations build
/// them, FKs included. Only junctions whose two ends are both in `models`
/// are made; create their tables first.
///
/// # Errors
/// Any DDL failure ([`MigrateError`]).
pub async fn create_junctions(
    pool: &Pool,
    models: &[&'static ModelSchema],
) -> Result<(), MigrateError> {
    let snapshot = SchemaSnapshot::from_models_forced(models);
    let junctions: Vec<SchemaChange> =
        migrate::detect_changes(&SchemaSnapshot::default(), &snapshot)
            .into_iter()
            .filter(|c| match c {
                SchemaChange::CreateM2MTable {
                    src_table,
                    dst_table,
                    ..
                } => [src_table, dst_table]
                    .iter()
                    .all(|t| models.iter().any(|m| m.table == t.as_str())),
                _ => false,
            })
            .collect();
    ensure::apply_changes_idempotent(pool, &snapshot, &junctions).await?;
    Ok(())
}

/// Create the given models' tables inside a specific SQL schema
/// (Postgres per-tenant `"{schema}"."rustango_…"`).
///
/// Intended for the schema-storage-mode tenancy tests, which create the
/// framework tables under a per-tenant Postgres schema. Only the
/// `CREATE TABLE` target is schema-qualified, so this is correct for
/// tables without cross-`rustango_` foreign keys (e.g. `rustango_users`,
/// the sole in-schema table the suite needs). Postgres-only.
///
/// # Errors
/// Any DDL failure ([`MigrateError`]).
pub async fn create_tables_in_schema(
    pool: &Pool,
    schema: &str,
    models: &[&'static ModelSchema],
) -> Result<(), MigrateError> {
    let dialect = pool.dialect();
    for model in models {
        let bare = ddl::create_table_if_not_exists_sql_with_dialect(dialect, model);
        let quoted = dialect.quote_ident(model.table);
        let qualified_target = format!("\"{schema}\".{quoted}");
        // Replace only the CREATE-target occurrence (first), leaving any
        // later references untouched — safe for the FK-less in-schema
        // tables the suite creates.
        let sql = bare.replacen(&quoted, &qualified_target, 1);
        ensure::run_statements(pool, &[sql]).await?;
    }
    emit_changes(pool, models, Some(schema), |c| {
        matches!(
            c,
            SchemaChange::CreateIndex { .. } | SchemaChange::AddCheckConstraint { .. }
        )
    })
    .await
}

/// The CHECK rules of the new tables of `models`, as migrations write them.
async fn emit_checks(pool: &Pool, models: &[&'static ModelSchema]) -> Result<(), MigrateError> {
    if models.is_empty() {
        return Ok(());
    }
    let is_check = |c: &SchemaChange| matches!(c, SchemaChange::AddCheckConstraint { .. });
    let dialect = pool.dialect();
    if !dialect.alters_by_rebuild() {
        return emit_changes(pool, models, None, is_check).await;
    }
    // SQLite takes them only in `CREATE TABLE`: one rebuild writes them all.
    for model in models.iter().filter(|m| !m.check_constraints.is_empty()) {
        let snapshot = SchemaSnapshot::from_models_forced(&[*model]);
        let first = migrate::detect_changes(&SchemaSnapshot::default(), &snapshot)
            .into_iter()
            .find(is_check);
        let batch =
            migrate::render_changes_split_with_dialect(first.as_slice(), &snapshot, dialect)
                .map_err(MigrateError::Validation)?;
        if let Some(rebuild) = batch.rebuild {
            ensure::run_statements(pool, &rebuild.statements(dialect)).await?;
        }
    }
    Ok(())
}

/// The changes of the models' migration that `wanted` picks, as the migrate
/// renderer emits them. `None` is the current schema.
async fn emit_changes(
    pool: &Pool,
    models: &[&'static ModelSchema],
    schema: Option<&str>,
    wanted: impl Fn(&SchemaChange) -> bool,
) -> Result<(), MigrateError> {
    let snapshot = SchemaSnapshot::from_models_forced(models);
    let changes: Vec<SchemaChange> = migrate::detect_changes(&SchemaSnapshot::default(), &snapshot)
        .into_iter()
        .filter(wanted)
        .collect();
    match schema {
        Some(s) => {
            ensure::apply_changes_idempotent_in(pool, &snapshot, &changes, Some(s)).await?;
        }
        None => ensure::apply_changes_idempotent(pool, &snapshot, &changes).await?,
    }
    Ok(())
}

/// Shared create → constraints → comments walk, matching
/// [`crate::migrate::apply_all`] but with `IF NOT EXISTS` tables.
async fn emit_tables(pool: &Pool, models: &[&'static ModelSchema]) -> Result<(), MigrateError> {
    let dialect = pool.dialect();
    for model in models {
        ddl::check_on_delete(dialect, model).map_err(MigrateError::Validation)?;
    }
    // Suites boot in parallel: PG's `IF NOT EXISTS` loses races on catalog rows.
    if let Some(sql) = ddl::ci_text_extension_sql(dialect, models) {
        ensure::run_statements(pool, &[sql.to_owned()]).await?;
    }
    // A table that is there keeps its rules: adding them again would fail.
    let mut new = Vec::new();
    for model in models.iter().filter(|m| !m.check_constraints.is_empty()) {
        if !migrate::try_table_exists_here(pool, model.table).await? {
            new.push(*model);
        }
    }
    let tables: Vec<String> = models
        .iter()
        .map(|model| ddl::create_table_if_not_exists_sql_with_dialect(dialect, model))
        .collect();
    ensure::run_statements(pool, &tables).await?;
    emit_checks(pool, &new).await?;
    for model in models {
        // A re-run finds the FK already there, quietly on PG.
        let constraints = ddl::create_constraints_sql_with_dialect(dialect, model);
        ensure::run_statements(pool, &constraints).await?;
    }
    for model in models {
        for sql in ddl::column_comment_statements_with_dialect(dialect, model) {
            sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
        }
    }
    for model in models {
        for sql in ddl::table_comment_statements_with_dialect(dialect, model) {
            sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
        }
    }
    emit_changes(pool, models, None, |c| {
        matches!(c, SchemaChange::CreateIndex { .. })
    })
    .await
}

/// Apply every framework (`rustango_*`) table, registry + tenant scope,
/// to `pool` from one snapshot: tables, indexes, then FK constraints.
///
/// Use this in tests that need the full framework schema in one call.
///
/// # Errors
/// Any generation or apply failure ([`MigrateError`]).
///
/// Available in any build (not just `tenancy`) — the `media` subsystem's
/// tests use it to materialize the media tables from the migration render
/// path with no `tenancy` feature.
pub async fn migrate_framework(pool: &Pool) -> Result<(), MigrateError> {
    // Deduped snapshot of every framework (`rustango_*`) table — the
    // shared audit/content_types tables appear once — materialized in one
    // pass (tables → indexes → FK ALTERs), exactly what the migration
    // engine emits. Fresh-DB use only (tests).
    let snapshot = SchemaSnapshot::from_models(&framework_models());
    // `apply_idempotent` judges errors by number, not English text, so a
    // failed setup is not reported as `Ok`.
    migrate::apply_idempotent(pool, &snapshot)
        .await
        .map_err(|e| MigrateError::Validation(format!("{e}")))?;
    Ok(())
}

/// Migrate one schema-mode tenant, creating its schema and every framework
/// tenant table, as `migrate-tenants` would; a tenant pool refuses a bare schema.
///
/// # Errors
/// Anything [`crate::tenancy::migrate_one_tenant`] raises.
#[cfg(all(feature = "tenancy", feature = "postgres"))]
pub async fn migrate_schema_tenant(
    pools: &TenantPools<Postgres>,
    org: &Org,
    registry_url: &str,
) -> Result<(), TenancyError> {
    let dir = tempfile::tempdir()
        .map_err(|e| TenancyError::Validation(format!("no temp dir for migrations: {e}")))?;
    tenancy::migrate_one_tenant(pools, org, dir.path(), registry_url, None).await?;
    Ok(())
}

/// [`migrate_schema_tenant`] for a bare schema, through an unsaved org named after it.
///
/// # Errors
/// As [`migrate_schema_tenant`].
#[cfg(all(feature = "tenancy", feature = "postgres"))]
pub async fn migrate_schema(
    pools: &TenantPools<Postgres>,
    schema: &str,
    registry_url: &str,
) -> Result<(), TenancyError> {
    let org = org_with(|o| {
        o.slug = schema.to_owned();
        o.storage_mode = crate::core::tenant::StorageMode::Schema;
        o.schema_name = Some(schema.to_owned());
    });
    migrate_schema_tenant(pools, &org, registry_url).await
}

/// Add the columns `M`'s table lacks, so a table created by a build
/// with fewer features (an optional `email`, say) fits this one.
///
/// # Errors
/// Any catalog read or DDL failure ([`MigrateError`]).
pub async fn add_missing_columns<M: Model>(pool: &Pool) -> Result<(), MigrateError> {
    let table = M::SCHEMA.table;
    let have = ensure::live_columns(pool, table).await?;
    let snapshot = SchemaSnapshot::from_models(&[M::SCHEMA]);
    let changes: Vec<_> = snapshot
        .tables
        .iter()
        .flat_map(|t| &t.fields)
        .filter(|f| !have.contains(&f.column))
        .map(|f| SchemaChange::AddColumn {
            table: table.to_owned(),
            column: f.column.clone(),
        })
        .collect();
    if changes.is_empty() {
        return Ok(());
    }
    ensure::apply_changes_idempotent(pool, &snapshot, &changes)
        .await
        .map_err(|e| MigrateError::Validation(format!("{e}")))
}

// ======================================================= factories

/// Purges in this process skip the wait for other servers: a test has none.
/// The tenant helpers here call it; `TenantPoolsConfig::with_purge_settle`
/// brings a wait back for one test.
#[cfg(feature = "tenancy")]
#[doc(hidden)]
pub fn skip_purge_settle() {
    crate::tenancy::decommission::SKIP_SETTLE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `request` with host `<slug>.localhost` when no resolver would route it:
/// provisioning refuses such a tenant.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn routed(mut request: ProvisionRequest) -> ProvisionRequest {
    skip_purge_settle();
    let routable = provision::is_routable(
        request.host_pattern.as_deref(),
        request.path_prefix.as_deref(),
        request.port,
    );
    if !routable {
        request.host_pattern = Some(format!("{}.localhost", request.slug));
    }
    request
}

/// `opts` for `api::create_tenant` with `<slug>.localhost`, as [`routed`].
#[cfg(feature = "tenancy")]
#[must_use]
pub fn routed_opts(slug: &str, mut opts: CreateTenantOpts) -> CreateTenantOpts {
    skip_purge_settle();
    let routable = provision::is_routable(
        opts.host_pattern.as_deref(),
        opts.path_prefix.as_deref(),
        opts.port,
    );
    if !routable {
        opts.host_pattern = Some(format!("{slug}.localhost"));
    }
    opts
}

/// Tenancy verb argv; a `create-tenant <slug>` with no routing flag gains
/// `--host-pattern <slug>.localhost`, as [`routed`] does for a request.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn routed_args<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    skip_purge_settle();
    let mut out: Vec<String> = args.iter().map(|a| a.as_ref().to_owned()).collect();
    // A port alone routes nothing on the built-in server.
    let routing = ["--host-pattern", "--path-prefix"];
    if let [verb, slug, rest @ ..] = out.as_slice() {
        if verb == "create-tenant"
            && !slug.starts_with('-')
            && !rest.iter().any(|a| routing.contains(&a.as_str()))
        {
            let host = format!("{slug}.localhost");
            out.extend(["--host-pattern".to_owned(), host]);
        }
    }
    out
}

/// A valid unsaved [`Org`](crate::core::tenant::Org): [`Org::new`](crate::core::tenant::Org::new)
/// for `acme`, shown as `Acme`. Tweak it with [`org_with`].
#[cfg(feature = "tenancy")]
#[must_use]
pub fn org() -> Org {
    skip_purge_settle();
    let mut org = Org::new("acme");
    org.display_name = "Acme".into();
    org
}

/// [`org`] with `f` applied: `org_with(|o| o.slug = "x".into())`.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn org_with(f: impl FnOnce(&mut Org)) -> Org {
    let mut org = org();
    f(&mut org);
    org
}

/// A tenant [`User`](crate::auth::User) named `alice` with valid defaults;
/// set the fields a test needs on it. `password_hash` is empty — set it
/// when the test authenticates.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn user() -> User {
    User::new("alice", "")
}

/// A superuser [`AdminUser`](crate::admin::AdminUser) named `admin`; set
/// the fields a test needs on it. `password_hash` is empty;
/// use [`crate::admin::AdminUser::new_with_password`] when a real hash
/// is needed.
#[cfg(feature = "admin")]
#[must_use]
pub fn admin_user() -> AdminUser {
    let mut user = AdminUser::new("admin", "");
    user.is_superuser = true;
    user
}

/// `router` behind a CSP with no `'unsafe-inline'`: scripts and styles
/// run only with the per-request nonce.
#[cfg(feature = "admin")]
#[must_use]
pub fn with_strict_csp(router: Router) -> Router {
    use crate::middleware::csp_nonce::{
        CspNonceLayer, CspNonceRouterExt as _, CSP_NONCE_PLACEHOLDER,
    };
    use crate::middleware::security_headers::{
        SecurityHeadersLayer, SecurityHeadersRouterExt as _,
    };
    let csp = format!(
        "default-src 'self'; script-src {CSP_NONCE_PLACEHOLDER}; style-src {CSP_NONCE_PLACEHOLDER}"
    );
    router
        .security_headers(SecurityHeadersLayer::strict().csp(csp))
        .csp_nonce(CspNonceLayer::default())
}

/// Assert a 200 page under [`with_strict_csp`] runs as rendered: every
/// inline `<script>`/`<style>` carries the header's nonce, and no inline
/// `on*` handler or `style` attribute is left. Returns the body.
///
/// # Panics
/// On any of those, naming `what`.
#[cfg(feature = "admin")]
pub async fn assert_strict_csp_page(resp: axum::response::Response, what: &str) -> String {
    assert_eq!(resp.status(), axum::http::StatusCode::OK, "{what}");
    let csp = resp.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let nonce = csp
        .split("'nonce-")
        .nth(1)
        .and_then(|s| s.split('\'').next())
        .unwrap_or_default()
        .to_owned();
    assert!(
        !nonce.is_empty() && !nonce.contains("RUSTANGO"),
        "{what}: no nonce in {csp}"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body).into_owned();
    assert_strict_csp_html(&html, &nonce, what);
    html
}

/// The body half of [`assert_strict_csp_page`].
///
/// # Panics
/// When `html` has an un-nonced inline tag, an `on*` handler or a `style` attribute.
#[cfg(feature = "admin")]
pub fn assert_strict_csp_html(html: &str, nonce: &str, what: &str) {
    assert!(
        html.contains("<script") || html.contains("<style"),
        "{what}: nothing to check"
    );
    for tag in ["<script", "<style"] {
        for (i, _) in html.match_indices(tag) {
            let open = &html[i..i + html[i..].find('>').unwrap_or(0)];
            if open.contains("application/json") {
                continue;
            }
            assert!(
                open.contains(&format!(r#"nonce="{nonce}""#)),
                "{what}: {open}"
            );
        }
    }
    for bad in [
        " onclick=",
        " onsubmit=",
        " onchange=",
        " oninput=",
        " onload=",
        " style=\"",
    ] {
        assert!(!html.contains(bad), "{what}: {bad} survives a strict CSP");
    }
}

/// Forget this process's cached host-table fingerprint.
///
/// `RegisteredHostResolver` polls a fingerprint of `rustango_org_hosts` so
/// one pod notices another pod's write. That state is kept per registry
/// pool; this resets it for every registry, so a test that reuses one pool
/// starts from a clean fingerprint.
///
/// Call this in any test that resolves through `RegisteredHostResolver`,
/// alongside `invalidate_host_cache()`.
#[cfg(feature = "tenancy")]
pub fn reset_host_generation() {
    tenancy::reset_generation();
}

/// Make the next resolve re-read the host fingerprint immediately rather
/// than waiting out the poll interval.
///
/// Lets a cross-process test prove the convergence bound without sleeping
/// through it. Unconditional: safe to call whether or not a fingerprint
/// has been recorded yet.
#[cfg(feature = "tenancy")]
pub fn expire_host_generation() {
    tenancy::expire_generation();
}

/// Forget this process's "registry is unreachable" breaker.
///
/// Tenant resolution fails fast for a short window after a registry
/// error so an outage cannot pin every worker. That state is
/// process-global, so a test that pointed the resolver at a dead or
/// missing registry would otherwise suppress lookups for whichever
/// test ran next.
#[cfg(feature = "tenancy")]
pub fn reset_registry_breaker() {
    tenancy::reset_registry_breaker();
}

/// Forget this process's base-host resolution cache and its
/// `rustango_orgs` fingerprint.
///
/// `SubdomainResolver` caches hostname -> `Org` so the registry is not
/// queried on every request. Both that cache and the fingerprint that
/// invalidates it across pods are process-global, so a test that
/// resolved against one registry would otherwise answer from it while
/// pointed at the next test's brand-new one.
#[cfg(feature = "tenancy")]
pub fn reset_org_cache() {
    tenancy::reset_org_cache();
}

/// The `check --deploy` SSO scan, reachable from integration tests.
#[cfg(all(feature = "sso", any(feature = "tenancy", feature = "admin-sso")))]
pub mod sso_check {
    #[cfg(feature = "admin-sso")]
    pub use crate::auth::sso::check::{admin_providers, admin_risks};
    #[cfg(all(feature = "tenancy", feature = "admin-sso"))]
    pub use crate::auth::sso::check::{shared_providers, shared_risks, SharedProviders};
    #[cfg(feature = "tenancy")]
    pub use crate::auth::sso::check::{
        tenant_providers, tenant_risks, tenant_stale_links, Refusal, Stranded,
    };
    pub use crate::auth::sso::check::{Risk, Risky};
    #[cfg(all(feature = "tenancy", feature = "admin-sso"))]
    pub use crate::tenancy::sso::SharedSsoProvider;
}

/// The `SsoLink` unlink and re-link admin actions, reachable from integration tests.
#[cfg(all(feature = "sso", feature = "tenancy"))]
pub mod sso_admin {
    pub use crate::auth::sso::policy::admin::{relink, unlink};
}

#[cfg(all(test, feature = "tenancy"))]
mod org_tests {
    use crate::core::tenant::Org;

    /// `org` as JSON, without the clock.
    fn fields(org: &Org) -> serde_json::Value {
        let mut v = serde_json::to_value(org).unwrap();
        v.as_object_mut().unwrap().remove("created_at");
        v
    }

    /// `Org::new` keeps the defaults `testkit::org()` spelled out before it.
    #[test]
    fn org_new_keeps_the_old_testkit_defaults() {
        let old = Org {
            id: crate::sql::Auto::Unset,
            slug: "acme".into(),
            display_name: "Acme".into(),
            storage_mode: crate::core::tenant::StorageMode::Database,
            backend_kind: crate::core::tenant::BackendKind::Postgres,
            database_url: None,
            schema_name: None,
            host_pattern: None,
            port: None,
            path_prefix: None,
            active: true,
            created_at: chrono::Utc::now(),
            login_generation: 0,
            brand_name: None,
            brand_tagline: None,
            logo_path: None,
            favicon_path: None,
            primary_color: None,
            theme_mode: None,
        };
        assert_eq!(fields(&super::org()), fields(&old));
        let mut new = Org::new("acme");
        assert_eq!(new.display_name, "acme", "named after its slug");
        new.display_name = "Acme".into();
        assert_eq!(fields(&new), fields(&old));
        assert!(new.id.get().is_none(), "unsaved");
        let tweaked = super::org_with(|o| o.port = Some(8080));
        assert_eq!(tweaked.port, Some(8080));
        assert_eq!(tweaked.slug, "acme");
    }
}

#[cfg(all(test, feature = "sqlite", feature = "tenancy", feature = "admin"))]
mod tests {
    use super::*;
    use crate::admin::AdminUser;
    use crate::auth::User;
    use std::fs;

    #[tokio::test]
    async fn framework_tables_and_factories_roundtrip() {
        let path = std::env::temp_dir().join("rustango_testkit_selftest.db");
        let _ = fs::remove_file(&path);
        let url = format!("sqlite:{}?mode=rwc", path.display());
        let pool = Pool::connect(&url).await.expect("connect");

        // Tables come straight from Model::SCHEMA — no hand-written DDL.
        // Build the specific models this test inserts (not
        // create_framework_tables) because the lib-test build also
        // registers `#[cfg(test)]` fixture models that alias
        // `rustango_users`, which would race the real schema.
        create_tables_for::<crate::core::tenant::Org>(&pool)
            .await
            .expect("orgs");
        create_tables_for::<User>(&pool).await.expect("users");
        create_tables_for::<AdminUser>(&pool)
            .await
            .expect("admin_users");

        // Factories build fully-populated instances; struct-update only
        // overrides what the test cares about.
        let mut org = org_with(|o| {
            o.slug = "acme".into();
        });
        org.insert(&pool).await.expect("insert org");
        let mut admin = AdminUser {
            username: "root".into(),
            ..admin_user()
        };
        admin.insert(&pool).await.expect("insert admin");
        let mut user = User {
            username: "alice".into(),
            ..user()
        };
        user.insert(&pool).await.expect("insert user");

        // All three inserts succeeding proves the tables exist with the
        // full column set (from SCHEMA) and the factories are
        // insert-valid on every framework model.
        let _ = fs::remove_file(&path);
    }
}

#[cfg(test)]
mod owner_tests {
    /// Two managed framework models on one table leave the shared table's
    /// shape to inventory order.
    #[test]
    fn each_framework_table_has_one_managed_framework_model() {
        let mut by_table = std::collections::BTreeMap::<&str, Vec<&str>>::new();
        for e in inventory::iter::<crate::core::ModelEntry> {
            if e.is_framework() && e.schema.managed && e.schema.table.starts_with("rustango_") {
                by_table
                    .entry(e.schema.table)
                    .or_default()
                    .push(e.schema.name);
            }
        }
        let shared: Vec<_> = by_table.iter().filter(|(_, m)| m.len() > 1).collect();
        assert!(shared.is_empty(), "{shared:?}");
    }
}

/// The user [`crate::tenancy::authenticate_user`] matched, ready for
/// `complete`; panics when the user owes a second factor.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn password_verified(
    found: Option<Authenticated>,
) -> Option<crate::tenancy::PasswordVerified<User>> {
    found.map(|a| match a {
        Authenticated::Done(v) => v,
        #[allow(unreachable_patterns)]
        other => panic!("a second factor is owed: {other:?}"),
    })
}

/// Give tenant user `user_id` a confirmed TOTP device, as the account page
/// does: the secret. Its confirming code is spent; sign in with a later step.
///
/// # Panics
/// When the device table is missing or a write fails.
#[cfg(all(feature = "tenancy", feature = "totp"))]
pub async fn enrol_user_totp(
    pool: &Pool,
    tenant: &crate::core::tenant::TenantSlug,
    user_id: i64,
) -> TotpSecret {
    use crate::tenancy::user_totp::{self, Owner};
    let owner = Owner::new(tenant, user_id);
    let secret = TotpSecret::generate();
    user_totp::start(pool, owner, &secret)
        .await
        .expect("start enrolment");
    let pending = user_totp::pending(pool, owner)
        .await
        .expect("read the enrolment")
        .expect("an enrolment in progress");
    let code = crate::auth::totp::generate(&secret, crate::auth::totp::TotpConfig::default());
    assert!(
        user_totp::confirm(pool, owner, &pending, &code)
            .await
            .expect("confirm"),
        "the confirming code was refused"
    );
    secret
}
