//! A registry an older rustango made: read its tenants before the
//! migration that adds the new columns, correct what old versions stored
//! wrong, and refuse to serve on it.

use std::collections::HashMap;

use super::error::TenancyError;
use super::pools::{TenantDb, TenantPools};
use crate::core::tenant::{BackendKind, Org, StorageMode};
use crate::core::{Column as _, Model as _, SqlValue, TextEnum as _};
use crate::sql::{FetcherPool as _, Pool, UpdaterPool as _};

/// What migrating a tenant reads of its row. A column the registry lacks
/// keeps [`Org::new`]'s value, which is the new column's default.
const MIGRATED_BY: &[&str] = &[
    "id",
    "slug",
    "display_name",
    "storage_mode",
    "backend_kind",
    "database_url",
    "schema_name",
    "active",
    "login_generation",
];

/// Refuse a registry whose tenants table lacks a column of this version:
/// every request would fail on it. A missing table is a fresh registry.
pub(crate) async fn refuse_old_registry(registry: &Pool) -> Result<(), TenancyError> {
    match Org::objects().limit(1).fetch(registry).await {
        Err(e) if e.is_missing_column() => Err(TenancyError::RegistryBehind {
            detail: e.to_string(),
        }),
        _ => Ok(()),
    }
}

/// Every tenant, by slug, of a registry that lacks a column of [`Org`],
/// and `<id> (unreadable)` for a row whose mode or backend no variant reads.
pub(crate) async fn orgs_before_migration(
    registry: &Pool,
) -> Result<(Vec<Org>, Vec<String>), TenancyError> {
    let live = crate::migrate::ensure::live_columns(registry, Org::SCHEMA.table).await?;
    let cols: Vec<&'static str> = MIGRATED_BY
        .iter()
        .copied()
        .filter(|c| live.contains(*c))
        .collect();
    let rows = Org::objects()
        .order_by(&[("slug", false)])
        .values_dict(&cols)
        .fetch(registry)
        .await?;
    let (mut orgs, mut unreadable) = (Vec::new(), Vec::new());
    for row in rows {
        match org_of(&row) {
            Some(org) => orgs.push(org),
            None => unreadable.push(format!("{} (unreadable)", int(&row, "id").unwrap_or(0))),
        }
    }
    Ok((orgs, unreadable))
}

fn text(row: &HashMap<String, SqlValue>, col: &str) -> Option<String> {
    match row.get(col)? {
        SqlValue::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn int(row: &HashMap<String, SqlValue>, col: &str) -> Option<i64> {
    match row.get(col)? {
        SqlValue::I64(n) => Some(*n),
        SqlValue::I32(n) => Some(i64::from(*n)),
        SqlValue::I16(n) => Some(i64::from(*n)),
        SqlValue::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

fn org_of(row: &HashMap<String, SqlValue>) -> Option<Org> {
    let mut org = Org::new(text(row, "slug")?);
    org.id = crate::sql::Auto::Set(int(row, "id")?);
    org.storage_mode = StorageMode::from_db(&text(row, "storage_mode")?).ok()?;
    if row.contains_key("backend_kind") {
        org.backend_kind = BackendKind::from_db(&text(row, "backend_kind")?).ok()?;
    }
    org.active = int(row, "active")? != 0;
    org.database_url = text(row, "database_url");
    org.schema_name = text(row, "schema_name");
    if let Some(name) = text(row, "display_name") {
        org.display_name = name;
    }
    if row.contains_key("login_generation") {
        org.login_generation = i32::try_from(int(row, "login_generation")?).ok()?;
    }
    Some(org)
}

/// An old row can say `postgres`, the column's default, for a tenant of a
/// SQLite or MySQL registry. Store the registry's
/// backend for each one whose database URL is of that backend; any other
/// stays as it is and is refused when opened. `only` names one tenant.
/// Returns the slugs changed.
pub(crate) async fn correct_backends<DB: TenantDb>(
    pools: &TenantPools<DB>,
    only: Option<&str>,
) -> Result<Vec<String>, TenancyError> {
    let registry = pools.registry_pool();
    let mut orgs = Org::objects()
        .where_(Org::storage_mode.eq(StorageMode::Database))
        .where_(Org::backend_kind.ne(DB::BACKEND));
    if let Some(slug) = only {
        orgs = orgs.where_(Org::slug.eq(slug.to_owned()));
    }
    let (orgs, _) = Org::fetch_reporting(orgs, &registry).await?;
    let mut changed = Vec::new();
    for org in orgs {
        // An older spelling of the same backend is `repair-tenant`'s.
        if org.backend_kind == DB::BACKEND || pools.url_backend(&org).await != Some(DB::BACKEND) {
            continue;
        }
        Org::objects()
            .where_(Org::slug.eq(org.slug.clone()))
            .update()
            .set_typed(Org::backend_kind.set(DB::BACKEND))
            .execute(&registry)
            .await?;
        tracing::info!(
            target: "rustango::tenancy",
            slug = %org.slug,
            was = %org.backend_kind,
            now = %DB::BACKEND,
            "tenant row now names the backend of its database"
        );
        changed.push(org.slug);
    }
    if !changed.is_empty() {
        super::invalidate_org_cache();
    }
    Ok(changed)
}

#[cfg(all(test, feature = "testkit"))]
mod tests {
    use super::*;
    use crate::testkit::matrix::OwnDatabase;

    /// The scenario opens a database of its own.
    async fn nothing(_: &Pool) {}

    async fn an_old_registry_is_seen_and_still_read(pool: &Pool) {
        let db = OwnDatabase::on(pool).await;
        let pool = &db.pool;
        // Fresh: no table is not an old one.
        refuse_old_registry(pool).await.expect("no table yet");
        crate::testkit::create_tables_for::<Org>(pool)
            .await
            .unwrap();
        let mut org = Org::new("acme");
        org.active = false;
        org.database_url = Some("env:ACME_URL".into());
        org.insert(pool).await.unwrap();
        refuse_old_registry(pool).await.expect("up to date");

        crate::sql::raw_execute_pool(
            "ALTER TABLE rustango_orgs DROP COLUMN login_generation",
            Vec::new(),
            pool,
        )
        .await
        .unwrap();
        let err = refuse_old_registry(pool).await.unwrap_err();
        assert!(
            matches!(err, TenancyError::RegistryBehind { .. }),
            "{err:?}"
        );
        let (orgs, unreadable) = orgs_before_migration(pool).await.unwrap();
        assert!(unreadable.is_empty(), "{unreadable:?}");
        let got = &orgs[0];
        assert_eq!(got.id.get(), org.id.get());
        assert_eq!((got.slug.as_str(), got.active), ("acme", false));
        assert_eq!(got.database_url, org.database_url);
        assert_eq!(got.login_generation, 0);
    }

    crate::tri_dialect_test!(
        setup: nothing,
        scenarios: [an_old_registry_is_seen_and_still_read],
    );
}
