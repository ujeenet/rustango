//! `reseal-tenant-secrets` — re-seal stored tenant URLs, server passwords,
//! operator TOTP and SSO secrets with the current
//! `RUSTANGO_SECRET_KEY`, after a rotation (old key in
//! `RUSTANGO_SECRET_KEY_PREVIOUS`) or to seal URLs stored before a key was set.
//! Dry run by default; `--apply` writes.

use std::io::Write;

use crate::core::tenant::{Org, StorageMode};
use crate::core::SqlValue;
use crate::sql::connect_diagnosis::{redact, SEALED_SCHEME};
use crate::tenancy::db_server::{self, Resealed};
use crate::tenancy::error::TenancyError;
use crate::tenancy::org_edit::apply_values_if;
use crate::tenancy::pools::TenantPools;
use crate::tenancy::SecretsResolver as _;
use crate::tenancy::TenantDb;

/// The tenants whose rows read, by slug, and the rows that do not.
async fn tenants_by_slug(
    registry: &crate::sql::Pool,
) -> Result<(Vec<Org>, Vec<crate::core::tenant::BadOrgRow>), TenancyError> {
    let by_slug = Org::objects().order_by(&[("slug", false)]);
    Ok(Org::fetch_reporting(by_slug, registry).await?)
}

pub(super) async fn reseal_tenant_secrets<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let apply = super::args::parse(
        args,
        &super::args::Spec {
            verb: "reseal-tenant-secrets",
            usage: "reseal-tenant-secrets [--apply]",
            switches: &["--apply"],
            valued: &[],
            max_positionals: 0,
        },
    )?
    .has("--apply");
    if crate::crypto::aead::key_status() == crate::crypto::aead::KeyStatus::Missing {
        return Err(TenancyError::Validation(format!(
            "{} is not set or blank, so nothing can be sealed",
            crate::crypto::aead::KEY_VAR
        )));
    }
    // Never write a value back unsealed: that would downgrade an `enc:` row.
    let secrets = pools.secrets().clone().require_sealed();
    let registry = pools.registry_pool();
    let (orgs, bad) = tenants_by_slug(&registry).await?;

    let (mut todo, mut done, mut skipped, mut failed) = (0usize, 0usize, 0usize, 0usize);
    let mut left_alone = 0usize;
    for row in &bad {
        failed += 1;
        writeln!(w, "  {row}")?;
    }
    for org in orgs {
        let Some(stored) = org.database_url.as_deref() else {
            continue;
        };
        // Nothing reads it, and the edit path refuses to write it.
        if org.storage_mode == StorageMode::Schema {
            left_alone += 1;
            writeln!(w, "  {}: schema mode reads no URL, left alone", org.slug)?;
            continue;
        }
        let sealed = stored.starts_with(SEALED_SCHEME);
        let resolved = match secrets.resolve(stored).await {
            Ok(url) => url,
            Err(e) if sealed => {
                failed += 1;
                writeln!(w, "  {}: cannot open: {e}", org.slug)?;
                continue;
            }
            // Not ours to touch: an `env://` or vault reference that does not resolve here.
            Err(_) => continue,
        };
        let has_password = redact(&resolved) != resolved;
        let literal_with_password = resolved == stored && has_password;
        // A sealed value with no password would be written back in plain text.
        if (sealed && !has_password) || (!sealed && !literal_with_password) {
            continue;
        }
        todo += 1;
        let action = if sealed { "re-seal" } else { "seal" };
        if !apply {
            writeln!(w, "  {}: would {action}", org.slug)?;
            continue;
        }
        let values = vec![("database_url", SqlValue::String(resolved))];
        // Only over the value read above: a concurrent edit wins.
        match apply_values_if(&registry, &secrets, &org.slug, values, Some(stored)).await {
            Ok(Some(_)) => {
                done += 1;
                writeln!(w, "  {}: {action}ed", org.slug)?;
            }
            Ok(None) => {
                skipped += 1;
                writeln!(w, "  {}: skipped, changed meanwhile", org.slug)?;
            }
            Err(e) => {
                failed += 1;
                writeln!(w, "  {}: failed: {e}", org.slug)?;
            }
        }
    }
    // Saved server admin passwords: always sealed, so each one is re-sealed.
    for server in db_server::list(&registry).await? {
        if !server.has_password() {
            continue;
        }
        todo += 1;
        let name = &server.name;
        match db_server::reseal_password(&registry, &server, apply).await {
            Resealed::Would => writeln!(w, "  server {name}: would re-seal")?,
            Resealed::Done => {
                done += 1;
                writeln!(w, "  server {name}: re-sealed")?;
            }
            Resealed::Skipped => {
                skipped += 1;
                writeln!(w, "  server {name}: skipped, changed meanwhile")?;
            }
            Resealed::Failed(e) => {
                failed += 1;
                writeln!(w, "  server {name}: failed: {e}")?;
            }
        }
    }
    // TOTP secrets, bound to their owner: without them a rotation locks
    // every enrolled operator and tenant user out.
    #[cfg(feature = "totp")]
    {
        use crate::tenancy::operator_totp::{self, OperatorTotp};
        use crate::tenancy::user_totp::{self, Owner, UserTotp};
        let mut tally = Tally::default();
        let operators = |id, stored: &str| operator_totp::reseal(id, stored);
        reseal_totp::<_, OperatorTotp>(
            "operator totp",
            &registry,
            &operators,
            apply,
            w,
            &mut tally,
        )
        .await?;
        let (orgs, _) = tenants_by_slug(&registry).await?;
        for org in orgs {
            let (Some(tenant), Ok((pool, own))) = (
                crate::core::tenant::TenantSlug::of(&org),
                pools.operator_pool_dyn(&org).await,
            ) else {
                tally.failed += 1;
                writeln!(w, "  user totp {}: cannot reach the tenant", org.slug)?;
                continue;
            };
            let users = |id, stored: &str| user_totp::reseal(Owner::new(&tenant, id), stored);
            let label = format!("user totp {}", org.slug);
            let run = reseal_totp::<_, UserTotp>(&label, &pool, &users, apply, w, &mut tally).await;
            if own {
                pool.close().await;
            } else {
                pools.invalidate(&org.slug).await;
            }
            run?;
        }
        todo += tally.todo;
        done += tally.done;
        skipped += tally.skipped;
        failed += tally.failed;
    }
    // SSO client secrets: the shared set, then each tenant's own, one
    // tenant pool open at a time.
    #[cfg(feature = "sso")]
    {
        let mut tally = Tally::default();
        #[cfg(feature = "admin-sso")]
        {
            use crate::tenancy::sso::SharedSsoProvider as P;
            let rows = SsoSecret::list(
                P::objects().values_list(SsoSecret::COLUMNS),
                <P as crate::core::Model>::SCHEMA,
                &registry,
            )
            .await;
            reseal_sso("shared", rows, &registry, apply, w, &mut tally).await?;
        }
        let (orgs, _) = tenants_by_slug(&registry).await?;
        for org in orgs {
            use crate::auth::sso::SsoProvider as P;
            let Ok((pool, own)) = pools.operator_pool_dyn(&org).await else {
                tally.failed += 1;
                writeln!(w, "  sso {}: cannot reach the tenant", org.slug)?;
                continue;
            };
            let rows = SsoSecret::list(
                P::objects().values_list(SsoSecret::COLUMNS),
                <P as crate::core::Model>::SCHEMA,
                &pool,
            )
            .await;
            let run = reseal_sso(&org.slug, rows, &pool, apply, w, &mut tally).await;
            if own {
                pool.close().await;
            } else {
                pools.invalidate(&org.slug).await;
            }
            run?;
        }
        todo += tally.todo;
        done += tally.done;
        skipped += tally.skipped;
        failed += tally.failed;
    }
    // Every other model's sealed `Cast` columns: registry models on the
    // registry, tenant models in each tenant, one tenant pool open at a time.
    #[cfg(feature = "casts")]
    {
        use crate::core::ModelScope;
        let mut tally = Tally::default();
        let (registry_columns, refused) = sealed_cast_columns(ModelScope::Registry);
        let (tenant_columns, refused_tenant) = sealed_cast_columns(ModelScope::Tenant);
        for line in refused.iter().chain(&refused_tenant) {
            tally.failed += 1;
            writeln!(w, "  {line}")?;
        }
        reseal_columns(
            "registry",
            &registry,
            &registry_columns,
            apply,
            w,
            &mut tally,
        )
        .await?;
        // No such column: no tenant needs opening.
        if !tenant_columns.is_empty() {
            let (orgs, _) = tenants_by_slug(&registry).await?;
            for org in orgs {
                let (pool, own) = match pools.operator_pool_dyn(&org).await {
                    Ok(p) => p,
                    Err(_) => {
                        tally.failed += 1;
                        writeln!(w, "  cast {}: cannot reach the tenant", org.slug)?;
                        continue;
                    }
                };
                let run =
                    reseal_columns(&org.slug, &pool, &tenant_columns, apply, w, &mut tally).await;
                if own {
                    pool.close().await;
                } else {
                    pools.invalidate(&org.slug).await;
                }
                run?;
            }
        }
        todo += tally.todo;
        done += tally.done;
        skipped += tally.skipped;
        failed += tally.failed;
        left_alone += tally.left_alone;
    }
    // Sealed job payloads, bound to the tenant their workers run as.
    #[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
    // The unreadable rows were counted above.
    for (label, rows) in job_payloads(pools, apply).await?.0 {
        match rows {
            Ok(rows) => {
                todo += rows.previous;
                done += rows.resealed;
                skipped += rows.skipped;
                if rows.previous + rows.unreadable > 0 {
                    writeln!(w, "  jobs {label}: {}", rows.summary(apply))?;
                }
            }
            Err(e) => {
                failed += 1;
                writeln!(w, "  jobs {label}: {e}")?;
            }
        }
    }
    let left_alone = if left_alone > 0 {
        format!(", {left_alone} left alone")
    } else {
        String::new()
    };
    if apply {
        writeln!(
            w,
            "reseal-tenant-secrets: {done} done, {skipped} skipped, {failed} failed{left_alone}"
        )?;
    } else {
        writeln!(
            w,
            "reseal-tenant-secrets: {todo} to change{left_alone} (dry run; pass --apply)"
        )?;
    }
    if failed > 0 {
        return Err(TenancyError::Validation(format!(
            "{failed} secret(s) could not be resealed"
        )));
    }
    Ok(())
}

/// One sealed `Cast` column: its model, single-column key and column.
#[cfg(feature = "casts")]
type SealedColumn = (
    &'static crate::core::ModelSchema,
    &'static crate::core::FieldSchema,
    &'static str,
);

/// Every `Cast` column sealed under the framework key, of `scope`'s models,
/// and one line per model refused because it has no single-column primary
/// key (the compare-and-set needs one). The SSO provider tables have their
/// own pass above.
#[cfg(feature = "casts")]
fn sealed_cast_columns(scope: crate::core::ModelScope) -> (Vec<SealedColumn>, Vec<String>) {
    use crate::core::{FieldCast, ModelEntry};
    let own_pass: &[&str] = &[
        #[cfg(feature = "sso")]
        <crate::auth::sso::SsoProvider as crate::core::Model>::SCHEMA.table,
        #[cfg(feature = "admin-sso")]
        <crate::tenancy::sso::SharedSsoProvider as crate::core::Model>::SCHEMA.table,
    ];
    let mut out: Vec<SealedColumn> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for entry in inventory::iter::<ModelEntry> {
        let model = entry.schema;
        if model.scope != scope
            || model.is_view
            || model.proxy
            || own_pass.contains(&model.table)
            || seen.contains(&model.table)
        {
            continue;
        }
        let sealed: Vec<&str> = model
            .fields
            .iter()
            .filter(|f| f.cast == Some(FieldCast::Sealed))
            .map(|f| f.column)
            .collect();
        if sealed.is_empty() {
            continue;
        }
        seen.push(model.table);
        match single_key(model) {
            Ok(pk) => out.extend(sealed.into_iter().map(|c| (model, pk, c))),
            Err(why) => refused.push(format!("cast {}: {why}", model.table)),
        }
    }
    out.sort_by_key(|(m, _, c)| (m.table, *c));
    refused.sort();
    (out, refused)
}

/// The one primary-key column the compare-and-set writes through.
#[cfg(feature = "casts")]
fn single_key(
    model: &'static crate::core::ModelSchema,
) -> Result<&'static crate::core::FieldSchema, &'static str> {
    let mut keys = model.fields.iter().filter(|f| f.primary_key);
    match (keys.next(), keys.next()) {
        (Some(pk), None) => Ok(pk),
        (None, _) => Err("no primary key"),
        (Some(_), Some(_)) => Err("composite primary key"),
    }
}

/// Counts of the TOTP, SSO and sealed-cast passes.
#[cfg(any(feature = "casts", feature = "totp"))]
#[derive(Default)]
struct Tally {
    todo: usize,
    done: usize,
    skipped: usize,
    failed: usize,
    /// Cells neither key opens, or that are not text: reported, never failed,
    /// since no re-run can fix them.
    #[cfg(feature = "casts")]
    left_alone: usize,
}

/// Rows read per page of a sealed column, in primary-key order.
#[cfg(feature = "casts")]
const CAST_PAGE: i64 = 500;

/// Re-seal `columns` on `pool`, one page of rows at a time.
#[cfg(feature = "casts")]
async fn reseal_columns<W: Write + Send>(
    owner: &str,
    pool: &crate::sql::Pool,
    columns: &[SealedColumn],
    apply: bool,
    w: &mut W,
    tally: &mut Tally,
) -> std::io::Result<()> {
    for &(model, pk, column) in columns {
        let table = model.table;
        let mut after: Option<SqlValue> = None;
        loop {
            let page = match SealedCell::page(model, pk, column, after.take(), pool).await {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(e) => {
                    tally.failed += 1;
                    writeln!(w, "  cast {owner}/{table}.{column}: cannot open: {e}")?;
                    break;
                }
            };
            let Some(last) = page.last.clone() else {
                break;
            };
            for cell in page.cells {
                let what = format!(
                    "cast {owner}/{table}.{column} {}",
                    cell.key().to_display_string()
                );
                let cell = match cell {
                    PageCell::Text(cell) => cell,
                    PageCell::NotText(_) => {
                        tally.left_alone += 1;
                        writeln!(w, "  {what}: not text, left alone")?;
                        continue;
                    }
                };
                // Already under the current key: a re-run is a no-op.
                if cell.opens_under_current_key() {
                    continue;
                }
                if !cell.opens() {
                    tally.left_alone += 1;
                    writeln!(w, "  {what}: undecryptable, left alone")?;
                    continue;
                }
                tally.todo += 1;
                if !apply {
                    writeln!(w, "  {what}: would re-seal")?;
                    continue;
                }
                match cell.reseal(pool).await {
                    Ok(true) => {
                        tally.done += 1;
                        writeln!(w, "  {what}: re-sealed")?;
                    }
                    Ok(false) => {
                        tally.skipped += 1;
                        writeln!(w, "  {what}: skipped, changed meanwhile")?;
                    }
                    Err(e) => {
                        tally.failed += 1;
                        writeln!(w, "  {what}: failed: {e}")?;
                    }
                }
            }
            if page.full {
                after = Some(last);
            } else {
                break;
            }
        }
    }
    Ok(())
}

/// Re-seal `owner`'s SSO client secrets `rows` on `pool`.
#[cfg(feature = "sso")]
async fn reseal_sso<W: Write + Send>(
    owner: &str,
    rows: Result<Vec<SsoSecret>, String>,
    pool: &crate::sql::Pool,
    apply: bool,
    w: &mut W,
    tally: &mut Tally,
) -> std::io::Result<()> {
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tally.failed += 1;
            return writeln!(w, "  sso {owner}: cannot open: {e}");
        }
    };
    for row in rows {
        tally.todo += 1;
        let what = format!("sso {owner}/{}", row.slug);
        if !apply {
            writeln!(w, "  {what}: would re-seal")?;
            continue;
        }
        match row.reseal(pool).await {
            Ok(true) => {
                tally.done += 1;
                writeln!(w, "  {what}: re-sealed")?;
            }
            Ok(false) => {
                tally.skipped += 1;
                writeln!(w, "  {what}: skipped, changed meanwhile")?;
            }
            Err(e) => {
                tally.failed += 1;
                writeln!(w, "  {what}: failed: {e}")?;
            }
        }
    }
    Ok(())
}

/// One page of a sealed column.
#[cfg(feature = "casts")]
struct CastPage {
    cells: Vec<PageCell>,
    /// The page's last key, where the next page starts.
    last: Option<SqlValue>,
    /// `true` when the page was full, so another may follow.
    full: bool,
}

/// A non-null cell of a sealed column.
#[cfg(feature = "casts")]
enum PageCell {
    Text(SealedCell),
    /// Its key; the value is not text, so it cannot be a sealed value.
    NotText(SqlValue),
}

#[cfg(feature = "casts")]
impl PageCell {
    fn key(&self) -> &SqlValue {
        match self {
            Self::Text(c) => &c.pk.1,
            Self::NotText(k) => k,
        }
    }
}

/// What a read of sealed cells found; `None` when the table is not there,
/// as in a tenant made before it existed. Any other error is a failure: a
/// skipped secret is lost with the old key.
#[cfg(any(feature = "sso", feature = "totp", feature = "casts"))]
fn unless_missing_table<T>(read: Result<T, crate::sql::ExecError>) -> Result<Option<T>, String> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.is_missing_table() => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Re-seal every TOTP device secret of `M` on `pool`; `reseal` opens one
/// for its owner id and seals it again.
#[cfg(feature = "totp")]
async fn reseal_totp<W: Write + Send, M: crate::admin::totp_store::DeviceTable>(
    label: &str,
    pool: &crate::sql::Pool,
    reseal: &(dyn Fn(i64, &str) -> Result<String, String> + Sync),
    apply: bool,
    w: &mut W,
    tally: &mut Tally,
) -> std::io::Result<()> {
    let rows = crate::query::QuerySet::<M>::new()
        .values_list(&[M::OWNER, M::SECRET, M::PENDING])
        .fetch(pool)
        .await;
    let rows = match unless_missing_table(rows) {
        Ok(rows) => rows.unwrap_or_default(),
        Err(e) => {
            tally.failed += 1;
            return writeln!(w, "  {label}: cannot open: {e}");
        }
    };
    for row in rows {
        let Some((id, cells)) = totp_cells::<M>(&row) else {
            tally.todo += 1;
            tally.failed += 1;
            writeln!(w, "  {label}: failed: a row of an unexpected shape")?;
            continue;
        };
        for (column, stored) in cells {
            tally.todo += 1;
            let what = format!("{label} {id}/{column}");
            if !apply {
                writeln!(w, "  {what}: would re-seal")?;
                continue;
            }
            let outcome = match reseal(id, stored) {
                Ok(sealed) => {
                    let cell = SealedCell {
                        model: M::SCHEMA,
                        pk: (M::OWNER, SqlValue::I64(id)),
                        column,
                        stored: stored.to_owned(),
                    };
                    cell.write(pool, sealed).await
                }
                Err(e) => Err(format!("cannot open: {e}")),
            };
            match outcome {
                Ok(true) => {
                    tally.done += 1;
                    writeln!(w, "  {what}: re-sealed")?;
                }
                Ok(false) => {
                    tally.skipped += 1;
                    writeln!(w, "  {what}: skipped, changed meanwhile")?;
                }
                Err(e) => {
                    tally.failed += 1;
                    writeln!(w, "  {what}: failed: {e}")?;
                }
            }
        }
    }
    Ok(())
}

/// The owner id and sealed cells of one TOTP device row; `None` for a
/// row of another shape, which must count as failed, not pass unseen.
#[cfg(feature = "totp")]
fn totp_cells<M: crate::admin::totp_store::DeviceTable>(
    row: &[SqlValue],
) -> Option<(i64, Vec<(&'static str, &str)>)> {
    let [SqlValue::I64(id), SqlValue::String(secret), pending] = row else {
        return None;
    };
    let mut cells = vec![(M::SECRET, secret.as_str())];
    match pending {
        SqlValue::String(p) => cells.push((M::PENDING, p.as_str())),
        SqlValue::Null => {}
        _ => return None,
    }
    Some((*id, cells))
}

/// One sealed value as stored, keyed by its primary key.
#[cfg(any(feature = "sso", feature = "totp", feature = "casts"))]
struct SealedCell {
    model: &'static crate::core::ModelSchema,
    pk: (&'static str, SqlValue),
    column: &'static str,
    stored: String,
}

#[cfg(feature = "casts")]
impl SealedCell {
    /// The non-null `column` cells of `model` with a key above `after`, raw,
    /// at most [`CAST_PAGE`] rows in key order. `None`: no such table.
    async fn page(
        model: &'static crate::core::ModelSchema,
        pk: &'static crate::core::FieldSchema,
        column: &'static str,
        after: Option<SqlValue>,
        pool: &crate::sql::Pool,
    ) -> Result<Option<CastPage>, String> {
        let query = Self::page_query(model, pk, column, after);
        let rows = crate::sql::fetch_values_list_on(pool, &query).await;
        let Some(rows) = unless_missing_table(rows)? else {
            return Ok(None);
        };
        let full = i64::try_from(rows.len()).unwrap_or(i64::MAX) >= CAST_PAGE;
        let mut page = CastPage {
            cells: Vec::new(),
            last: None,
            full,
        };
        for row in rows {
            let Ok([key, value]) = <[SqlValue; 2]>::try_from(row) else {
                return Err("a row of an unexpected shape".into());
            };
            page.last = Some(key.clone());
            match value {
                SqlValue::Null => {}
                SqlValue::String(stored) => page.cells.push(PageCell::Text(Self {
                    model,
                    pk: (pk.column, key),
                    column,
                    stored,
                })),
                _ => page.cells.push(PageCell::NotText(key)),
            }
        }
        Ok(Some(page))
    }

    /// The page's query: non-null cells only, so a sparse column costs no
    /// pages of NULLs.
    fn page_query(
        model: &'static crate::core::ModelSchema,
        pk: &'static crate::core::FieldSchema,
        column: &'static str,
        after: Option<SqlValue>,
    ) -> crate::core::SelectQuery {
        use crate::core::{Filter, Op, OrderItem, WhereExpr};
        let mut filters = vec![Filter::new(column, Op::IsNull, false)];
        if let Some(after) = after {
            filters.push(Filter::new(pk.column, Op::Gt, after));
        }
        let mut query = crate::core::SelectQuery::new(model).projection(vec![pk.column, column]);
        query.where_clause = WhereExpr::and_predicates(filters);
        query.order_by = vec![OrderItem::column(pk.column, false)];
        query.limit = Some(CAST_PAGE);
        query
    }

    /// Either key opens it.
    fn opens(&self) -> bool {
        crate::crypto::aead::decrypt(&self.stored, b"").is_ok()
    }

    fn opens_under_current_key(&self) -> bool {
        crate::crypto::aead::decrypt_with(
            crate::crypto::aead::env_key().as_deref(),
            &self.stored,
            b"",
        )
        .is_ok()
    }

    /// Open with either key, seal under the current one, and write it only
    /// while the stored value is the one read. `Ok(false)`: it changed meanwhile.
    async fn reseal(&self, pool: &crate::sql::Pool) -> Result<bool, String> {
        let plain = crate::crypto::aead::decrypt(&self.stored, b"")
            .map_err(|e| format!("cannot open: {e:?}"))?;
        let sealed =
            crate::crypto::aead::encrypt(&plain, b"").map_err(|e| format!("cannot seal: {e:?}"))?;
        self.write(pool, sealed).await
    }
}

#[cfg(any(feature = "sso", feature = "totp", feature = "casts"))]
impl SealedCell {
    /// Write `sealed` only while the cell still holds what was read.
    /// `Ok(false)`: it changed meanwhile.
    async fn write(&self, pool: &crate::sql::Pool, sealed: String) -> Result<bool, String> {
        use crate::core::{Assignment, Filter, Op, UpdateQuery, WhereExpr};
        let query = UpdateQuery {
            model: self.model,
            set: vec![Assignment {
                column: self.column,
                value: SqlValue::String(sealed).into(),
            }],
            where_clause: WhereExpr::and_predicates(vec![
                Filter {
                    column: self.pk.0,
                    op: Op::Eq,
                    value: self.pk.1.clone(),
                },
                Filter {
                    column: self.column,
                    op: Op::Eq,
                    value: SqlValue::String(self.stored.clone()),
                },
            ]),
            table_lock_wait: None,
        };
        crate::sql::update_pool(&query, pool)
            .await
            .map(|n| n > 0)
            .map_err(|e| e.to_string())
    }
}

/// One SSO provider's client secret as stored, sealed.
#[cfg(feature = "sso")]
struct SsoSecret {
    id: i64,
    slug: String,
    stored: String,
    model: &'static crate::core::ModelSchema,
}

#[cfg(feature = "sso")]
impl SsoSecret {
    const COLUMNS: &'static [&'static str] = &["id", "slug", "client_secret"];

    /// The rows of `rows`, raw: the compare-and-set needs the stored text.
    async fn list<T: crate::core::Model>(
        rows: crate::query::ValuesListQuerySet<T>,
        model: &'static crate::core::ModelSchema,
        pool: &crate::sql::Pool,
    ) -> Result<Vec<Self>, String> {
        let rows = unless_missing_table(rows.fetch(pool).await)?.unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.as_slice() {
                [SqlValue::I64(id), SqlValue::String(slug), SqlValue::String(stored)] => {
                    Some(Self {
                        id: *id,
                        slug: slug.clone(),
                        stored: stored.clone(),
                        model,
                    })
                }
                _ => None,
            })
            .collect())
    }

    /// Write it sealed under the current key, only while the stored value
    /// is the one read. `Ok(false)`: it changed meanwhile.
    async fn reseal(&self, pool: &crate::sql::Pool) -> Result<bool, String> {
        let plain = crate::crypto::aead::decrypt(&self.stored, b"")
            .map_err(|e| format!("cannot open: {e:?}"))?;
        let sealed =
            crate::crypto::aead::encrypt(&plain, b"").map_err(|e| format!("cannot seal: {e:?}"))?;
        let cell = SealedCell {
            model: self.model,
            pk: ("id", SqlValue::I64(self.id)),
            column: "client_secret",
            stored: self.stored.clone(),
        };
        cell.write(pool, sealed).await
    }
}

#[cfg(all(test, feature = "casts"))]
mod cast_tests {
    use crate::core::{FieldSchema, FieldType, ModelSchema};

    const fn key(name: &'static str) -> FieldSchema {
        let mut f = FieldSchema::new(name, name, FieldType::I64);
        f.primary_key = true;
        f
    }

    /// A model without one key column is refused, not written by half a key.
    #[test]
    fn only_a_single_column_key_is_used() {
        static ONE: [FieldSchema; 1] = [key("id")];
        static NONE: [FieldSchema; 1] = [FieldSchema::new("v", "v", FieldType::String)];
        static TWO: [FieldSchema; 2] = [key("a"), key("b")];
        let model = |fields: &'static [FieldSchema]| -> &'static ModelSchema {
            let mut m = ModelSchema::new("m", "m");
            m.fields = fields;
            Box::leak(Box::new(m))
        };
        assert_eq!(super::single_key(model(&ONE)).map(|f| f.column), Ok("id"));
        assert_eq!(
            super::single_key(model(&NONE)).map(|f| f.column),
            Err("no primary key")
        );
        assert_eq!(
            super::single_key(model(&TWO)).map(|f| f.column),
            Err("composite primary key")
        );
    }

    /// A page reads only non-null cells, on the first page and after.
    #[test]
    fn a_page_skips_null_cells() {
        use crate::core::{Filter, Op, SqlValue, WhereExpr};
        static FIELDS: [FieldSchema; 2] =
            [key("id"), FieldSchema::new("v", "v", FieldType::String)];
        let mut m = ModelSchema::new("m", "m");
        m.fields = &FIELDS;
        let m: &'static ModelSchema = Box::leak(Box::new(m));
        let not_null = |w: &WhereExpr| {
            let want = Filter::new("v", Op::IsNull, false);
            match w {
                WhereExpr::Predicate(f) => *f == want,
                WhereExpr::And(all) => all
                    .iter()
                    .any(|e| matches!(e, WhereExpr::Predicate(f) if *f == want)),
                _ => false,
            }
        };
        for after in [None, Some(SqlValue::I64(7))] {
            let q = super::SealedCell::page_query(m, &FIELDS[0], "v", after);
            assert!(not_null(&q.where_clause), "{:?}", q.where_clause);
        }
    }
}

#[cfg(all(test, any(feature = "sso", feature = "totp", feature = "casts")))]
mod missing_table_tests {
    use crate::sql::ExecError;

    #[derive(Debug)]
    struct Refused(&'static str, &'static str);
    impl std::fmt::Display for Refused {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.1)
        }
    }
    impl std::error::Error for Refused {}
    impl sqlx::error::DatabaseError for Refused {
        fn message(&self) -> &str {
            self.1
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    /// Only a missing table means "nothing to reseal"; a missing column or
    /// a lost prepared statement must be reported.
    #[test]
    fn only_a_missing_table_is_skipped() {
        let read = |code, text| {
            let e = sqlx::Error::Database(Box::new(Refused(code, text)));
            super::unless_missing_table::<()>(Err(ExecError::from(e)))
        };
        for (code, text) in [
            ("42P01", "relation \"sso\" does not exist"),
            ("42S02", "Table 'a.sso' doesn't exist"),
            ("1", "no such table: sso"),
        ] {
            assert_eq!(read(code, text), Ok(None), "{text}");
        }
        for (code, text) in [
            ("42703", "column \"pending\" does not exist"),
            ("26000", "prepared statement \"s_3\" does not exist"),
            ("3D000", "database \"acme\" does not exist"),
        ] {
            assert!(read(code, text).is_err(), "{text}");
        }
    }
}

#[cfg(all(test, feature = "totp"))]
mod tests {
    use super::*;

    #[test]
    fn an_odd_totp_row_is_refused() {
        let s = |v: &str| SqlValue::String(v.into());
        let ok = [SqlValue::I64(1), s("a"), SqlValue::Null];
        assert_eq!(
            totp_cells::<crate::tenancy::operator_totp::OperatorTotp>(&ok),
            Some((1, vec![("secret", "a")]))
        );
        let both = [SqlValue::I64(1), s("a"), s("b")];
        assert_eq!(
            totp_cells::<crate::tenancy::operator_totp::OperatorTotp>(&both).map(|(_, c)| c.len()),
            Some(2)
        );
        for odd in [
            vec![SqlValue::I64(1), s("a")],
            vec![s("1"), s("a"), SqlValue::Null],
            vec![SqlValue::I64(1), SqlValue::Null, SqlValue::Null],
            vec![SqlValue::I64(1), s("a"), SqlValue::I64(2)],
        ] {
            assert_eq!(
                totp_cells::<crate::tenancy::operator_totp::OperatorTotp>(&odd),
                None,
                "{odd:?}"
            );
        }
    }
}

/// `reseal-jobs` under tenancy: the job payloads of the registry and every
/// tenant, nothing else.
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
pub(super) async fn reseal_jobs<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let apply = crate::manage::migrate::jobs::reseal_apply_flag(args)?;
    crate::manage::migrate::jobs::need_seal_key().map_err(TenancyError::Validation)?;
    let mut total = crate::jobs::pg::SealedRows::default();
    let (found, bad) = job_payloads(pools, apply).await?;
    let mut failed = bad.len();
    for row in &bad {
        writeln!(w, "  {row}")?;
    }
    for (label, rows) in found {
        match rows {
            Ok(rows) => {
                writeln!(w, "  {label}: {}", rows.summary(apply))?;
                total.add(rows);
            }
            Err(e) => {
                failed += 1;
                writeln!(w, "  {label}: {e}")?;
            }
        }
    }
    let dry = if apply {
        ""
    } else {
        " (dry run; pass --apply)"
    };
    writeln!(w, "reseal-jobs: {}{dry}", total.summary(apply))?;
    if failed > 0 {
        return Err(TenancyError::Validation(format!(
            "{failed} database(s) could not be read"
        )));
    }
    Ok(())
}

/// One database's name and what its sealed job payloads need.
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
type JobRows = (String, Result<crate::jobs::pg::SealedRows, String>);

/// The sealed job payloads of the registry, then of each tenant, switched-off
/// ones too (bound to its org id), one tenant pool open at a time; `apply`
/// re-seals. Also the org rows that do not read.
/// Tenant pools are background ones: no role is set up, no SQLite file made.
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
pub(super) async fn job_payloads<DB: TenantDb>(
    pools: &TenantPools<DB>,
    apply: bool,
) -> Result<(Vec<JobRows>, Vec<crate::core::tenant::BadOrgRow>), TenancyError> {
    use crate::jobs::pg::reseal_rows;
    let registry = pools.registry_pool();
    let mut out = vec![(
        "registry".to_owned(),
        reseal_rows(&registry, None, apply)
            .await
            .map_err(|e| e.to_string()),
    )];
    let (orgs, bad) = tenants_by_slug(&registry).await?;
    for org in orgs {
        let Some(tenant) = crate::core::tenant::TenantSlug::of(&org) else {
            out.push((org.slug, Err("the org has no id".to_owned())));
            continue;
        };
        let bg = match pools.background_pool(&org).await {
            Ok(bg) => bg,
            Err(e) => {
                out.push((org.slug, Err(format!("cannot reach the tenant: {e}"))));
                continue;
            }
        };
        let rows = reseal_rows(bg.pool(), Some(tenant.org_id), apply)
            .await
            .map_err(|e| e.to_string());
        bg.close().await;
        out.push((org.slug, rows));
    }
    Ok((out, bad))
}
