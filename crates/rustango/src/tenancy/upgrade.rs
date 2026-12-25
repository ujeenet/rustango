//! A registry an older rustango made: read its tenants before the
//! migration that adds the new columns, correct what old versions stored
//! wrong, and refuse to serve on it.

use std::collections::HashMap;

use super::db_server::TenantDatabase;
use super::error::TenancyError;
use super::pools::{TenantDb, TenantPools};
use crate::core::tenant::{BackendKind, Org, StorageMode};
use crate::core::{Column as _, Model as _, SqlValue, TextEnum as _};
use crate::sql::{ExecError, FetcherPool as _, Pool, UpdaterPool as _};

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

/// What an older registry stores of a tenant's own database.
const OWN_DATABASE: &[&str] = &[
    "id",
    "org_slug",
    "org_id",
    "server_name",
    "database_name",
    "login_name",
    "created",
    "created_at",
];

/// Refuse a registry that lacks a column a request reads of its tenant:
/// every request would fail on it. A missing table is a fresh registry.
pub(crate) async fn refuse_old_registry(registry: &Pool) -> Result<(), TenancyError> {
    let orgs = Org::objects().limit(1).fetch(registry).await.err();
    let databases = TenantDatabase::objects().limit(1).fetch(registry).await;
    match orgs
        .into_iter()
        .chain(databases.err())
        .find(ExecError::is_missing_column)
    {
        Some(e) => Err(TenancyError::RegistryBehind {
            detail: e.to_string(),
        }),
        None => Ok(()),
    }
}

/// Every tenant, also of a registry that lacks a column of [`Org`].
///
/// # Errors
/// A registry read failure, or a row that cannot be read.
pub(crate) async fn every_org(registry: &Pool) -> Result<Vec<Org>, TenancyError> {
    orgs_of(registry, Org::objects()).await
}

/// [`every_org`] that is active. An inactive row that cannot be read does
/// not matter, once the registry is migrated.
///
/// # Errors
/// As [`every_org`].
pub(crate) async fn active_orgs(registry: &Pool) -> Result<Vec<Org>, TenancyError> {
    let mut orgs = orgs_of(registry, Org::objects().where_(Org::active.eq(true))).await?;
    orgs.retain(|org| org.active);
    Ok(orgs)
}

/// The rows of `query`, or every row when the registry lacks a column.
async fn orgs_of(
    registry: &Pool,
    query: crate::query::QuerySet<Org>,
) -> Result<Vec<Org>, TenancyError> {
    match query.fetch(registry).await {
        Err(e) if e.is_missing_column() => {
            let (orgs, unreadable) = orgs_before_migration(registry).await?;
            if unreadable.is_empty() {
                return Ok(orgs);
            }
            let rows = unreadable.join(", ");
            Err(TenancyError::Validation(format!("tenant rows: {rows}")))
        }
        read => Ok(read?),
    }
}

/// [`TenantDatabase::of_org`] on a registry from before 0.99.0, which has no
/// `made_by_app`: each of its rows is the tenant's own database.
pub(crate) async fn own_database_before_migration(
    registry: &Pool,
    org: &Org,
) -> Result<Option<TenantDatabase>, ExecError> {
    let first = |own: crate::query::QuerySet<TenantDatabase>| async move {
        let rows = own.limit(1).values_dict(OWN_DATABASE).fetch(registry);
        Ok::<_, ExecError>(rows.await?.first().and_then(database_of))
    };
    if let Some(id) = org.id.get().copied() {
        let linked = TenantDatabase::objects().where_(TenantDatabase::org_id.eq(Some(id)));
        if let Some(record) = first(linked).await? {
            return Ok(Some(record));
        }
    }
    let unlinked = TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(org.slug.clone()))
        .where_(TenantDatabase::org_id.is_null());
    first(unlinked).await
}

fn database_of(row: &HashMap<String, SqlValue>) -> Option<TenantDatabase> {
    let (slug, server) = (text(row, "org_slug")?, text(row, "server_name")?);
    let mut record = TenantDatabase::new(slug, server, text(row, "database_name")?);
    record.id = crate::sql::Auto::Set(int(row, "id")?);
    record.org_id = int(row, "org_id");
    record.login_name = text(row, "login_name");
    record.created = int(row, "created")? != 0;
    if let Some(SqlValue::DateTime(at)) = row.get("created_at") {
        record.created_at = crate::sql::Auto::Set(*at);
    }
    Some(record)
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
        assert_eq!(every_org(pool).await.unwrap().len(), 1);
        let (orgs, unreadable) = orgs_before_migration(pool).await.unwrap();
        assert!(unreadable.is_empty(), "{unreadable:?}");
        let got = &orgs[0];
        assert_eq!(got.id.get(), org.id.get());
        assert_eq!((got.slug.as_str(), got.active), ("acme", false));
        assert_eq!(got.database_url, org.database_url);
        assert_eq!(got.login_generation, 0);
    }

    async fn a_database_record_from_before_0_99_is_read(pool: &Pool) {
        let db = OwnDatabase::on(pool).await;
        let pool = &db.pool;
        for made in [
            crate::testkit::create_tables_for::<Org>(pool).await,
            crate::testkit::create_tables_for::<TenantDatabase>(pool).await,
        ] {
            made.unwrap();
        }
        let mut org = Org::new("acme");
        org.insert(pool).await.unwrap();
        // Renamed since: the id links it.
        let mut mine = TenantDatabase::new("acme-old", "main", "acme_db");
        mine.org_id = org.id.get().copied();
        mine.login_name = Some("rgo_t_acme".into());
        mine.created = true;
        mine.insert(pool).await.unwrap();
        // Of an earlier tenant with this slug.
        let mut other = TenantDatabase::new("acme", "main", "old_db");
        other.org_id = Some(4_242);
        other.insert(pool).await.unwrap();
        refuse_old_registry(pool).await.expect("up to date");

        crate::sql::raw_execute_pool(
            "ALTER TABLE rustango_tenant_databases DROP COLUMN made_by_app",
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
        let got = TenantDatabase::of_org(pool, &org).await.unwrap().unwrap();
        assert_eq!(got.id.get(), mine.id.get());
        assert_eq!(got.login_name, mine.login_name);
        assert_eq!((got.org_id, got.created), (mine.org_id, true));
        assert!(!got.made_by_app && got.created_at.get().is_some());
        let none = TenantDatabase::of_org(pool, &Org::new("umbrella")).await;
        assert!(none.unwrap().is_none());
    }

    crate::tri_dialect_test!(
        setup: nothing,
        scenarios: [
            an_old_registry_is_seen_and_still_read,
            a_database_record_from_before_0_99_is_read,
        ],
    );
}
