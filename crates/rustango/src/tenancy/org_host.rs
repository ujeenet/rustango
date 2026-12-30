//! Additional hostnames a tenant answers on.
//!
//! [`Org::host_pattern`](crate::core::tenant::Org) holds the tenant's base host, the
//! one `create-tenant` writes. This table holds the extra hosts added
//! later, so one tenant can serve several domains.
//!
//! The base host is deliberately not a row here. If it were, only a
//! runtime check would stop a `DELETE ... WHERE org_id = ?` from
//! leaving a tenant with no host at all. Keeping it on `Org` means
//! there is no row to delete. Listing joins the two and marks which is
//! which, so callers still see one list.

use serde::Serialize;

/// One extra hostname bound to a tenant.
#[derive(crate::Model, Debug, Clone, Serialize)]
#[rustango(
    table = "rustango_org_hosts",
    app = "tenancy",
    access = "open",
    scope = "registry",
    display = "hostname",
    admin(
        list_display = "hostname, org_id, enabled, created_at",
        ordering = "hostname",
    )
)]
#[non_exhaustive]
pub struct OrgHost {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    #[rustango(fk = "rustango_orgs", on = "id", index)]
    #[rustango(help_text = "The tenant this hostname routes to.")]
    #[rustango(verbose_name = "Tenant")]
    pub org_id: i64,

    /// The `Host` header to match, lowercased, no port and no scheme.
    ///
    /// Unique across the whole registry, not per-org: a hostname resolves
    /// to exactly one tenant, and letting two orgs claim one host would
    /// make routing depend on row order.
    #[rustango(max_length = 255, unique, index)]
    #[rustango(
        help_text = "A `Host` header to match, e.g. `shop.acme.com`: lowercase, no `https://`, no port. Unique across all tenants, so one hostname always reaches one tenant."
    )]
    #[rustango(verbose_name = "Hostname")]
    pub hostname: String,

    /// Lets an operator park a host without serving it — useful while DNS
    /// propagates, or to retire a domain without losing the record.
    #[rustango(
        help_text = "Off: the hostname is kept but not served, e.g. while DNS propagates or to retire a domain."
    )]
    #[rustango(verbose_name = "Enabled")]
    pub enabled: bool,

    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the row was created. Set by the database.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}

impl OrgHost {
    /// An unsaved, enabled `hostname` for the tenant with id `org_id`.
    #[must_use]
    pub fn new(org_id: i64, hostname: impl Into<String>) -> Self {
        Self {
            id: Auto::Unset,
            org_id,
            hostname: hostname.into(),
            enabled: true,
            created_at: Auto::Unset,
        }
    }
}

/// A hostname a tenant answers on, from either source.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct TenantHost {
    pub hostname: String,
    /// True for `Org.host_pattern`. The caller uses this to refuse a
    /// remove, and the UI to explain why the row has no delete button.
    pub is_base: bool,
    pub enabled: bool,
    /// `None` for the base host — it has no row of its own.
    pub id: Option<i64>,
}

/// Why a host could not be registered.
#[derive(Debug)]
#[non_exhaustive]
pub enum HostError {
    /// Empty, or carrying a scheme, port, path or uppercase.
    Invalid(String),
    /// Already claimed — by this tenant or another one.
    Taken(String),
    /// Removing the base host, which this table cannot represent.
    IsBaseHost(String),
    /// The apex: the operator console and path-prefix tenants live there.
    IsApex(String),
    /// The central SSO host (`[tenancy] sso_central_host`).
    IsCentralSso(String),
    /// No tenant by that slug. Separate from [`Self::NotFound`], which
    /// is about a hostname, so a mistyped slug says so.
    NoSuchOrg(String),
    /// No such hostname on a tenant that does exist.
    NotFound,
    Driver(ExecError),
}
crate::sql::retry_error!(HostError, [Driver]);

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(h) => write!(f, "`{h}` is not a bare hostname"),
            Self::Taken(h) => write!(f, "`{h}` is already registered"),
            Self::IsBaseHost(h) => {
                write!(f, "`{h}` is this tenant's base host and cannot be removed")
            }
            Self::IsApex(h) => write!(f, "`{h}` is the apex and cannot be a tenant host"),
            Self::IsCentralSso(h) => {
                write!(
                    f,
                    "`{h}` is the central SSO host and cannot be a tenant host"
                )
            }
            Self::NoSuchOrg(s) => write!(f, "no tenant named `{s}`"),
            Self::NotFound => write!(f, "no such host"),
            Self::Driver(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<ExecError> for HostError {
    fn from(e: ExecError) -> Self {
        Self::Driver(e)
    }
}

/// Normalize and validate a hostname.
///
/// Anything that is not a bare host is rejected, not repaired. The
/// value is compared byte for byte with the `Host` header, so a stored
/// `https://x.com/` would never match and would look like a routing
/// bug instead of bad input.
///
/// # Errors
/// [`HostError::Invalid`] when the value is empty, over-long, or carries a
/// scheme / port / path / whitespace.
pub fn normalize_hostname(raw: &str) -> Result<String, HostError> {
    let h = raw.trim().to_ascii_lowercase();
    let bad = h.is_empty()
        || h.len() > 255
        || h.contains("://")
        || h.contains('/')
        || h.contains(':')
        || h.contains(char::is_whitespace)
        || h.starts_with('.')
        || h.ends_with('.')
        || !h
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if bad {
        return Err(HostError::Invalid(raw.to_owned()));
    }
    Ok(h)
}

use crate::core::tenant::Org;
use crate::core::Column as _;
use crate::sql::{Auto, ExecError, FetcherPool as _, Pool, PoolTx};

/// Every hostname `org_slug` answers on — base first, then extras.
///
/// # Errors
/// Driver / query failures.
pub async fn list_for_org(registry: &Pool, org_slug: &str) -> Result<Vec<TenantHost>, HostError> {
    let Some(org) = Org::by_slug(registry, org_slug).await? else {
        return Err(HostError::NoSuchOrg(org_slug.to_owned()));
    };
    let org_id = org.id.require()?;
    let mut out = Vec::new();
    if let Some(base) = org.host_pattern.as_deref().filter(|h| !h.trim().is_empty()) {
        out.push(TenantHost {
            hostname: base.to_owned(),
            is_base: true,
            enabled: true,
            id: None,
        });
    }
    let extras: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::org_id.eq(org_id))
        .order_by(&[("hostname", false)])
        .fetch(registry)
        .await?;
    out.extend(extras.into_iter().map(|h| TenantHost {
        hostname: h.hostname,
        is_base: false,
        enabled: h.enabled,
        id: h.id.get().copied(),
    }));
    Ok(out)
}

pub(crate) fn is_apex(host: &str, apex: &str) -> bool {
    host.eq_ignore_ascii_case(apex.strip_suffix('.').unwrap_or(apex))
}

/// Bind an extra `hostname` to `org_slug`. `apex` is the server's apex host.
///
/// # Errors
/// [`HostError::Invalid`] for a malformed host, [`HostError::IsApex`] for
/// the apex, [`HostError::Taken`] when any tenant already claims it
/// (including as its base host), or [`HostError::NoSuchOrg`] for an unknown org.
pub async fn add_host(
    registry: &Pool,
    org_slug: &str,
    hostname: &str,
    apex: &str,
) -> Result<OrgHost, HostError> {
    let host = normalize_hostname(hostname)?;
    if is_apex(&host, apex) {
        return Err(HostError::IsApex(host));
    }
    super::provision::validate_host_pattern(&host)
        .map_err(|_| HostError::Invalid(hostname.to_owned()))?;
    let Some(org) = Org::by_slug(registry, org_slug).await? else {
        return Err(HostError::NoSuchOrg(org_slug.to_owned()));
    };
    let org_id = org.id.require()?;
    let Claimed { tx, row } = claim_extra_host(registry, &host, org_id).await?;
    tx.commit().await.map_err(ExecError::from)?;
    super::invalidate_host_cache();
    Ok(row)
}

/// Is `host` some tenant's base host or extra host, other than
/// `except_org`'s own? Every path that writes a host asks this, since
/// a host two tenants claim routes by row order.
///
/// # Errors
/// Driver / query failures.
pub(crate) async fn host_claimed(
    registry: &Pool,
    host: &str,
    except_org: Option<i64>,
) -> Result<bool, ExecError> {
    // The unique index on `rustango_org_hosts` cannot see
    // `rustango_orgs.host_pattern`, so both tables are checked.
    // `iexact`: a row stored before hosts were lowercased still clashes,
    // and only MySQL's collation would catch it with `=`.
    let base: Vec<Org> = Org::objects()
        .where_(Org::host_pattern.iexact(host))
        .fetch(registry)
        .await?;
    if other_org(&base, except_org) {
        return Ok(true);
    }
    let extra: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::hostname.iexact(host))
        .fetch(registry)
        .await?;
    Ok(extra
        .iter()
        .any(|h| except_org.is_none() || Some(h.org_id) != except_org))
}

/// Whose base routing values a [`claim_routing`] takes: they clash only
/// with another tenant's.
pub(crate) enum Claimant<'a> {
    /// An existing tenant.
    Base(i64),
    /// A tenant inserted in the claim's transaction.
    NewOrg(&'a mut Org),
}

/// A held extra-host claim: commit `tx`; `row` is the new host.
struct Claimed {
    tx: PoolTx<'static>,
    row: OrgHost,
}

/// Claim `host` as an extra host of `org_id` in a transaction this opens,
/// so nothing reads before it.
///
/// The claim is the hostname's `rustango_org_hosts` row: its unique index
/// makes a concurrent claim wait for the transaction, then fail. MySQL
/// breaks two claims of a free host with a deadlock; the loser retries
/// once and then sees the winner's row.
///
/// # Errors
/// [`HostError::Taken`] when any tenant has it, or a driver failure.
async fn claim_extra_host(registry: &Pool, host: &str, org_id: i64) -> Result<Claimed, HostError> {
    match claim_extra_host_once(registry, host, org_id).await {
        Err(HostError::Driver(e)) if e.is_deadlock() => {
            claim_extra_host_once(registry, host, org_id).await
        }
        r => r,
    }
}

async fn claim_extra_host_once(
    registry: &Pool,
    host: &str,
    org_id: i64,
) -> Result<Claimed, HostError> {
    let key = ClaimKey::Host(host.to_owned());
    // A routing claim commits on its own, never with a caller's block.
    let mut tx = crate::sql::own_claim_transaction(registry).await?;
    let (row, _) = lock_key(&mut tx, &key, org_id, false)
        .await
        .map_err(ClaimError::into_host)?;
    if held_elsewhere(&mut tx, &key, row.id.get().copied(), None).await? {
        return Err(HostError::Taken(host.to_owned()));
    }
    Ok(Claimed { tx, row })
}

/// A routing value only one tenant may hold.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ClaimKey {
    /// A normalized hostname.
    Host(String),
    /// A validated path prefix, `/segment`.
    PathPrefix(String),
    Port(i32),
}

impl ClaimKey {
    /// Its lock row's `hostname`: no hostname holds `/` or `:`, so a
    /// prefix or port lock never meets a real host.
    fn lock_name(&self) -> String {
        match self {
            Self::Host(h) => h.clone(),
            Self::PathPrefix(p) => p.to_ascii_lowercase(),
            Self::Port(n) => format!(":{n}"),
        }
    }
}

impl std::fmt::Display for ClaimKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host(h) => write!(f, "host `{h}`"),
            Self::PathPrefix(p) => write!(f, "path prefix `{p}`"),
            Self::Port(n) => write!(f, "port {n}"),
        }
    }
}

/// Why a routing claim failed.
#[derive(Debug)]
pub(crate) enum ClaimError {
    Taken(ClaimKey),
    /// The central SSO host, which no tenant may hold.
    #[cfg_attr(not(feature = "sso"), allow(dead_code))]
    Reserved(ClaimKey),
    /// The write activates a tenant whose create did not finish.
    #[cfg(feature = "admin")]
    HalfMade(String),
    Driver(ExecError),
}

impl From<ExecError> for ClaimError {
    fn from(e: ExecError) -> Self {
        Self::Driver(e)
    }
}

impl ClaimError {
    /// MySQL broke a tie between two claims; the caller may retry once.
    pub(crate) fn is_deadlock(&self) -> bool {
        matches!(self, Self::Driver(e) if e.is_deadlock())
    }

    fn into_host(self) -> HostError {
        match self {
            Self::Taken(k) => HostError::Taken(k.lock_name()),
            Self::Reserved(k) => HostError::IsCentralSso(k.lock_name()),
            #[cfg(feature = "admin")]
            Self::HalfMade(_) => unreachable!("a host claim activates no tenant"),
            Self::Driver(e) => HostError::Driver(e),
        }
    }

    /// As the tenant-edit and provisioning paths report it.
    pub(crate) fn into_tenancy(self) -> super::TenancyError {
        match self {
            Self::Taken(k) => {
                super::TenancyError::Validation(format!("{k} is already used by another tenant"))
            }
            Self::Reserved(k) => {
                super::TenancyError::Validation(format!("{k} is the central SSO host"))
            }
            #[cfg(feature = "admin")]
            Self::HalfMade(why) => super::TenancyError::Validation(why),
            Self::Driver(e) => super::TenancyError::Exec(e),
        }
    }
}

impl Claimant<'_> {
    /// The tenant's id, inserting a new tenant first.
    async fn begin(&mut self, tx: &mut PoolTx<'_>) -> Result<i64, ExecError> {
        Ok(match self {
            Self::Base(id) => *id,
            Self::NewOrg(org) => {
                // A retry re-inserts: the deadlock rolled the first INSERT back.
                org.id = Auto::Unset;
                org.insert_tx(tx).await?;
                org.id.require()?
            }
        })
    }
}

/// Claim a tenant's base host, path prefix and port at once, in a
/// transaction this opens; commit it after the write it guards. Retried
/// once on a MySQL deadlock, as [`claim_extra_host`].
///
/// # Errors
/// [`ClaimError::Taken`] for the first value another tenant holds.
pub(crate) async fn claim_routing(
    registry: &Pool,
    keys: &[ClaimKey],
    mut claimant: Claimant<'_>,
) -> Result<PoolTx<'static>, ClaimError> {
    match claim_routing_once(registry, keys, &mut claimant).await {
        Err(ClaimError::Driver(e)) if e.is_deadlock() => {
            claim_routing_once(registry, keys, &mut claimant).await
        }
        r => r,
    }
}

async fn claim_routing_once(
    registry: &Pool,
    keys: &[ClaimKey],
    claimant: &mut Claimant<'_>,
) -> Result<PoolTx<'static>, ClaimError> {
    claim_routing_holding_once(registry, keys, &[], claimant).await
}

/// [`claim_routing`] that also takes the lock rows of `held` hosts, which
/// a later write in the same transaction checks itself.
#[cfg(feature = "admin")]
async fn claim_routing_holding(
    registry: &Pool,
    keys: &[ClaimKey],
    held: &[ClaimKey],
    mut claimant: Claimant<'_>,
) -> Result<PoolTx<'static>, ClaimError> {
    match claim_routing_holding_once(registry, keys, held, &mut claimant).await {
        Err(ClaimError::Driver(e)) if e.is_deadlock() => {
            claim_routing_holding_once(registry, keys, held, &mut claimant).await
        }
        r => r,
    }
}

async fn claim_routing_holding_once(
    registry: &Pool,
    keys: &[ClaimKey],
    held: &[ClaimKey],
    claimant: &mut Claimant<'_>,
) -> Result<PoolTx<'static>, ClaimError> {
    // A routing claim commits on its own, never with a caller's block.
    let mut tx = crate::sql::own_claim_transaction(registry).await?;
    let org_id = claimant.begin(&mut tx).await?;
    lock_and_claim(&mut tx, keys, held, org_id).await?;
    Ok(tx)
}

/// [`claim_routing`] for `org_id`'s base values, inside `tx`. No plain
/// read may run in `tx` before it: MySQL's snapshot must start after the locks.
///
/// # Errors
/// As [`claim_routing`]; not retried.
pub(crate) async fn claim_routing_tx(
    tx: &mut PoolTx<'_>,
    keys: &[ClaimKey],
    org_id: i64,
) -> Result<(), ClaimError> {
    lock_and_claim(tx, keys, &[], org_id).await
}

/// Lock `keys` and `held`, then check `keys` only. The lock rows go first:
/// MySQL's snapshot must start after a racing claimer commits, not before.
async fn lock_and_claim(
    tx: &mut PoolTx<'_>,
    keys: &[ClaimKey],
    held: &[ClaimKey],
    org_id: i64,
) -> Result<(), ClaimError> {
    // `true` = claimed; a held key that is also claimed is claimed.
    let mut all: Vec<(ClaimKey, bool)> = keys.iter().map(|k| (k.clone(), true)).collect();
    all.extend(held.iter().map(|k| (k.clone(), false)));
    // One order for every claimant, so two cannot wait on each other.
    all.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    all.dedup_by(|b, a| a.0 == b.0);
    let mut locked = Vec::with_capacity(all.len());
    for (key, claimed) in &all {
        locked.push(if *claimed {
            lock_key(tx, key, org_id, true).await?
        } else {
            hold_key(tx, key, org_id).await?
        });
    }
    for ((key, claimed), (row, _)) in all.iter().zip(&locked) {
        if *claimed && held_elsewhere(tx, key, row.id.get().copied(), Some(org_id)).await? {
            return Err(ClaimError::Taken(key.clone()));
        }
    }
    for (row, inserted) in locked {
        if inserted {
            row.delete_tx(tx).await?;
        }
    }
    Ok(())
}

/// Take `key`'s lock row without judging it: an existing row is only
/// locked, and the write that follows checks it. `(row, inserted)`.
async fn hold_key(
    tx: &mut PoolTx<'_>,
    key: &ClaimKey,
    org_id: i64,
) -> Result<(OrgHost, bool), ClaimError> {
    match locked_row(tx, key).await? {
        Some(row) => Ok((row, false)),
        None => Ok((insert_lock_row(tx, key, org_id).await?, true)),
    }
}

/// Take `key`'s lock row in `tx`: a waiting writer of the same row
/// blocks here until it commits. `(row, inserted)`.
async fn lock_key(
    tx: &mut PoolTx<'_>,
    key: &ClaimKey,
    org_id: i64,
    base: bool,
) -> Result<(OrgHost, bool), ClaimError> {
    // Every host claim passes here: no tenant may route the central SSO host.
    #[cfg(feature = "sso")]
    if let ClaimKey::Host(h) = key {
        if super::sso_central::is_central_host(h) {
            return Err(ClaimError::Reserved(key.clone()));
        }
    }
    match locked_row(tx, key).await? {
        // Promoting the tenant's own extra host: that row is the claim.
        Some(own) if base && own.org_id == org_id && matches!(key, ClaimKey::Host(_)) => {
            Ok((own, false))
        }
        Some(_) => Err(ClaimError::Taken(key.clone())),
        None => Ok((insert_lock_row(tx, key, org_id).await?, true)),
    }
}

/// `key`'s row, by a locking read: waits for a writer holding the row,
/// takes no snapshot.
async fn locked_row(tx: &mut PoolTx<'_>, key: &ClaimKey) -> Result<Option<OrgHost>, ExecError> {
    use crate::sql::FetcherTx as _;
    let held: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::hostname.eq(key.lock_name()))
        .select_for_update()
        .silent_on_sqlite()
        .fetch_tx(tx)
        .await?;
    Ok(held.into_iter().next())
}

/// Insert `key`'s lock row; a racing insert's commit means it is taken.
async fn insert_lock_row(
    tx: &mut PoolTx<'_>,
    key: &ClaimKey,
    org_id: i64,
) -> Result<OrgHost, ClaimError> {
    let mut row = OrgHost {
        id: Auto::Unset,
        org_id,
        hostname: key.lock_name(),
        enabled: true,
        created_at: Auto::Unset,
    };
    match row.insert_tx(tx).await {
        Err(e) if e.is_unique_violation() => Err(ClaimError::Taken(key.clone())),
        r => r.map(|_| row).map_err(Into::into),
    }
}

/// Does a tenant other than `except` hold `key`? Plain reads, so MySQL's
/// snapshot starts after the lock. `iexact`, as [`host_claimed`]: a row
/// stored before lowercasing clashes too. `own_row` is the claim's lock row.
async fn held_elsewhere(
    tx: &mut PoolTx<'_>,
    key: &ClaimKey,
    own_row: Option<i64>,
    except: Option<i64>,
) -> Result<bool, ExecError> {
    use crate::sql::FetcherTx as _;
    let filter = match key {
        ClaimKey::Host(h) => Org::host_pattern.iexact(h.clone()),
        ClaimKey::PathPrefix(p) => Org::path_prefix.iexact(p.clone()),
        ClaimKey::Port(n) => Org::port.eq(Some(*n)),
    };
    let orgs: Vec<Org> = Org::objects().where_(filter).fetch_tx(tx).await?;
    if other_org(&orgs, except) {
        return Ok(true);
    }
    let ClaimKey::Host(h) = key else {
        return Ok(false);
    };
    let extra: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::hostname.iexact(h.clone()))
        .fetch_tx(tx)
        .await?;
    Ok(extra
        .iter()
        .any(|r| r.id.get().copied() != own_row && except != Some(r.org_id)))
}

/// Insert a new `org`, claiming its host, path prefix and port and linking
/// the run that makes it in the same transaction.
///
/// # Errors
/// The first value another tenant holds, or a write's driver failure.
/// Returns the new row's id.
pub(crate) async fn insert_org(
    registry: &Pool,
    org: &mut Org,
    run_id: Option<i64>,
) -> Result<i64, super::TenancyError> {
    let keys = routing_keys(org);
    let claimed = claim_routing(registry, &keys, Claimant::NewOrg(org)).await;
    let mut tx = match claimed {
        Ok(tx) => tx,
        // A racing create's row: the slug, or the host made from it.
        Err(e) => {
            return Err(
                super::provision::slug_or(registry, &org.slug, ClaimError::into_tenancy(e)).await,
            )
        }
    };
    let id = org.id.require()?;
    if let Some(run_id) = run_id {
        super::provision_store::attach_org_tx(&mut tx, run_id, id).await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// The routing values `org` holds alone.
pub(crate) fn routing_keys(org: &Org) -> Vec<ClaimKey> {
    let host = org.host_pattern.clone().map(ClaimKey::Host);
    let prefix = org.path_prefix.clone().map(ClaimKey::PathPrefix);
    let port = org.port.map(ClaimKey::Port);
    [host, prefix, port].into_iter().flatten().collect()
}

/// Is `prefix` another tenant's path prefix? Two would route by row order.
///
/// # Errors
/// Driver / query failures.
pub(crate) async fn prefix_claimed(
    registry: &Pool,
    prefix: &str,
    except_org: Option<i64>,
) -> Result<bool, ExecError> {
    let rows: Vec<Org> = Org::objects()
        .where_(Org::path_prefix.iexact(prefix))
        .fetch(registry)
        .await?;
    Ok(other_org(&rows, except_org))
}

/// Is `port` another tenant's listener port?
///
/// # Errors
/// Driver / query failures.
pub(crate) async fn port_claimed(
    registry: &Pool,
    port: i32,
    except_org: Option<i64>,
) -> Result<bool, ExecError> {
    let rows: Vec<Org> = Org::objects()
        .where_(Org::port.eq(Some(port)))
        .fetch(registry)
        .await?;
    Ok(other_org(&rows, except_org))
}

/// Does another schema-mode tenant live in `schema`, by name or slug default?
/// A purge drops the schema, so two tenants must never share one.
///
/// # Errors
/// Driver / query failures.
pub(crate) async fn schema_claimed(
    registry: &Pool,
    schema: &str,
    except_org: Option<i64>,
) -> Result<bool, ExecError> {
    let matching = Org::objects().where_(
        Org::schema_name
            .eq(Some(schema.to_owned()))
            .or(Org::slug.eq(schema.to_owned())),
    );
    let (mut rows, bad) = Org::fetch_reporting(matching, registry).await?;
    // Its mode is unknown, so it may own the schema: refuse rather than share.
    if bad.iter().any(|b| except_org != Some(b.id)) {
        return Ok(true);
    }
    // Exact, and through the one rule: MySQL's `=` ignores case.
    rows.retain(|o| {
        o.storage_mode == crate::core::tenant::StorageMode::Schema && o.effective_schema() == schema
    });
    Ok(other_org(&rows, except_org))
}

fn other_org(rows: &[Org], except_org: Option<i64>) -> bool {
    rows.iter()
        .any(|o| except_org.is_none() || o.id.get().copied() != except_org)
}

/// Unbind an extra hostname.
///
/// Refuses the base host: it lives on the org, not here, so there is
/// nothing to delete — and a tenant with no host is unreachable.
///
/// # Errors
/// [`HostError::IsBaseHost`] for the base host, [`HostError::NotFound`]
/// when no extra row matches.
pub async fn remove_host(registry: &Pool, org_slug: &str, hostname: &str) -> Result<(), HostError> {
    let host = normalize_hostname(hostname)?;
    let Some(org) = Org::by_slug(registry, org_slug).await? else {
        return Err(HostError::NoSuchOrg(org_slug.to_owned()));
    };
    if org.host_pattern.as_deref() == Some(host.as_str()) {
        return Err(HostError::IsBaseHost(host));
    }
    let org_id = org.id.require()?;
    // Scoped to the org on purpose: one tenant must not be able to unbind
    // another's host by guessing the name.
    let Some(row) = OrgHost::objects()
        .where_(OrgHost::hostname.eq(host))
        .where_(OrgHost::org_id.eq(org_id))
        .first(registry)
        .await?
    else {
        return Err(HostError::NotFound);
    };
    row.delete(registry).await?;
    super::invalidate_host_cache();
    Ok(())
}

/// Enable or disable an extra host without unbinding it.
///
/// # Errors
/// [`HostError::IsBaseHost`], [`HostError::NotFound`], or a driver failure.
pub async fn set_host_enabled(
    registry: &Pool,
    org_slug: &str,
    hostname: &str,
    enabled: bool,
) -> Result<(), HostError> {
    let host = normalize_hostname(hostname)?;
    let Some(org) = Org::by_slug(registry, org_slug).await? else {
        return Err(HostError::NoSuchOrg(org_slug.to_owned()));
    };
    if org.host_pattern.as_deref() == Some(host.as_str()) {
        return Err(HostError::IsBaseHost(host));
    }
    let org_id = org.id.require()?;
    let Some(mut row) = OrgHost::objects()
        .where_(OrgHost::hostname.eq(host))
        .where_(OrgHost::org_id.eq(org_id))
        .first(registry)
        .await?
    else {
        return Err(HostError::NotFound);
    };
    row.enabled = enabled;
    row.save(registry).await?;
    super::invalidate_host_cache();
    Ok(())
}

/// A cheap fingerprint of the host table, used to spot a change made by
/// **another process**.
///
/// `invalidate_host_cache` clears only the pod that called it. Behind a
/// load balancer the other pods would serve a stale answer until their
/// TTL ran out. Each pod re-reads this fingerprint and drops its cache
/// when the value moves.
///
/// The terms are `(count, enabled, enabled_id_sum, max_id)`, which need
/// no clock and no new column. They cover every mutation here:
///
/// | mutation             | what moves                  |
/// |----------------------|-----------------------------|
/// | [`add_host`]         | `count`, `max_id`           |
/// | [`remove_host`]      | `count`                     |
/// | [`set_host_enabled`] | `enabled`, `enabled_id_sum` |
///
/// `max(updated_at)` would be the obvious choice and is wrong twice
/// over. It is not monotonic across pods, because `auto_now` takes the
/// database clock on INSERT but the writer's clock on UPDATE, so a pod
/// with a slow clock can write a timestamp below the current max. It
/// also needs a new `NOT NULL` column, which SQLite refuses to add to a
/// populated table.
///
/// `enabled_id_sum` is there because a plain enabled count cancels out:
/// disable one host and enable another in the same interval and the
/// count returns to where it started. Summing the ids of enabled rows
/// says *which* rows are on. `SUM` is cast to `bigint`, so it decodes
/// as `i64` on all three backends.
///
/// Two id sets with equal sums, swapped in one interval, still collide;
/// the 30s `HOST_CACHE` TTL catches that, so the cost is slower
/// convergence, never permanent staleness.
///
/// **If you add a mutation** that edits a row in place without changing
/// the row count or the enabled set — renaming a hostname, say — add a
/// term here too, or other pods will miss the change.
///
/// # Errors
/// Driver / query failures.
pub async fn generation(registry: &Pool) -> Result<Generation, HostError> {
    use crate::core::aggregates::{count_all, max, sum};
    use crate::core::{AggregateQuery, Model as _, WhereExpr};
    use crate::sql::fetch_aggregate_pool;

    // One round trip, four scalars, no rows decoded.
    let q = AggregateQuery {
        model: OrgHost::SCHEMA,
        joins: Vec::new(),
        where_clause: WhereExpr::And(Vec::new()),
        group_by: Vec::new(),
        group_by_exprs: Vec::new(),
        aggregates: vec![
            ("n".into(), count_all().into()),
            (
                "n_on".into(),
                count_all().filter(OrgHost::enabled.eq(true)).into(),
            ),
            ("max_id".into(), max("id").into()),
            (
                "on_id_sum".into(),
                sum("id").filter(OrgHost::enabled.eq(true)).into(),
            ),
        ],
        aliases: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source: None,
    };
    // `MAX` and `SUM` are NULL on an empty table, so decode as `Option`
    // and fold to 0. An empty registry gets a stable fingerprint.
    let rows: Vec<(Option<i64>, Option<i64>, Option<i64>, Option<i64>)> =
        fetch_aggregate_pool(&q, registry).await?;
    let (n, n_on, max_id, on_id_sum) = rows.into_iter().next().unwrap_or((None, None, None, None));
    Ok(Generation {
        count: n.unwrap_or(0),
        enabled: n_on.unwrap_or(0),
        max_id: max_id.unwrap_or(0),
        enabled_id_sum: on_id_sum.unwrap_or(0),
    })
}

/// The fingerprint [`generation`] returns. A named struct, not a tuple,
/// because four `i64`s in a row are easy to transpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Generation {
    /// Total rows. Moves on add and remove.
    pub count: i64,
    /// Rows with `enabled = true`. Moves on a toggle.
    pub enabled: i64,
    /// Largest row id. Catches an add plus a remove in one interval,
    /// which leaves `count` unchanged.
    pub max_id: i64,
    /// Sum of the enabled rows' ids. Says which rows are on, so
    /// swapping one for another still moves the fingerprint.
    pub enabled_id_sum: i64,
}

impl From<crate::sql::UnsavedRow> for HostError {
    fn from(e: crate::sql::UnsavedRow) -> Self {
        Self::Driver(e.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Admin writes drop the routing caches through the signals hook.
    #[test]
    fn admin_writes_reach_routing_written() {
        let hooks = inventory::iter::<crate::orm::signals::admin::AdminWriteHook>;
        assert_eq!(hooks.into_iter().count(), 1);
    }

    /// A write of `org_id` alone claims the stored host for the new tenant;
    /// one that changes nothing claims nothing.
    #[cfg(feature = "admin")]
    #[test]
    fn moving_a_host_to_another_tenant_claims_the_stored_name() {
        let before = serde_json::json!({"org_id": 1, "hostname": "shop.example.com"});
        let of = |org: i64| {
            let mut values = [("org_id", crate::core::SqlValue::I64(org))];
            AdminClaims::of("rustango_org_hosts", &mut values, Some(&before)).unwrap()
        };
        assert!(matches!(of(2), AdminClaims::HostAfter(h) if h == "shop.example.com"));
        assert!(matches!(of(1), AdminClaims::Nothing));
    }

    #[test]
    fn accepts_a_bare_hostname_and_lowercases_it() {
        assert_eq!(normalize_hostname("Example.COM").unwrap(), "example.com");
        assert_eq!(
            normalize_hostname("  a.b.example.com  ").unwrap(),
            "a.b.example.com"
        );
        assert_eq!(
            normalize_hostname("my-site.co.uk").unwrap(),
            "my-site.co.uk"
        );
        // A bare label is legal — `localhost`, or an internal name.
        assert_eq!(normalize_hostname("localhost").unwrap(), "localhost");
    }

    /// Each of these would insert happily and then never match the `Host`
    /// header, which reads as "the feature is broken" rather than "the
    /// input was wrong". Reject at the door instead.
    #[test]
    fn rejects_anything_that_is_not_a_bare_host() {
        for bad in [
            "",
            "   ",
            "https://example.com", // scheme
            "example.com/",        // path
            "example.com/blog",    // path
            "example.com:8080",    // port
            "exa mple.com",        // whitespace
            ".example.com",        // leading dot
            "example.com.",        // trailing dot
            "exam_ple.com",        // underscore is not a hostname char
            "exam?ple.com",
        ] {
            assert!(
                normalize_hostname(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_an_over_long_hostname() {
        assert!(normalize_hostname(&"a".repeat(256)).is_err());
        assert!(normalize_hostname(&"a".repeat(255)).is_ok());
    }

    #[test]
    fn base_host_is_flagged_so_callers_can_refuse_a_remove() {
        let base = TenantHost {
            hostname: "acme.example.com".into(),
            is_base: true,
            enabled: true,
            id: None,
        };
        // The base has no row id precisely because it has no row — that is
        // what makes it undeletable through this table.
        assert!(base.is_base);
        assert!(base.id.is_none());
    }
}

/// Drop the resolver caches after a generic admin or REST write to
/// `table`, so the next request sees the row the write committed.
pub(crate) fn routing_written(table: &str) {
    use crate::core::Model as _;
    if table == crate::core::tenant::Org::SCHEMA.table {
        super::invalidate_org_cache();
    } else if table == OrgHost::SCHEMA.table {
        super::invalidate_host_cache();
    }
}

inventory::submit! { crate::orm::signals::admin::AdminWriteHook(routing_written) }

/// Whether a write to `table` can claim a host, path prefix or port.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn is_claimed_table(table: &str) -> bool {
    use crate::core::Model as _;
    table == crate::core::tenant::Org::SCHEMA.table || table == OrgHost::SCHEMA.table
}

/// What the generic admin's write of a `rustango_orgs` or
/// `rustango_org_hosts` row claims, so it cannot take another tenant's
/// host, path prefix or link port.
#[cfg(feature = "admin")]
pub(crate) enum AdminClaims {
    /// Another table, or no routing value changed.
    Nothing,
    /// An edited tenant's new values, claimed before its UPDATE, and whether
    /// the edit switches it on or off.
    OrgBefore {
        keys: Vec<ClaimKey>,
        switch: Option<Switch>,
    },
    /// A new tenant's values, claimed once its INSERT gave it an id.
    OrgAfter(Vec<ClaimKey>),
    /// An extra host: its written row is the lock; checked after the write.
    HostAfter(String),
}

/// An edit of a tenant's `active`.
#[cfg(feature = "admin")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Switch {
    /// Refused after the UPDATE if the tenant's create did not finish.
    On,
    /// It was live, so an old failed run must not keep it off for good.
    Off,
}

#[cfg(feature = "admin")]
impl AdminClaims {
    /// Validate and normalize `values` as the console does, and say what
    /// to claim. `before` is the stored row on an edit.
    ///
    /// # Errors
    /// The validator's message, for the form.
    pub(crate) fn of(
        table: &str,
        values: &mut [(&'static str, crate::core::SqlValue)],
        before: Option<&serde_json::Value>,
    ) -> Result<Self, String> {
        use crate::core::SqlValue;
        use crate::tenancy::provision::{
            validate_host_pattern, validate_new_host, validate_new_path_prefix, validate_port,
        };
        let changed = |column: &str, now: &serde_json::Value| {
            before.is_none_or(|row| row.get(column).unwrap_or(&serde_json::Value::Null) != now)
        };
        let text = |v: &SqlValue| match v {
            SqlValue::String(s) if !s.trim().is_empty() => Some(s.clone()),
            _ => None,
        };
        if table == <crate::core::tenant::Org as crate::core::Model>::SCHEMA.table {
            let mut keys = Vec::new();
            for (column, value) in values.iter_mut() {
                let key = match *column {
                    "host_pattern" => text(value)
                        .map(|h| {
                            let mut h = validate_host_pattern(&h)?;
                            if changed(column, &serde_json::json!(h)) {
                                h = validate_new_host(&h)?;
                            }
                            Ok::<_, String>(ClaimKey::Host(h))
                        })
                        .transpose()?,
                    // A kept prefix passes: one set before a console route took it stays editable.
                    "path_prefix" => text(value)
                        .map(|p| {
                            let p = p.trim().to_owned();
                            if changed(column, &serde_json::json!(p)) {
                                validate_new_path_prefix(&p)?;
                            }
                            Ok::<_, String>(ClaimKey::PathPrefix(p))
                        })
                        .transpose()?,
                    "port" => match value {
                        SqlValue::I32(n) => {
                            validate_port(*n)?;
                            Some(ClaimKey::Port(*n))
                        }
                        _ => None,
                    },
                    _ => continue,
                };
                // Stored as claimed: a host matches the `Host` header byte for byte.
                *value = match &key {
                    Some(ClaimKey::Host(h) | ClaimKey::PathPrefix(h)) => {
                        SqlValue::String(h.clone())
                    }
                    Some(ClaimKey::Port(n)) => SqlValue::I32(*n),
                    None => SqlValue::Null,
                };
                let now = match &key {
                    Some(ClaimKey::Host(h) | ClaimKey::PathPrefix(h)) => serde_json::json!(h),
                    Some(ClaimKey::Port(n)) => serde_json::json!(n),
                    None => serde_json::Value::Null,
                };
                if let Some(key) = key.filter(|_| changed(column, &now)) {
                    keys.push(key);
                }
            }
            return Ok(match before {
                Some(row) => {
                    let was_live = row["active"] == true;
                    let switch = match written_active(values) {
                        Some(true) if !was_live => Some(Switch::On),
                        Some(false) if was_live => Some(Switch::Off),
                        _ => None,
                    };
                    Self::org_edit(keys, switch)
                }
                None if keys.is_empty() => Self::Nothing,
                None => Self::OrgAfter(keys),
            });
        }
        if table == <OrgHost as crate::core::Model>::SCHEMA.table {
            let mut host = None;
            let mut moved = false;
            for (column, value) in values.iter_mut() {
                match (*column, &*value) {
                    ("hostname", SqlValue::String(h)) => {
                        let h = normalize_hostname(h).map_err(|e| e.to_string())?;
                        moved |= changed(column, &serde_json::json!(h));
                        *value = SqlValue::String(h.clone());
                        host = Some(h);
                    }
                    ("org_id", SqlValue::I64(id)) => {
                        moved |= changed(column, &serde_json::json!(id))
                    }
                    _ => {}
                }
            }
            // A write of `org_id` alone moves the stored host.
            let host = host.or_else(|| Some(before?.get("hostname")?.as_str()?.to_owned()));
            return Ok(match host {
                Some(h) if moved => Self::HostAfter(h),
                _ => Self::Nothing,
            });
        }
        Ok(Self::Nothing)
    }

    /// [`Self::of`] for an edit without its stored row: every routing value
    /// sent is claimed, before the UPDATE. Whether the tenant was live is not
    /// known, so switching it off unlinks no run.
    ///
    /// # Errors
    /// As [`Self::of`].
    pub(crate) fn of_edit(
        table: &str,
        values: &mut [(&'static str, crate::core::SqlValue)],
    ) -> Result<Self, String> {
        if table != <crate::core::tenant::Org as crate::core::Model>::SCHEMA.table {
            return Self::of(table, values, None);
        }
        let keys = match Self::of(table, values, None)? {
            Self::OrgAfter(keys) => keys,
            _ => Vec::new(),
        };
        let on = written_active(values) == Some(true);
        Ok(Self::org_edit(keys, on.then_some(Switch::On)))
    }

    fn org_edit(keys: Vec<ClaimKey>, switch: Option<Switch>) -> Self {
        if keys.is_empty() && switch.is_none() {
            return Self::Nothing;
        }
        Self::OrgBefore { keys, switch }
    }

    /// Claim all of it in `tx`, already open and written: no retry, and on
    /// MySQL only as fresh as `tx`'s first plain read.
    ///
    /// # Errors
    /// As [`claim_routing_tx`].
    pub(crate) async fn claim_in(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        pk: &crate::core::SqlValue,
    ) -> Result<(), ClaimError> {
        match (self, pk_id(pk)) {
            (Self::OrgBefore { keys, .. }, Some(id)) => claim_routing_tx(tx, keys, id).await?,
            _ => {}
        }
        self.after_write(tx, pk).await
    }

    /// Whether a write deadlocked on this claim is worth one retry.
    pub(crate) fn retries(&self) -> bool {
        !matches!(self, Self::Nothing)
    }

    /// The write's transaction, an edited tenant's values already claimed.
    ///
    /// # Errors
    /// As [`claim_routing`].
    pub(crate) async fn begin(
        &self,
        registry: &Pool,
        pk: &crate::core::SqlValue,
    ) -> Result<crate::sql::WriteTx, ClaimError> {
        self.begin_holding(registry, pk, &[]).await
    }

    /// [`Self::begin`] that first locks the extra `hosts` inline rows will
    /// write, so their later check reads past any claim that raced them.
    ///
    /// # Errors
    /// As [`claim_routing`].
    pub(crate) async fn begin_holding(
        &self,
        registry: &Pool,
        pk: &crate::core::SqlValue,
        hosts: &[String],
    ) -> Result<crate::sql::WriteTx, ClaimError> {
        let keys: &[ClaimKey] = match self {
            Self::OrgBefore { keys, .. } => keys,
            _ => &[],
        };
        let held: Vec<ClaimKey> = hosts.iter().cloned().map(ClaimKey::Host).collect();
        match pk_id(pk) {
            Some(id) if !keys.is_empty() || !held.is_empty() => {
                // The claim keeps its own transaction: see `claim_routing_holding`.
                Ok(
                    claim_routing_holding(registry, keys, &held, Claimant::Base(id))
                        .await?
                        .into(),
                )
            }
            // No claim yet: the write joins a caller's block.
            _ if self.retries() => Ok(crate::sql::claim_write_tx(registry).await?),
            _ => Ok(crate::sql::write_tx(registry).await?),
        }
    }

    /// The extra host this write claims, if any.
    pub(crate) fn extra_host(&self) -> Option<&str> {
        match self {
            Self::HostAfter(h) => Some(h),
            _ => None,
        }
    }

    /// Claim or check what the write in `tx` could only claim once written.
    ///
    /// # Errors
    /// As [`claim_routing_tx`].
    pub(crate) async fn after_write(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        pk: &crate::core::SqlValue,
    ) -> Result<(), ClaimError> {
        let Some(id) = pk_id(pk) else {
            return Ok(());
        };
        match self {
            Self::OrgAfter(keys) => claim_routing_tx(tx, keys, id).await,
            Self::HostAfter(h) => {
                let key = ClaimKey::Host(h.clone());
                if held_elsewhere(tx, &key, Some(id), None).await? {
                    return Err(ClaimError::Taken(key));
                }
                Ok(())
            }
            Self::OrgBefore {
                switch: Some(switch),
                ..
            } => {
                if *switch == Switch::On {
                    if let Some(why) = super::provision_store::activation_refused_tx(tx, id).await?
                    {
                        return Err(ClaimError::HalfMade(why));
                    }
                }
                let forget = super::provision_store::forget_unsucceeded_runs(id)?;
                crate::sql::update_tx(&forget, tx).await?;
                Ok(())
            }
            Self::Nothing | Self::OrgBefore { .. } => Ok(()),
        }
    }
}

/// The `active` a write of `rustango_orgs` stores, if it writes one.
#[cfg(feature = "admin")]
fn written_active(values: &[(&'static str, crate::core::SqlValue)]) -> Option<bool> {
    values.iter().find_map(|(c, v)| match v {
        crate::core::SqlValue::Bool(b) if *c == "active" => Some(*b),
        _ => None,
    })
}

#[cfg(feature = "admin")]
fn pk_id(pk: &crate::core::SqlValue) -> Option<i64> {
    match pk {
        crate::core::SqlValue::I64(n) => Some(*n),
        crate::core::SqlValue::I32(n) => Some(i64::from(*n)),
        _ => None,
    }
}
