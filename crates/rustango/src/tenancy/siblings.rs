//! The sibling databases (Postgres: schemas) `[tenancy.schema_aliases]`
//! gives a tenant: claimed in the registry, created before a run, found
//! for purge, and dropped.

use crate::orm::shortcuts::ModelShortcuts as _;
use std::collections::BTreeMap;

use crate::core::tenant::{BackendKind, Org, StorageMode};
use crate::core::Column as _;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use crate::sql::server::ServerHost;
use crate::sql::server::{Rights, SiblingName};
use crate::sql::FetcherPool as _;
use crate::sql::{Pool, SchemaAliasError};

use super::error::TenancyError;
use super::pools::{TenantDb, TenantPools};

/// Who owns a name on one server: the registry's record of each tenant's
/// own database (Postgres schema mode: schema) and siblings. Purge and
/// grants act on these rows, never on what the rule renders now.
///
/// One row claims `physical` for `org_slug` on `place`; `logical` is the
/// model schema it serves, or `None` for the tenant's own name. A name is
/// unique per place, so two tenants cannot hold the same one.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_tenant_siblings",
    app = "tenancy",
    access = "never",
    scope = "registry",
    display = "physical",
    unique_together = "place, physical",
    unique_together = "org_slug, logical"
)]
#[non_exhaustive]
pub struct TenantSibling {
    #[rustango(primary_key)]
    pub id: crate::sql::Auto<i64>,
    #[rustango(max_length = 64)]
    #[rustango(help_text = "Slug of the tenant that owns the name.")]
    #[rustango(verbose_name = "Tenant slug")]
    pub org_slug: String,
    #[rustango(help_text = "The tenant, when its row has an id.")]
    #[rustango(verbose_name = "Tenant")]
    pub org_id: Option<i64>,
    /// [`ServerPlace`]: where the name must be unique.
    #[rustango(max_length = 255)]
    #[rustango(help_text = "MySQL `host:port`; Postgres `host:port/database`.")]
    #[rustango(verbose_name = "Place")]
    pub place: String,
    #[rustango(max_length = 63)]
    #[rustango(help_text = "The model schema the name serves. Empty: the tenant's own name.")]
    #[rustango(verbose_name = "Logical name")]
    pub logical: Option<String>,
    #[rustango(max_length = 63)]
    #[rustango(help_text = "The database (Postgres: schema) name.")]
    #[rustango(verbose_name = "Physical name")]
    pub physical: String,
    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the name was claimed. Set by the database.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: crate::sql::Auto<chrono::DateTime<chrono::Utc>>,
}

/// Where a name must be unique: MySQL `host:port`, Postgres
/// `host:port/database` (schemas live in one database).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ServerPlace(String);

impl ServerPlace {
    /// `None` on SQLite, which has no siblings.
    pub(crate) fn of_pool(pool: &Pool) -> Option<Self> {
        match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => Some(Self::of_pg(&p.connect_options())),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => Some(Self::of_mysql(&p.connect_options())),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(_) => None,
        }
    }

    /// The place a tenant URL connects to; `None` when unreadable or SQLite.
    pub(crate) fn of_url(url: &str) -> Option<Self> {
        match BackendKind::of_url(url)? {
            #[cfg(feature = "postgres")]
            BackendKind::Postgres => url
                .parse::<sqlx::postgres::PgConnectOptions>()
                .ok()
                .map(|o| Self::of_pg(&o)),
            #[cfg(feature = "mysql")]
            BackendKind::MySql => url
                .parse::<sqlx::mysql::MySqlConnectOptions>()
                .ok()
                .map(|o| Self::of_mysql(&o)),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    #[cfg(feature = "postgres")]
    fn of_pg(o: &sqlx::postgres::PgConnectOptions) -> Self {
        let db = o.get_database().unwrap_or(o.get_username());
        Self(format!("{}/{db}", ServerHost::of_pg(o).as_str()))
    }

    #[cfg(feature = "mysql")]
    fn of_mysql(o: &sqlx::mysql::MySqlConnectOptions) -> Self {
        Self(ServerHost::of_mysql(o).as_str().to_owned())
    }

    /// The place of database `database` on a saved server, as a pool on
    /// it reads it; `None` on SQLite.
    pub(crate) fn of_server(server: &super::DbServer, database: &str) -> Option<Self> {
        let host = server.server_host()?;
        match server.backend {
            BackendKind::Postgres => Some(Self(format!("{}/{database}", host.as_str()))),
            _ => Some(Self(host.as_str().to_owned())),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// `pool`'s login dialled at this place instead, on first use. `None`
    /// when the options would not dial exactly this place, as with a socket.
    fn dial(&self, pool: &Pool) -> Option<Pool> {
        let server = self.0.split('/').next()?;
        let (host, port) = server.rsplit_once(':')?;
        let port: u16 = port.parse().ok()?;
        let wait = super::db_identity::PROBE_TIMEOUT;
        #[allow(unreachable_patterns)]
        let dialled: Option<Pool> = match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => Some(
                crate::sql::PgPoolOptions::new()
                    .acquire_timeout(wait)
                    .connect_lazy_with((*p.connect_options()).clone().host(host).port(port))
                    .into(),
            ),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => Some(
                crate::sql::MySqlPoolOptions::new()
                    .acquire_timeout(wait)
                    .connect_lazy_with((*p.connect_options()).clone().host(host).port(port))
                    .into(),
            ),
            _ => {
                let _ = (host, port, wait);
                None
            }
        };
        dialled.filter(|p| Self::of_pool(p).as_ref() == Some(self))
    }
}

/// Where a claimed name must be unique. Postgres: its place. MySQL: the
/// whole registry, as one server spelled two ways (`localhost`,
/// `127.0.0.1`) is one namespace; every tenant uses the registry's backend.
#[derive(Debug, Clone, Copy)]
struct Scope {
    fleet: bool,
}

impl Scope {
    fn of(registry: &Pool) -> Self {
        Self {
            fleet: registry.dialect().kind() == crate::sql::DialectKind::Mysql,
        }
    }

    /// The part of `place` two claims must share to clash.
    fn key(self, place: &str) -> &str {
        if self.fleet {
            ""
        } else {
            place
        }
    }
}

/// A name another tenant owns: the error names no tenant, the log does.
fn taken_by_other(name: String, owner: &str) -> SchemaAliasError {
    tracing::warn!(target: "rustango::tenancy", name = %name, owner = %owner,
        "schema aliases: name owned by another tenant");
    SchemaAliasError::Collision {
        name,
        with: "another tenant".to_owned(),
    }
}

/// `DROP DATABASE IF EXISTS` (MySQL) or `DROP SCHEMA IF EXISTS … CASCADE`
/// (Postgres) for each of `siblings`, on `pool`. `dropped` gets each one
/// gone, also when a later drop fails.
pub(crate) async fn drop_all(
    pool: &Pool,
    siblings: &[SiblingName],
    dropped: &mut Vec<String>,
) -> Result<(), TenancyError> {
    #[cfg(feature = "mysql")]
    if pool.dialect().kind() == crate::sql::DialectKind::Mysql {
        return drop_mysql(pool, siblings, dropped).await;
    }
    let d = pool.dialect();
    for s in siblings {
        let sql = s.drop_sql(d).ok_or_else(|| {
            TenancyError::Validation("SQLite has no sibling databases".to_owned())
        })?;
        super::server_admin::drop_together(pool, &[(sql, format!("sibling schema `{s}`"))]).await?;
        dropped.push(s.as_str().to_owned());
        tracing::info!(target: "rustango::tenancy", sibling = %s, "dropped sibling");
    }
    Ok(())
}

/// MySQL: FKs between the tenant database and its siblings point both
/// ways, so drop on one connection with FK checks off. The connection
/// is closed afterwards, never returned to the pool with checks off.
#[cfg(feature = "mysql")]
async fn drop_mysql(
    pool: &Pool,
    siblings: &[SiblingName],
    dropped: &mut Vec<String>,
) -> Result<(), TenancyError> {
    use crate::sql::raw_execute_on;
    let d = crate::sql::MySql;
    let mut conn = pool.acquire().await?;
    super::server_admin::bound_lock_waits(&mut conn).await?;
    super::server_admin::ignore_foreign_keys(&mut conn).await?;
    for s in siblings {
        let sql = s.drop_sql(&d).unwrap_or_default();
        raw_execute_on(&sql, Vec::new(), &mut conn)
            .await
            .map_err(|e| TenancyError::of_drop(e, || format!("sibling database `{s}`")))?;
        dropped.push(s.as_str().to_owned());
        tracing::info!(target: "rustango::tenancy", sibling = %s, "dropped sibling");
    }
    Ok(())
}

/// Whether `org`'s backend keeps siblings apart from its database: MySQL
/// always; Postgres only in schema mode (in database mode they are
/// schemas inside the database a purge drops).
pub(crate) fn separate(org: &Org) -> bool {
    match org.backend_kind {
        BackendKind::MySql => true,
        BackendKind::Postgres => org.storage_mode == StorageMode::Schema,
        BackendKind::Sqlite => false,
    }
}

// ---------------------------------------------------------------- claims

/// Names no tenant may own, built once per run: every shared name, every
/// logical name under `no_tenant = "logical"`, and the schemas (MySQL: the
/// database) the registry reads. Also the names of tenants whose row cannot
/// be read, which nobody may newly claim.
#[derive(Debug, Default)]
pub(crate) struct Taken {
    names: BTreeMap<String, &'static str>,
    unreadable: Vec<UnreadableTenant>,
}

/// The names a tenant with an unreadable row may own.
#[derive(Debug)]
struct UnreadableTenant {
    slug: String,
    /// `(place, name)`; `None` when its URL does not tell, so any name may be its.
    names: Option<Vec<(String, String)>>,
}

impl Taken {
    /// # Errors
    /// Driver errors reading the registry.
    pub(crate) async fn build(
        registry: &Pool,
        secrets: &super::TenantSecrets,
    ) -> Result<Self, TenancyError> {
        let Some(rule) = crate::sql::schema_alias::schema_alias_rule() else {
            return Ok(Self::default());
        };
        let own: Vec<(Option<String>,)> = match registry.dialect().default_schemas_sql() {
            Some(sql) => crate::sql::raw_query_pool(sql, Vec::new(), registry).await?,
            None => Vec::new(),
        };
        let mut taken = Self::of(&rule, own.into_iter().filter_map(|(n,)| n));
        taken.unreadable = unreadable_tenants(registry, secrets, &rule).await?;
        Ok(taken)
    }

    fn of(
        rule: &crate::sql::schema_alias::SchemaAliasRule,
        registry: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut out = BTreeMap::new();
        for n in rule.not_per_tenant() {
            out.insert(
                n.to_owned(),
                "a shared or registry name of [tenancy.schema_aliases]",
            );
        }
        for n in registry {
            out.entry(n).or_insert("a schema the registry reads");
        }
        Self {
            names: out,
            unreadable: Vec::new(),
        }
    }

    fn check(&self, name: &str) -> Result<(), SchemaAliasError> {
        match self.names.get(name) {
            Some(with) => Err(SchemaAliasError::Collision {
                name: name.to_owned(),
                with: (*with).to_owned(),
            }),
            None => Ok(()),
        }
    }

    /// Refuse a new claim of `name` at `place` that a tenant with an
    /// unreadable row may own.
    fn check_new(&self, scope: Scope, place: &str, name: &str) -> Result<(), SchemaAliasError> {
        let owner = self.unreadable.iter().find(|t| match &t.names {
            None => true,
            Some(names) => names
                .iter()
                .any(|(p, n)| n == name && scope.key(p) == scope.key(place)),
        });
        let Some(owner) = owner else {
            return Ok(());
        };
        tracing::warn!(target: "rustango::tenancy", name = %name, owner = %owner.slug,
            "schema aliases: a tenant whose row cannot be read may own the name");
        Err(SchemaAliasError::Collision {
            name: name.to_owned(),
            with: "a tenant whose row cannot be read (`check-tenants` lists it, \
                   `repair-tenant` fixes it)"
                .to_owned(),
        })
    }
}

/// Each tenant whose row cannot be read, with the names it may own. One that
/// claims all its names is left out: its claims protect them.
async fn unreadable_tenants(
    registry: &Pool,
    secrets: &super::TenantSecrets,
    rule: &crate::sql::schema_alias::SchemaAliasRule,
) -> Result<Vec<UnreadableTenant>, TenancyError> {
    use crate::core::{SqlValue, TextEnum as _};
    let mut ids: Vec<i64> = Org::check_stored_values(registry)
        .await?
        .bad
        .iter()
        .map(|b| b.id)
        .collect();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let claims: Vec<TenantSibling> = TenantSibling::objects().fetch(registry).await?;
    let rows = Org::objects()
        .where_(Org::id.is_in(ids))
        .values_list(&["slug", "schema_name", "database_url", "storage_mode"])
        .fetch(registry)
        .await?;
    let text = |v: &SqlValue| match v {
        SqlValue::String(s) => Some(s.clone()),
        _ => None,
    };
    let postgres = registry.dialect().kind() == crate::sql::DialectKind::Postgres;
    let mut out = Vec::new();
    for row in rows {
        let [slug, schema_name, url, mode] = row.as_slice() else {
            continue;
        };
        let slug = text(slug).unwrap_or_default();
        let has = |logical: Option<&str>| {
            claims
                .iter()
                .any(|c| c.org_slug == slug && c.logical.as_deref() == logical)
        };
        // A Postgres database tenant claims no own name.
        if (postgres || has(None)) && rule.per_tenant().all(|l| has(Some(l))) {
            continue;
        }
        let mode = text(mode).and_then(|m| StorageMode::from_db(&m).ok());
        let mut names = Some(Vec::new());
        if postgres && mode != Some(StorageMode::Database) {
            if let (Some(place), Some(names)) = (ServerPlace::of_pool(registry), &mut names) {
                let own =
                    crate::core::tenant::effective_schema(text(schema_name).as_deref(), &slug)
                        .to_owned();
                names.extend(owned_names(rule, &place, own, true));
            }
        }
        if mode != Some(StorageMode::Schema) {
            match own_database(secrets, text(url).as_deref()).await {
                Some((place, own)) => {
                    if let Some(names) = &mut names {
                        names.extend(owned_names(rule, &place, own, !postgres));
                    }
                }
                // On Postgres its siblings are inside its own database.
                None if postgres => {}
                None => names = None,
            }
        }
        out.push(UnreadableTenant { slug, names });
    }
    Ok(out)
}

/// The names the tenant on `own` owns at `place`; `own` itself when it
/// shares a namespace with its siblings.
fn owned_names(
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    place: &ServerPlace,
    own: String,
    with_own: bool,
) -> Vec<(String, String)> {
    let siblings = rule.rendered_siblings(&own);
    let own = with_own.then_some(own);
    let at = |n: String| (place.as_str().to_owned(), n);
    siblings.into_iter().chain(own).map(at).collect()
}

/// Where a stored `database_url` points, and the database it names; `None`
/// when it is empty or cannot be resolved.
async fn own_database(
    secrets: &super::TenantSecrets,
    reference: Option<&str>,
) -> Option<(ServerPlace, String)> {
    use super::secrets::SecretsResolver as _;
    let url = secrets.resolve(reference?).await.ok()?;
    ServerPlace::of_url(&url).zip(super::db_identity::url_database(&url))
}

/// A name a tenant needs claimed: `logical` `None` is its own name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Want {
    logical: Option<String>,
    physical: String,
}

/// What `names` needs claimed: the own name when it shares a namespace
/// with the siblings (`claim_own`), then each per-tenant sibling.
fn wanted(
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    names: &crate::sql::SchemaNames,
    own: &str,
    claim_own: bool,
) -> Result<(Vec<Want>, Vec<SiblingName>), SchemaAliasError> {
    let mut wants = Vec::new();
    let mut siblings = Vec::new();
    if claim_own {
        wants.push(Want {
            logical: None,
            physical: own.to_owned(),
        });
    }
    for logical in rule.per_tenant() {
        let physical = names.physical(logical)?;
        if claim_own && physical == own {
            continue;
        }
        let sibling = SiblingName::new(physical)?;
        wants.push(Want {
            logical: Some(logical.to_owned()),
            physical: sibling.as_str().to_owned(),
        });
        siblings.push(sibling);
    }
    Ok((wants, siblings))
}

/// The per-tenant siblings of the tenant on `own`, as its run makes them;
/// none when the rule does not map it.
pub(crate) fn per_tenant_siblings(own: &str) -> Vec<SiblingName> {
    let Some(rule) = crate::sql::schema_alias::schema_alias_rule() else {
        return Vec::new();
    };
    let names = crate::sql::schema_alias::names_cached(own);
    if !names.is_mapped() {
        return Vec::new();
    }
    let mut out = wanted(&rule, &names, own, true).map_or_else(|_| Vec::new(), |(_, s)| s);
    out.sort();
    out.dedup();
    out
}

/// The sibling names `slug` holds, without its own name.
///
/// # Errors
/// Driver failures reading the registry.
#[cfg(feature = "postgres")]
pub(crate) async fn siblings_of(registry: &Pool, slug: &str) -> Result<Vec<String>, TenancyError> {
    let rows: Vec<TenantSibling> = TenantSibling::objects()
        .where_(TenantSibling::org_slug.eq(slug.to_owned()))
        .where_(TenantSibling::logical.is_not_null())
        .order_by(&[("physical", false)])
        .fetch(registry)
        .await?;
    Ok(rows.into_iter().map(|c| c.physical).collect())
}

/// The siblings claimed, at `registry`'s place, for the schema tenant whose
/// own schema is `schema`: the only ones its login is granted.
///
/// # Errors
/// Driver errors.
#[cfg(feature = "postgres")]
pub(crate) async fn claimed_by_schema(
    registry: &Pool,
    schema: &str,
) -> Result<Vec<String>, TenancyError> {
    let Some(place) = ServerPlace::of_pool(registry) else {
        return Ok(Vec::new());
    };
    let mut claims: Vec<TenantSibling> = TenantSibling::objects().fetch(registry).await?;
    at_registry(registry, &mut claims);
    let here = |c: &&TenantSibling| c.place == place.as_str();
    let Some(owner) = claims
        .iter()
        .filter(here)
        .find(|c| c.logical.is_none() && c.physical == schema)
    else {
        return Ok(Vec::new());
    };
    Ok(claims
        .iter()
        .filter(here)
        .filter(|c| c.org_slug == owner.org_slug && c.logical.is_some())
        .map(|c| c.physical.clone())
        .collect())
}

/// The siblings of schema tenant `schema` that exist, as its login's plan
/// takes them: per-tenant ones once the registry holds their claim, shared
/// ones read-only. One not made or claimed yet gets its grants from the
/// run that claims and makes it.
///
/// # Errors
/// Driver errors.
#[cfg(feature = "postgres")]
pub(crate) async fn schema_tenant_siblings(
    registry: &Pool,
    schema: &str,
) -> Result<
    (
        Vec<super::logins::OwnSibling>,
        Vec<super::logins::SharedSibling>,
    ),
    TenancyError,
> {
    use super::logins::{OwnSibling, SharedSibling};
    let shared: Vec<String> = crate::sql::schema_alias::schema_alias_rule()
        .map(|r| r.shared().map(|s| s.as_str().to_owned()).collect())
        .unwrap_or_default();
    let names = crate::sql::schema_alias::names_cached(schema);
    let siblings = names.siblings();
    // Only per-tenant siblings have claims: a registry not yet migrated to
    // the claims table still serves tenants the rule gives none.
    let claimed = if siblings.iter().any(|sib| !shared.iter().any(|s| s == sib)) {
        claimed_by_schema(registry, schema).await?
    } else {
        Vec::new()
    };
    let (mut own, mut common) = (Vec::new(), Vec::new());
    for sib in siblings {
        let is_shared = shared.iter().any(|s| s == sib);
        if !is_shared && !claimed.iter().any(|c| c == sib) {
            continue;
        }
        let name = SiblingName::new(sib)?;
        if !crate::migrate::places::sibling_exists(registry, &name).await? {
            continue;
        }
        if is_shared {
            common.push(SharedSibling::shared(name));
        } else {
            own.push(OwnSibling::claimed(name));
        }
    }
    Ok((own, common))
}

/// One tenant's claims at a place that is another name of their server.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Renamed {
    from: String,
    to: String,
    slug: String,
}

/// Read every schema tenant's `claims` at the registry's present place, and
/// return what changed. A schema lives in the database that holds its claim,
/// so any other place there is an older name of the registry. Only a schema
/// tenant claims its own name on Postgres.
fn at_registry(registry: &Pool, claims: &mut [TenantSibling]) -> Vec<Renamed> {
    if registry.dialect().kind() != crate::sql::DialectKind::Postgres {
        return Vec::new();
    }
    let Some(place) = ServerPlace::of_pool(registry) else {
        return Vec::new();
    };
    let mut renamed: Vec<Renamed> = claims
        .iter()
        .filter(|c| c.logical.is_none() && c.place != place.as_str())
        .map(|c| Renamed {
            from: c.place.clone(),
            to: place.as_str().to_owned(),
            slug: c.org_slug.clone(),
        })
        .collect();
    renamed.sort();
    apply(claims, &renamed);
    renamed
}

fn apply(claims: &mut [TenantSibling], renamed: &[Renamed]) {
    if renamed.is_empty() {
        return;
    }
    let to: BTreeMap<(&str, &str), &str> = renamed
        .iter()
        .map(|r| ((&*r.slug, &*r.from), &*r.to))
        .collect();
    for c in claims {
        if let Some(place) = to.get(&(&*c.org_slug, &*c.place)) {
            c.place = (*place).to_owned();
        }
    }
}

/// Store `renamed`, whose claims in `claims` have their new place already.
///
/// # Errors
/// [`SchemaAliasError::Collision`] when another tenant claimed one of the
/// names under the new place; driver errors.
async fn store_renamed(registry: &Pool, renamed: &[Renamed]) -> Result<(), TenancyError> {
    use crate::sql::UpdaterPool as _;
    // `renamed` is sorted, so each pair of places is one run of slugs.
    for group in renamed.chunk_by(|a, b| (&a.from, &a.to) == (&b.from, &b.to)) {
        for part in group.chunks(500) {
            let slugs: Vec<String> = part.iter().map(|r| r.slug.clone()).collect();
            let (from, to) = (&part[0].from, &part[0].to);
            let moved = TenantSibling::objects()
                .where_(TenantSibling::place.eq(from.clone()))
                .where_(TenantSibling::org_slug.is_in(slugs))
                .update()
                .set_typed(TenantSibling::place.set(to.clone()))
                .execute(registry)
                .await;
            match moved {
                Ok(n) => {
                    tracing::info!(target: "rustango::tenancy", claims = n, from = %from, to = %to,
                        "schema aliases: the server has a new name; claims updated");
                }
                Err(e) if e.is_unique_violation() => {
                    return Err(SchemaAliasError::Collision {
                        name: format!("a name claimed at {from}"),
                        with: format!("another tenant's claim at {to}"),
                    }
                    .into())
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

/// How to reach a database tenant's server as it is named now.
enum Reach<'a> {
    Pool(&'a Pool),
    Login(&'a super::logins::PoolLogin),
}

/// `org`'s `claims` with each place that is another name of `place`'s
/// server changed to `place`, stored too. A place not proven to be that
/// server stays, and the caller refuses it.
async fn settle(
    registry: &Pool,
    org: &Org,
    place: &ServerPlace,
    reach: Option<Reach<'_>>,
    claims: &mut [TenantSibling],
) -> Result<(), TenancyError> {
    let mut renamed = Vec::new();
    match reach {
        _ if org.storage_mode == StorageMode::Schema => renamed = at_registry(registry, claims),
        None => {}
        Some(reach) => {
            let old: std::collections::BTreeSet<String> = claims
                .iter()
                .filter(|c| c.place != place.as_str())
                .map(|c| c.place.clone())
                .collect();
            if old.is_empty() {
                return Ok(());
            }
            let opened = match reach {
                Reach::Pool(_) => None,
                Reach::Login(l) => Some(super::db_identity::probe_login(&org.slug, l).await),
            };
            let now = match (&reach, &opened) {
                (Reach::Pool(p), _) => Some(*p),
                (_, Some(Ok(p))) => Some(p),
                (_, Some(Err(e))) => {
                    tracing::warn!(target: "rustango::tenancy", tenant = %org.slug, error = %e,
                        "schema aliases: the tenant's server cannot be reached; claims keep their place");
                    None
                }
                _ => None,
            };
            for from in old {
                let Some((now, then)) =
                    now.and_then(|now| Some((now, ServerPlace(from.clone()).dial(now)?)))
                else {
                    continue;
                };
                let same = super::db_identity::same_database(now, &then).await;
                then.close().await;
                match same {
                    Ok(true) => renamed.push(Renamed {
                        from,
                        to: place.as_str().to_owned(),
                        slug: org.slug.clone(),
                    }),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(target: "rustango::tenancy", tenant = %org.slug, from = %from, error = %e,
                            "schema aliases: cannot tell whether the claimed place is the same server");
                    }
                }
            }
            if let Some(Ok(p)) = opened {
                p.close().await;
            }
            apply(claims, &renamed);
        }
    }
    store_renamed(registry, &renamed).await
}

/// The wants `claims` (one tenant's) lack. A logical name claimed as
/// another name or place means the rule changed: refused.
fn unclaimed(
    place: &ServerPlace,
    wants: &[Want],
    claims: &[&TenantSibling],
) -> Result<Vec<Want>, SchemaAliasError> {
    let mut out = Vec::new();
    for w in wants {
        let Some(c) = claims.iter().find(|c| c.logical == w.logical) else {
            out.push(w.clone());
            continue;
        };
        if c.place == place.as_str() && c.physical == w.physical {
            continue;
        }
        let (claimed, now) = if c.place == place.as_str() {
            (c.physical.clone(), w.physical.clone())
        } else {
            (
                format!("{} on {}", c.physical, c.place),
                format!("{} on {}", w.physical, place.as_str()),
            )
        };
        return Err(SchemaAliasError::RuleChanged {
            logical: w.logical.clone().unwrap_or_else(|| "own".to_owned()),
            claimed,
            now,
        });
    }
    Ok(out)
}

fn claim_row(org: &Org, place: &ServerPlace, w: Want) -> TenantSibling {
    TenantSibling {
        id: crate::sql::Auto::default(),
        org_slug: org.slug.clone(),
        org_id: org.id.get().copied(),
        place: place.as_str().to_owned(),
        logical: w.logical,
        physical: w.physical,
        created_at: crate::sql::Auto::default(),
    }
}

/// Insert `rows` in one transaction. A name another tenant claimed first
/// refuses them all; the same claims made by a concurrent run of the same
/// tenant are fine.
async fn claim(registry: &Pool, rows: Vec<TenantSibling>) -> Result<(), TenancyError> {
    if rows.is_empty() {
        return Ok(());
    }
    let scope = Scope::of(registry);
    if scope.fleet {
        // The unique index covers one place; a MySQL name clashes at any.
        let physical: Vec<String> = rows.iter().map(|r| r.physical.clone()).collect();
        let held: Vec<TenantSibling> = TenantSibling::objects()
            .where_(TenantSibling::physical.is_in(physical))
            .fetch(registry)
            .await?;
        for r in &rows {
            if let Some(h) = held
                .iter()
                .find(|h| h.physical == r.physical && h.org_slug != r.org_slug)
            {
                return Err(taken_by_other(h.physical.clone(), &h.org_slug).into());
            }
        }
    }
    let keys: Vec<(String, String, String, Option<String>)> = rows
        .iter()
        .map(|r| {
            (
                r.place.clone(),
                r.physical.clone(),
                r.org_slug.clone(),
                r.logical.clone(),
            )
        })
        .collect();
    let pool = registry.clone();
    let inserted = crate::sql::atomic(registry, move |_| {
        Box::pin(async move {
            let mut rows = rows;
            TenantSibling::bulk_insert(&mut rows, &pool).await
        })
    })
    .await;
    match inserted {
        Ok(()) => Ok(()),
        Err(e) if e.is_unique_violation() => {
            let held: Vec<TenantSibling> = TenantSibling::objects().fetch(registry).await?;
            let mine = keys.iter().all(|(place, physical, slug, logical)| {
                held.iter().any(|h| {
                    &h.place == place
                        && &h.physical == physical
                        && &h.org_slug == slug
                        && &h.logical == logical
                })
            });
            if mine {
                return Ok(());
            }
            let other = keys.iter().find_map(|(place, physical, slug, _)| {
                held.iter()
                    .find(|h| {
                        scope.key(&h.place) == scope.key(place)
                            && &h.physical == physical
                            && &h.org_slug != slug
                    })
                    .map(|h| (physical.clone(), h.org_slug.clone()))
            });
            Err(match other {
                Some((name, slug)) => taken_by_other(name, &slug),
                None => SchemaAliasError::Collision {
                    name: keys[0].1.clone(),
                    with: "a concurrent claim".to_owned(),
                },
            }
            .into())
        }
        Err(e) => Err(e.into()),
    }
}

/// The login `prepare` grants each per-tenant sibling to, and what it may
/// do there: on MySQL that `user@host` only, never another host's account
/// of the same user; on Postgres the role (`host` is `None`).
#[derive(Debug, Clone)]
pub(crate) struct SiblingGrant {
    pub(crate) to: crate::sql::ServerAccount,
    pub(crate) rights: Rights,
}

/// Whether `prepare` may take a sibling that exists already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Existing {
    /// A run: the tenant's earlier run made it.
    Adopt,
    /// A new tenant: one that exists is someone else's (a leftover, or
    /// another app's), so it is refused before anything is claimed.
    Refuse,
}

/// What [`prepare`] made.
#[derive(Debug, Default)]
pub(crate) struct Prepared {
    /// The siblings it created; ones already there are not listed.
    pub(crate) created: Vec<SiblingName>,
}

/// Before `org`'s run on `tenant`, outside any transaction: refuse a
/// changed rule or a login without rights on the siblings, claim new
/// names, create the siblings, then grant them to `grant` (Postgres: the
/// shared schemas read-only too).
/// Nothing is written unless every check passes, and nothing is created
/// unless every name is claimed for `org`. `done` collects the siblings
/// created, also when a later step fails.
///
/// # Errors
/// [`SchemaAliasError::RuleChanged`], [`SchemaAliasError::Collision`]
/// (a taken name, another tenant's claim or schema), a sibling name the
/// rule renders badly, [`TenancyError::SiblingRights`], driver errors.
pub(crate) async fn prepare(
    registry: &Pool,
    org: &Org,
    tenant: &Pool,
    placement: &crate::migrate::places::Placement,
    taken: &Taken,
    existing: Existing,
    grant: Option<SiblingGrant>,
    done: &mut Prepared,
) -> Result<(), TenancyError> {
    let Some(rule) = crate::sql::schema_alias::schema_alias_rule() else {
        return Ok(());
    };
    let Some(place) = ServerPlace::of_pool(tenant).filter(|_| placement.names().is_mapped()) else {
        return Ok(());
    };
    crate::sql::refuse_in_block(
        tenant,
        "siblings::prepare",
        "`CREATE DATABASE` commits an open MySQL transaction",
    )?;
    let (wants, siblings) = wanted(
        &rule,
        placement.names(),
        placement.own(),
        placement.own_is_tenant(),
    )?;
    for w in &wants {
        taken.check(&w.physical)?;
    }
    super::rights::RightsReport::for_siblings(tenant, &siblings, Rights::Migrate)
        .await?
        .require("the migrating login cannot create or migrate the tenant's siblings")?;
    // Schema mode: a schema tenant created before its claim still owns its schema.
    #[cfg(feature = "postgres")]
    if matches!(
        tenant.role(),
        Some(crate::sql::PoolRole::Tenant(
            crate::sql::TenantPlace::Schema(_)
        ))
    ) {
        for s in &siblings {
            if super::org_host::schema_claimed(registry, s.as_str(), org.id.get().copied()).await? {
                return Err(SchemaAliasError::Collision {
                    name: s.as_str().to_owned(),
                    with: "another tenant's schema".to_owned(),
                }
                .into());
            }
        }
    }
    if existing == Existing::Refuse {
        for s in &siblings {
            if crate::migrate::places::sibling_exists(tenant, s).await? {
                return Err(exists_already(s));
            }
        }
    }
    let mut claims: Vec<TenantSibling> = TenantSibling::objects()
        .where_(TenantSibling::org_slug.eq(org.slug.clone()))
        .fetch(registry)
        .await?;
    settle(
        registry,
        org,
        &place,
        Some(Reach::Pool(tenant)),
        &mut claims,
    )
    .await?;
    let mine: Vec<&TenantSibling> = claims.iter().collect();
    let new = unclaimed(&place, &wants, &mine)?;
    for w in &new {
        taken.check_new(Scope::of(registry), place.as_str(), &w.physical)?;
    }
    claim(
        registry,
        new.into_iter().map(|w| claim_row(org, &place, w)).collect(),
    )
    .await?;
    for s in &siblings {
        if crate::migrate::places::create_sibling(tenant, s).await? {
            done.created.push(s.clone());
        } else if existing == Existing::Refuse {
            // Made by someone else since the check: never granted.
            return Err(exists_already(s));
        }
    }
    match grant {
        Some(grant) => grant_siblings(tenant, &rule, &siblings, &grant).await,
        None => Ok(()),
    }
}

/// `org`'s [`Placement`](crate::migrate::places::Placement) on `tenant`,
/// with its names claimed and siblings made: what each engine's tenant run
/// does first.
///
/// # Errors
/// As [`Placement::for_run`](crate::migrate::places::Placement::for_run)
/// and [`prepare`].
pub(crate) async fn prepare_run(
    registry: &Pool,
    org: &Org,
    tenant: &Pool,
    taken: &Taken,
    grant: Option<SiblingGrant>,
) -> Result<crate::migrate::places::Placement, TenancyError> {
    let placement = crate::migrate::places::Placement::for_run(tenant).await?;
    // Boxed: the fleet future is large in debug builds.
    Box::pin(prepare(
        registry,
        org,
        tenant,
        &placement,
        taken,
        Existing::Adopt,
        grant,
        &mut Prepared::default(),
    ))
    .await?;
    Ok(placement)
}

fn exists_already(s: &SiblingName) -> TenancyError {
    SchemaAliasError::Collision {
        name: s.as_str().to_owned(),
        with: "a database that exists already".to_owned(),
    }
    .into()
}

/// `grant.rights` on each of `siblings` to `grant.to`, and the shared
/// siblings that exist read-only. MySQL escapes each grant to that one
/// database.
async fn grant_siblings(
    pool: &Pool,
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    siblings: &[SiblingName],
    grant: &SiblingGrant,
) -> Result<(), TenancyError> {
    use crate::sql::logins::{At, Grant, GrantTarget, ServerCaps};
    let (Some(e), Some(caps)) = (pool.dialect().logins(), ServerCaps::read(pool).await?) else {
        return Ok(());
    };
    let shared = existing_shared(pool, rule).await?;
    let wanted = siblings
        .iter()
        .map(|s| (s, grant.rights))
        .chain(shared.iter().map(|s| (s, Rights::Read)));
    let mut stmts: Vec<String> = Vec::new();
    for (s, rights) in wanted {
        let on = GrantTarget::Sibling {
            name: s.clone(),
            home: At::Server,
        };
        let g = Grant::new(on, rights);
        // What this login may grant on what exists there; Postgres only.
        if let Some(q) = e.grantable_sql(&g, &[]) {
            let rows: Vec<(String, String, String)> =
                crate::sql::raw_query_pool(&q.stmt.sql, q.stmt.params().to_vec(), pool).await?;
            stmts.extend(e.object_grants_sql(&g, &grant.to, &rows));
        }
        let sql = e
            .grant_sql(&caps, &g, &grant.to)
            .map_err(|e| TenancyError::Validation(e.to_string()))?;
        stmts.extend(sql.into_iter().map(|g| g.sql));
    }
    for sql in &stmts {
        crate::sql::raw_execute_pool(sql, Vec::new(), pool)
            .await
            .map_err(|e| {
                TenancyError::Validation(format!(
                    "could not give `{}` its rights on the tenant's siblings ({e}): the \
                     migrating login needs them WITH GRANT OPTION",
                    grant.to.user
                ))
            })?;
    }
    Ok(())
}

/// The rule's shared siblings that exist on `pool`'s server: read-only to
/// every tenant login.
async fn existing_shared(
    pool: &Pool,
    rule: &crate::sql::schema_alias::SchemaAliasRule,
) -> Result<Vec<SiblingName>, TenancyError> {
    let mut out = Vec::new();
    for s in rule.shared() {
        if crate::migrate::places::sibling_exists(pool, s).await? {
            out.push(s.clone());
        }
    }
    Ok(out)
}

/// The delete of `slug`'s claims, for the transaction that removes its
/// tenant row.
///
/// # Errors
/// The query does not compile.
pub(crate) fn forget_claims(slug: &str) -> Result<crate::core::DeleteQuery, TenancyError> {
    Ok(TenantSibling::objects()
        .where_(TenantSibling::org_slug.eq(slug.to_owned()))
        .compile_delete()
        .map_err(crate::sql::ExecError::from)?)
}

/// Claim every tenant's names in one pass, before any tenant runs: a name
/// two tenants render, or one the rule now renders differently, refuses
/// the whole run before anything is written. Returns the claims added.
///
/// A tenant whose URL cannot be read or whose names the rule refuses is
/// left to its own run, whose `prepare` refuses it. So is a database
/// tenant with every name claimed: its URL is not looked up. A row that
/// cannot be read is skipped, and nobody may claim a name it may own.
///
/// # Errors
/// [`SchemaAliasError::Collision`], [`SchemaAliasError::RuleChanged`],
/// driver errors.
pub(crate) async fn backfill<DB: TenantDb>(
    pools: &TenantPools<DB>,
    taken: &Taken,
) -> Result<usize, TenancyError> {
    let Some(rule) = crate::sql::schema_alias::schema_alias_rule() else {
        return Ok(0);
    };
    let registry = pools.registry();
    let registry_place = ServerPlace::of_pool(registry);
    let scope = Scope::of(registry);
    let mut claims: Vec<TenantSibling> = TenantSibling::objects().fetch(registry).await?;
    let renamed = at_registry(registry, &mut claims);
    store_renamed(registry, &renamed).await?;
    let mut owner: BTreeMap<(String, String), String> = claims
        .iter()
        .map(|c| {
            (
                (scope.key(&c.place).to_owned(), c.physical.clone()),
                c.org_slug.clone(),
            )
        })
        .collect();
    let mut rows = Vec::new();
    let (orgs, _) = Org::fetch_reporting(Org::objects(), registry).await?;
    for org in orgs {
        let mut mine: Vec<TenantSibling> = claims
            .iter()
            .filter(|c| c.org_slug == org.slug)
            .cloned()
            .collect();
        if all_claimed(&rule, &org, &mine) {
            continue;
        }
        let target = match claim_target(pools, &org, registry_place.as_ref()).await {
            Ok(Some(target)) => target,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(target: "rustango::tenancy", tenant = %org.slug, error = %e,
                        "schema aliases: tenant URL unreadable; its run claims its names");
                continue;
            }
        };
        let names = crate::sql::schema_alias::names_for_tenant(&target.own);
        if !names.is_mapped() {
            continue;
        }
        let wants = match wanted(&rule, &names, &target.own, target.claim_own) {
            Ok((wants, _)) => wants,
            Err(e) => {
                tracing::warn!(target: "rustango::tenancy", tenant = %org.slug, error = %e,
                    "schema aliases: names not claimed; the tenant's run refuses them");
                continue;
            }
        };
        for w in &wants {
            taken.check(&w.physical)?;
        }
        let place = &target.place;
        settle(registry, &org, place, target.reach(), &mut mine).await?;
        let mine: Vec<&TenantSibling> = mine.iter().collect();
        for w in unclaimed(place, &wants, &mine)? {
            taken.check_new(scope, place.as_str(), &w.physical)?;
            let key = (scope.key(place.as_str()).to_owned(), w.physical.clone());
            if let Some(other) = owner.get(&key).filter(|o| **o != org.slug) {
                return Err(taken_by_other(w.physical, other).into());
            }
            owner.insert(key, org.slug.clone());
            rows.push(claim_row(&org, place, w));
        }
    }
    let added = rows.len();
    claim(registry, rows).await?;
    Ok(added)
}

/// Whether a database tenant already claims every name `rule` gives it, so
/// the backfill skips its URL lookup; its own run still checks them.
fn all_claimed(
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    org: &Org,
    mine: &[TenantSibling],
) -> bool {
    let has = |logical: Option<&str>| mine.iter().any(|c| c.logical.as_deref() == logical);
    org.storage_mode == StorageMode::Database
        && (org.backend_kind != BackendKind::MySql || has(None))
        && rule.per_tenant().all(|l| has(Some(l)))
}

/// Where a tenant's names live, its own name, and whether that is claimed.
struct ClaimTarget {
    place: ServerPlace,
    own: String,
    claim_own: bool,
    /// A database tenant's login; none in schema mode.
    login: Option<super::logins::PoolLogin>,
}

impl ClaimTarget {
    fn reach(&self) -> Option<Reach<'_>> {
        self.login.as_ref().map(Reach::Login)
    }
}

/// `org`'s [`ClaimTarget`], read from the registry with no tenant
/// connection. `None` on SQLite.
///
/// # Errors
/// The tenant URL cannot be resolved or names no database.
async fn claim_target<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    registry_place: Option<&ServerPlace>,
) -> Result<Option<ClaimTarget>, TenancyError> {
    if org.storage_mode == StorageMode::Schema {
        return Ok(registry_place.map(|p| ClaimTarget {
            place: p.clone(),
            own: org.effective_schema().to_owned(),
            claim_own: true,
            login: None,
        }));
    }
    let login = pools.pool_login(org).await?;
    let url = login.url();
    let Some(place) = ServerPlace::of_url(url) else {
        return Ok(None);
    };
    let own = super::db_identity::url_database(url).ok_or_else(|| {
        TenancyError::Validation(format!(
            "tenant `{}`'s database URL names no database, so its siblings are unknown",
            org.slug
        ))
    })?;
    // A Postgres database tenant's siblings are schemas inside its database.
    let claim_own = BackendKind::of_url(url) == Some(BackendKind::MySql);
    Ok(Some(ClaimTarget {
        place,
        own,
        claim_own,
        login: Some(login),
    }))
}

// ---------------------------------------------------------------- create

/// Where a tenant about to be created keeps its names.
#[derive(Debug, Clone)]
pub(crate) struct NewTenant {
    pub(crate) slug: String,
    pub(crate) place: ServerPlace,
    /// Its database (schema mode: schema) name.
    pub(crate) own: String,
    /// The own name shares a namespace with the siblings: MySQL, or a
    /// Postgres schema tenant.
    pub(crate) claim_own: bool,
    /// A Postgres schema tenant, whose siblings must not be another
    /// tenant's schema.
    pub(crate) schema_mode: bool,
}

/// Before a tenant is created: refuse a name the rule gives it (its own
/// or a sibling) that is taken, claimed by another tenant at its place, or
/// (schema mode) another tenant's schema, and an own name the rule renders
/// as an existing tenant's sibling, claimed or not. Reads only; the claims'
/// unique indexes make it race-free when the names are claimed.
///
/// # Errors
/// [`SchemaAliasError::Collision`], a sibling name the rule renders badly,
/// driver errors.
pub(crate) async fn check_unique(
    registry: &Pool,
    secrets: &super::TenantSecrets,
    new: &NewTenant,
) -> Result<(), TenancyError> {
    let Some(rule) = crate::sql::schema_alias::schema_alias_rule() else {
        return Ok(());
    };
    let names = crate::sql::schema_alias::names_for_tenant(&new.own);
    let wants = if names.is_mapped() {
        wanted(&rule, &names, &new.own, new.claim_own)?.0
    } else if new.claim_own {
        // Off the pattern it gets no siblings, but its name may be another's sibling.
        vec![Want {
            logical: None,
            physical: new.own.clone(),
        }]
    } else {
        Vec::new()
    };
    if wants.is_empty() {
        return Ok(());
    }
    let taken = Taken::build(registry, secrets).await?;
    let scope = Scope::of(registry);
    for w in &wants {
        taken.check(&w.physical)?;
        taken.check_new(scope, new.place.as_str(), &w.physical)?;
    }
    let mut claims: Vec<TenantSibling> = TenantSibling::objects().fetch(registry).await?;
    at_registry(registry, &mut claims);
    if let Some(h) = claims.iter().find(|h| {
        h.org_slug != new.slug
            && scope.key(&h.place) == scope.key(new.place.as_str())
            && wants.iter().any(|w| w.physical == h.physical)
    }) {
        return Err(taken_by_other(h.physical.clone(), &h.org_slug).into());
    }
    if new.schema_mode {
        for w in wants.iter().filter(|w| w.logical.is_some()) {
            if super::org_host::schema_claimed(registry, &w.physical, None).await? {
                return Err(SchemaAliasError::Collision {
                    name: w.physical.clone(),
                    with: "another tenant's schema".to_owned(),
                }
                .into());
            }
        }
    }
    if new.claim_own {
        refuse_unclaimed_names(registry, secrets, &rule, &claims, scope, new, &wants).await?;
    }
    Ok(())
}

/// Refuse a name of `new` that an existing tenant owns but has not claimed
/// yet (its run claims it later): `new`'s own name as one of its rendered
/// siblings, or a sibling of `new` as its own database (off the pattern,
/// it never claims one), which `new`'s first run would adopt. A row that
/// cannot be read is [`Taken::check_new`]'s.
async fn refuse_unclaimed_names(
    registry: &Pool,
    secrets: &super::TenantSecrets,
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    claims: &[TenantSibling],
    scope: Scope,
    new: &NewTenant,
    wants: &[Want],
) -> Result<(), TenancyError> {
    use super::secrets::SecretsResolver as _;
    let registry_place = ServerPlace::of_pool(registry);
    let (orgs, _) = Org::fetch_reporting(Org::objects(), registry).await?;
    for org in orgs {
        let claimed = |l: &str| {
            claims
                .iter()
                .any(|c| c.org_slug == org.slug && c.logical.as_deref() == Some(l))
        };
        if org.slug == new.slug || !separate(&org) || rule.per_tenant().all(claimed) {
            continue;
        }
        let target = if org.storage_mode == StorageMode::Schema {
            registry_place
                .clone()
                .map(|p| (p, org.effective_schema().to_owned()))
        } else {
            let Some(reference) = org.database_url.as_deref() else {
                continue;
            };
            match secrets.resolve(reference).await {
                Ok(url) => ServerPlace::of_url(&url).zip(super::db_identity::url_database(&url)),
                Err(e) => {
                    tracing::warn!(target: "rustango::tenancy", tenant = %org.slug, error = %e,
                        "schema aliases: tenant URL unreadable; its siblings were not checked");
                    None
                }
            }
        };
        let Some((place, own)) = target else {
            continue;
        };
        if scope.key(place.as_str()) != scope.key(new.place.as_str()) {
            continue;
        }
        if rule.rendered_siblings(&own).contains(&new.own) {
            return Err(taken_by_other(new.own.clone(), &org.slug).into());
        }
        if wants
            .iter()
            .any(|w| w.logical.is_some() && w.physical == own)
        {
            return Err(taken_by_other(own, &org.slug).into());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- purge

/// The siblings a purge of one tenant drops: its claims, plus the names
/// the rule gives it that it has not claimed yet, claimed first.
#[derive(Debug, Default)]
pub(crate) struct PurgeSiblings {
    drop: Vec<SiblingName>,
    claim: Vec<TenantSibling>,
}

impl PurgeSiblings {
    /// What the purge drops, once [`Self::claim`] succeeds.
    pub(crate) fn names(&self) -> &[SiblingName] {
        &self.drop
    }

    /// Claim the names not claimed yet: a name another tenant holds is
    /// refused by the unique index, before anything is dropped.
    ///
    /// # Errors
    /// [`SchemaAliasError::Collision`], driver errors.
    pub(crate) async fn claim(self, registry: &Pool) -> Result<Vec<SiblingName>, TenancyError> {
        claim(registry, self.claim).await?;
        Ok(self.drop)
    }
}

/// What a purge of `org` drops: the siblings it claimed at its place,
/// never a shared or registry name. A name the rule renders and `org`
/// has not claimed is claimed as a run would before it is dropped; one
/// claimed as another name means the rule changed: refused.
///
/// Postgres database tenants keep their siblings inside the database the
/// purge drops: nothing here.
///
/// # Errors
/// [`SchemaAliasError::RuleChanged`], [`SchemaAliasError::Collision`], an
/// unreadable tenant URL, driver errors.
pub(crate) async fn for_purge<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
) -> Result<PurgeSiblings, TenancyError> {
    if !separate(org) {
        return Ok(PurgeSiblings::default());
    }
    let mut claims: Vec<TenantSibling> = TenantSibling::objects()
        .where_(TenantSibling::org_slug.eq(org.slug.clone()))
        .fetch(registry)
        .await?;
    let rule = crate::sql::schema_alias::schema_alias_rule();
    if rule.is_none() && claims.iter().all(|c| c.logical.is_none()) {
        return Ok(PurgeSiblings::default());
    }
    let registry_place = ServerPlace::of_pool(registry);
    let Some(target) = claim_target(pools, org, registry_place.as_ref()).await? else {
        return Ok(PurgeSiblings::default());
    };
    let (place, own) = (&target.place, &target.own);
    settle(registry, org, place, target.reach(), &mut claims).await?;
    let mut new = Vec::new();
    if let Some(rule) = rule {
        let names = crate::sql::schema_alias::names_for_tenant(own);
        if names.is_mapped() {
            let (wants, _) = wanted(&rule, &names, own, target.claim_own)?;
            let mine: Vec<&TenantSibling> = claims.iter().collect();
            new = unclaimed(place, &wants, &mine)?
                .into_iter()
                .filter(|w| w.logical.is_some())
                .map(|w| claim_row(org, place, w))
                .collect();
        }
    }
    let taken = Taken::build(registry, pools.secrets()).await?;
    for c in &new {
        taken.check_new(Scope::of(registry), &c.place, &c.physical)?;
    }
    let mut drop = Vec::new();
    for c in claims.iter().chain(&new).filter(|c| c.logical.is_some()) {
        if c.place != place.as_str() {
            return Err(SchemaAliasError::RuleChanged {
                logical: c.logical.clone().unwrap_or_default(),
                claimed: format!("{} on {}", c.physical, c.place),
                now: format!("{} on {}", c.physical, place.as_str()),
            }
            .into());
        }
        // A shared or registry name is never dropped, whatever a claim says.
        taken.check(&c.physical)?;
        drop.push(SiblingName::new(&c.physical)?);
    }
    drop.sort();
    drop.dedup();
    Ok(PurgeSiblings { drop, claim: new })
}

#[cfg(test)]
#[path = "siblings_tests.rs"]
mod tests;
